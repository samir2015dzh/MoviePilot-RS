//! 读取原始条目与改写条目：请求的样子、各种失败都算没有写、错误文字里没有密钥。

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use mp_mediaserver::emby::{ClientDeps, EditError, Emby, MAX_JSON_BYTES};
use serde_json::json;

const KEY: &str = "contract-api-key";

type Log = Arc<Mutex<Vec<(String, String, String)>>>;

async fn answer(
    State(log): State<Log>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let kind = headers
        .get("content-type")
        .map_or("", |value| value.to_str().unwrap());
    let text = String::from_utf8(body.to_vec()).unwrap();
    let line = format!("{method} {uri} {kind}");
    let path = uri.path().to_owned();
    log.lock().unwrap().push((path.clone(), line, text));
    let reply = |status: u16, body: String| {
        Response::builder()
            .status(status)
            .body(Body::from(body))
            .unwrap()
    };
    match path.as_str() {
        "/Users" => reply(
            200,
            json!([{"Id": "user-1", "Name": "admin", "Policy": {"IsAdministrator": true}}])
                .to_string(),
        ),
        "/emby/Users/user-1/Items/e1" => reply(200, json!({"Id": "e1", "Name": "旧"}).to_string()),
        "/emby/Users/user-1/Items/list" => reply(200, "[]".to_owned()),
        "/emby/Users/user-1/Items/huge" => reply(200, " ".repeat(MAX_JSON_BYTES + 1)),
        "/emby/Items" => reply(
            200,
            json!({"Items": [{"Id": "s1"}], "TotalRecordCount": 3}).to_string(),
        ),
        "/emby/Shows/s1/Episodes" => reply(200, json!({"Items": [1]}).to_string()),
        "/emby/Items/e1" | "/emby/Items/e1/Images/Primary" if method == Method::POST => {
            reply(204, String::new())
        }
        "/emby/Items/moved" => Response::builder()
            .status(302)
            .header("location", "/emby/Items")
            .body(Body::empty())
            .unwrap(),
        _ => reply(404, String::new()),
    }
}

async fn connect() -> (Arc<Emby>, Log) {
    let log = Log::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(answer).with_state(Arc::clone(&log));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (client(&host).await, log)
}

async fn client(host: &str) -> Arc<Emby> {
    let config = json!({"host": host, "apikey": KEY});
    let deps = ClientDeps { trust_env: false };
    let emby = Emby::new(config.as_object(), None, None, deps).await;
    Arc::new(emby.unwrap())
}

#[tokio::test]
async fn requests_carry_the_whole_item() {
    let (emby, log) = connect().await;
    log.lock().unwrap().clear();
    let mut item = emby.raw_item("e1").await.unwrap();
    item.insert("Name".into(), "新".into());
    emby.update_item("e1", &item).await.unwrap();
    emby.upload_primary_image("e1", "image/jpeg", b"\xFF\xD8")
        .await
        .unwrap();
    let found = emby
        .raw_items(
            "emby/Items",
            mp_mediaserver::http::Params::new().with("SearchTerm", "甲&乙 #1"),
        )
        .await
        .unwrap();
    assert_eq!((found.items.len(), found.total), (1, Some(3)));
    let sent: Vec<(String, String)> = log
        .lock()
        .unwrap()
        .iter()
        .map(|(_, line, body)| (line.clone(), body.clone()))
        .collect();
    let expected = [
        (
            format!(
                "GET /emby/Users/user-1/Items/e1?Fields=ChannelMappingInfo&api_key={KEY} application/json"
            ),
            "",
        ),
        (
            format!("POST /emby/Items/e1?reqformat=json&api_key={KEY} application/json"),
            r#"{"Id":"e1","Name":"新"}"#,
        ),
        (
            format!("POST /emby/Items/e1/Images/Primary?api_key={KEY} image/jpeg"),
            "/9g=",
        ),
        (
            format!(
                "GET /emby/Items?SearchTerm=%E7%94%B2%26%E4%B9%99+%231&api_key={KEY} application/json"
            ),
            "",
        ),
    ];
    let expected = expected.map(|(line, body)| (line, body.to_owned()));
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn anything_unexpected_is_an_error() {
    let (emby, log) = connect().await;
    log.lock().unwrap().clear();
    assert_eq!(emby.raw_item("gone").await, Err(EditError::Status(404)));
    assert_eq!(emby.raw_item("list").await, Err(EditError::Format));
    assert_eq!(emby.raw_item("huge").await, Err(EditError::TooLarge));
    assert_eq!(emby.raw_episodes("s1").await, Err(EditError::Format));
    // 重定向后的 GET 会成功，但没有写进去。
    let empty = serde_json::Map::new();
    assert_eq!(
        emby.update_item("moved", &empty).await,
        Err(EditError::Status(302))
    );
    let before = log.lock().unwrap().len();
    for id in ["", "../Users", "e1?x=1", "e 1", "甲"] {
        assert_eq!(emby.raw_item(id).await, Err(EditError::InvalidId), "{id}");
        assert_eq!(
            emby.raw_episodes(id).await,
            Err(EditError::InvalidId),
            "{id}"
        );
        assert_eq!(
            emby.update_item(id, &empty).await,
            Err(EditError::InvalidId),
            "{id}"
        );
        let sent = emby.upload_primary_image(id, "image/png", b"").await;
        assert_eq!(sent, Err(EditError::InvalidId), "{id}");
    }
    assert_eq!(log.lock().unwrap().len(), before);
}

/// 连不上时没有用户，读取前就能知道；改写失败的文字里没有地址与密钥。
#[tokio::test]
async fn a_dead_server_is_reported_without_the_key() {
    let port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let emby = client(&format!("http://127.0.0.1:{port}")).await;
    assert_eq!(emby.raw_item("e1").await, Err(EditError::NotConnected));
    let error = emby.update_item("e1", &serde_json::Map::new()).await;
    let error = error.unwrap_err();
    assert_eq!(error, EditError::Transport);
    let text = format!("{error} {error:?}");
    assert!(!text.contains(KEY) && !text.contains("127.0.0.1"), "{text}");
}
