//! 请求失败时日志里没有密钥。日志收集装在整个进程上，所以单独一个程序、只有一个用例。

use std::fmt::{Debug, Write as _};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Uri;
use axum::response::Response;
use mp_mediaserver::emby::{ClientDeps, Emby};
use mp_mediaserver::http::{Params, Request};
use serde_json::json;
use tracing_subscriber::layer::{Context, SubscriberExt as _};

const KEY: &str = "contract-api-key";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

struct Text<'a>(&'a mut String);

impl tracing::field::Visit for Text<'_> {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn Debug) {
        let _ = writeln!(self.0, "{value:?}");
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        event.record(&mut Text(&mut self.0.lock().unwrap()));
    }
}

impl Captured {
    fn take(&self) -> String {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// 没有程序在听的地址。
fn closed() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("127.0.0.1:{port}")
}

async fn answer(State(closed): State<String>, uri: Uri) -> Response {
    let moved = |location: String| {
        let reply = Response::builder().status(302).header("location", location);
        reply.body(Body::empty()).unwrap()
    };
    match uri.path() {
        "/loop" => moved(format!("/loop?api_key={KEY}")),
        "/away" => moved(format!("http://user:{KEY}@{closed}/there?api_key={KEY}")),
        "/Items/1/Images/Primary" => moved(format!("/picture?api_key={KEY}")),
        _ => Response::new(Body::from("[]")),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_are_logged_without_the_key() {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let closed = closed();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(answer).with_state(closed.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let params = || Params::new().with("api_key", KEY);
    for (url, wanted) in [
        // 连接失败：密钥在参数里，或已经写在地址里
        (
            format!("http://{closed}/emby/Items"),
            format!("请求 http://{closed}/emby/Items 失败"),
        ),
        (
            format!("http://{closed}/emby/Items?api_key={KEY}"),
            format!("请求 http://{closed}/emby/Items 失败"),
        ),
        // 重定向之后的地址
        (
            format!("{host}/away"),
            format!("请求 http://{closed}/there 失败"),
        ),
        // 重定向次数过多
        (
            format!("{host}/loop?api_key={KEY}"),
            format!("请求 {host}/loop 重定向次数过多"),
        ),
        // 地址写错
        (
            "http://[bad/emby".to_owned(),
            "请求 http://[bad/emby 失败".to_owned(),
        ),
    ] {
        let mut request = Request::get(&url, params());
        request.trust_env = false;
        assert!(request.send().await.is_none(), "{url}");
        let logs = captured.take();
        assert!(logs.contains(&wanted), "{url}：{logs}");
        assert!(!logs.contains(KEY), "{url}：{logs}");
    }

    // 正式的客户端：Emby 停着；外网图片地址重定向后带上密钥
    let connect = async |host: &str| {
        let config = json!({"host": host, "play_host": host, "apikey": KEY});
        let deps = ClientDeps { trust_env: false };
        let client = Emby::new(config.as_object(), None, None, deps).await;
        client.unwrap()
    };
    connect(&format!("http://{closed}")).await;
    let logs = captured.take();
    assert!(
        logs.contains("失败") && !logs.contains(KEY),
        "Emby 停着：{logs}"
    );
    let client = connect(&host).await;
    let link = client.generate_external_image_link("1", "Primary").await;
    assert_eq!(link, Some(format!("{host}/picture?api_key={KEY}")));
    let logs = captured.take();
    assert!(
        logs.contains(&format!("影片图片链接:{host}/picture")),
        "{logs}"
    );
    assert!(!logs.contains(KEY), "{logs}");
}
