//! 本地模拟站点：经真实 HTTP 传输验证同来源重定向、凭据头、首次确认页表单提交与缓存命中。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{AppendHeaders, IntoResponse, Response};
use axum::routing::get;
use mp_torrent::cache::{InvalidTorrentCache, TorrentFileCache};
use mp_torrent::helper::{DownloadRequest, TorrentContent, TorrentHelper};
use mp_torrent::transport::HttpTorrentTransport;

fn torrent_bytes() -> Vec<u8> {
    let mut data = b"d4:infod6:lengthi1e4:name5:a.mkv12:piece lengthi16384e6:pieces20:".to_vec();
    data.extend_from_slice(&[7u8; 20]);
    data.extend_from_slice(b"ee");
    data
}

#[derive(Clone, Default)]
struct Seen {
    log: Arc<Mutex<Vec<String>>>,
}

impl Seen {
    fn push(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

fn header_text(headers: &HeaderMap, name: header::HeaderName) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_owned()
}

async fn download(State(seen): State<Seen>, headers: HeaderMap) -> Response {
    seen.push(format!(
        "GET /download cookie={} ua={} referer={}",
        header_text(&headers, header::COOKIE),
        header_text(&headers, header::USER_AGENT),
        header_text(&headers, header::REFERER),
    ));
    (StatusCode::FOUND, [(header::LOCATION, "/files/a.torrent")]).into_response()
}

async fn file(State(seen): State<Seen>, headers: HeaderMap) -> Response {
    seen.push(format!(
        "GET /files/a.torrent cookie={}",
        header_text(&headers, header::COOKIE)
    ));
    torrent_bytes().into_response()
}

async fn confirm_page(State(seen): State<Seen>) -> Response {
    seen.push("GET /confirm".to_owned());
    let html = "<html><body><p>下载种子文件</p><form method=\"post\" action=\"confirm?step=2\">\
                <input type=\"hidden\" name=\"id\" value=\"9\">\
                <input type=\"submit\" name=\"letdown\" value=\"确认\"></form></body></html>";
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

async fn confirm_submit(State(seen): State<Seen>, headers: HeaderMap, body: Bytes) -> Response {
    seen.push(format!(
        "POST /confirm type={} body={}",
        header_text(&headers, header::CONTENT_TYPE),
        String::from_utf8_lossy(&body)
    ));
    torrent_bytes().into_response()
}

async fn serve(seen: Seen) -> SocketAddr {
    let app = Router::new()
        .route("/download", get(download))
        .route("/files/a.torrent", get(file))
        .route("/confirm", get(confirm_page).post(confirm_submit))
        .route(
            "/issue",
            get(|| async {
                let header = |value: &'static str| (header::SET_COOKIE, value);
                let cookies = [
                    header("token=t1; Path=/; HttpOnly"),
                    header("pass=new"),
                    header("uid=gone; Max-Age=0"),
                ];
                let location = [(header::LOCATION, "/files/a.torrent")];
                (StatusCode::FOUND, AppendHeaders(cookies), location)
            }),
        )
        .with_state(seen);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

fn helper(dir: &std::path::Path) -> TorrentHelper {
    TorrentHelper::new(
        Arc::new(HttpTorrentTransport),
        TorrentFileCache::new(dir),
        InvalidTorrentCache::default(),
    )
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mp-torrent-http-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[tokio::test]
async fn redirect_credentials_and_cache() {
    let seen = Seen::default();
    let addr = serve(seen.clone()).await;
    let dir = temp_dir("redirect");
    let helper = helper(&dir);
    let request = DownloadRequest {
        cookie: Some("uid=1; pass=test".to_owned()),
        ua: Some("TestUA/1.0".to_owned()),
        referer: Some(format!("http://{addr}/details")),
        site_id: Some(3),
        ..DownloadRequest::new(format!("http://{addr}/download"))
    };

    let outcome = helper.download_torrent(request.clone()).await;
    assert_eq!(outcome.error, "");
    assert_eq!(outcome.files, ["a.mkv"]);
    assert_eq!(
        outcome.content,
        Some(TorrentContent::Bytes(torrent_bytes()))
    );
    let lines = seen.take();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[0],
        format!(
            "GET /download cookie=uid=1; pass=test ua=TestUA/1.0 referer=http://{addr}/details"
        )
    );
    assert_eq!(lines[1], "GET /files/a.torrent cookie=uid=1; pass=test");

    // 第二次直接命中 `torrents` 区域缓存，不再请求站点。
    let cached = helper.download_torrent(request).await;
    assert_eq!(cached.files, ["a.mkv"]);
    assert_eq!(cached.cache_path, outcome.cache_path);
    assert!(seen.take().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn confirmation_form_is_submitted() {
    let seen = Seen::default();
    let addr = serve(seen.clone()).await;
    let dir = temp_dir("confirm");
    let outcome = helper(&dir)
        .download_torrent(DownloadRequest::new(format!("http://{addr}/confirm")))
        .await;
    assert_eq!(outcome.error, "");
    assert_eq!(outcome.files, ["a.mkv"]);
    let lines = seen.take();
    assert_eq!(lines[0], "GET /confirm");
    assert_eq!(
        lines[1],
        "POST /confirm type=application/x-www-form-urlencoded; charset=UTF-8 body=id=9&letdown=%E7%A1%AE%E8%AE%A4"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unreachable_site_reports_reason() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let dir = temp_dir("refused");
    let outcome = helper(&dir)
        .download_torrent(DownloadRequest {
            cache_invalid: false,
            ..DownloadRequest::new(format!("http://{addr}/download"))
        })
        .await;
    assert_eq!(outcome.content, None);
    assert!(
        outcome.error.starts_with("无法打开链接："),
        "{}",
        outcome.error
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 站点在跳转途中下发的 Cookie 带到后面的请求，过期的去掉。
#[tokio::test]
async fn issued_cookies_are_sent_back() {
    let seen = Seen::default();
    let addr = serve(seen.clone()).await;
    let dir = temp_dir("issue");
    let request = DownloadRequest {
        cookie: Some("uid=1; pass=old".to_owned()),
        ..DownloadRequest::new(format!("http://{addr}/issue"))
    };
    let outcome = helper(&dir).download_torrent(request).await;
    assert_eq!(outcome.error, "");
    let expected = "GET /files/a.torrent cookie=pass=new; token=t1";
    assert_eq!(seen.take(), [expected]);
    let _ = std::fs::remove_dir_all(&dir);
}
