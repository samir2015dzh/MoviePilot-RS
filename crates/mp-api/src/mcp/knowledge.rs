//! 向中心资料服务发送检索请求（Python `app/adapters/external/knowledge.py` 的传输部分）。

use std::time::Duration;

use mp_http::{ClientOptions, HttpClient, Verify};
use mp_mcp::knowledge::{KnowledgeReply, MAX_RESPONSE_BYTES};
use serde_json::Value;

/// 向资料服务发送一次请求：校验证书、不跟随跳转、不读环境代理、不带 Cookie；响应体最多读到上限外一个字节。
pub(super) async fn post(
    url: &str,
    payload: Value,
    timeout: Duration,
    proxy: Option<String>,
    verify: Verify,
) -> Result<KnowledgeReply, String> {
    let json = |name: &str| (name.to_owned(), Some("application/json".to_owned()));
    let client = HttpClient::new(ClientOptions {
        headers: Some(vec![
            json("Accept"),
            json("Content-Type"),
            ("Accept-Encoding".to_owned(), Some("identity".to_owned())),
        ]),
        proxy,
        timeout: Some(timeout),
        verify,
        follow_redirects: false,
        http2: false,
        trust_env: false,
        ..ClientOptions::default()
    });
    let options = mp_http::RequestOptions {
        body: mp_http::Body::Json(payload),
        ..mp_http::RequestOptions::default()
    };
    let mut response = client
        .request_stream(mp_http::Method::POST, url, options)
        .await
        .map_err(|error| error.to_string())?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut body = Vec::new();
    while body.len() <= MAX_RESPONSE_BYTES
        && let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())?
    {
        body.extend_from_slice(&chunk);
    }
    Ok(KnowledgeReply {
        status: response.status().as_u16(),
        content_type,
        body,
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    /// 本机 HTTPS 替身：每个连接记录一次完整请求，按给定内容回复。
    struct Center {
        origin: String,
        certificate: std::path::PathBuf,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Drop for Center {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.certificate);
        }
    }

    impl Center {
        async fn new(name: &str, reply: Vec<u8>) -> Self {
            let certified =
                rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
            let key = certified.signing_key.serialize_der();
            let key = rustls::pki_types::PrivateKeyDer::Pkcs8(key.into());
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certified.cert.der().clone()], key)
                .unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("https://{}", listener.local_addr().unwrap());
            let file = format!("mp-api-center-{}-{name}.pem", std::process::id());
            let certificate = std::env::temp_dir().join(file);
            std::fs::write(&certificate, certified.cert.pem()).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let served = async {
                        let mut stream = acceptor.accept(stream).await?;
                        let request = receive(&mut stream).await?;
                        seen.lock().unwrap().push(request);
                        stream.write_all(&reply).await?;
                        stream.shutdown().await
                    };
                    // 证书不受信任或客户端提前断开时，这个连接就此结束。
                    let _ = served.await;
                }
            });
            Self {
                origin,
                certificate,
                requests,
            }
        }

        async fn post(&self, verify: Verify) -> Result<KnowledgeReply, String> {
            let payload = json!({"query": "做种要求", "limit": 3});
            let timeout = Duration::from_secs(20);
            let url = format!("{}/knowledge/v1/agent/search", self.origin);
            post(&url, payload, timeout, None, verify).await
        }

        fn trusted(&self) -> Verify {
            Verify::CaFile(self.certificate.clone())
        }
    }

    async fn receive(
        stream: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    ) -> io::Result<String> {
        let mut data = Vec::new();
        loop {
            let mut buffer = [0; 4096];
            let size = stream.read(&mut buffer).await?;
            data.extend_from_slice(&buffer[..size]);
            let text = String::from_utf8_lossy(&data).into_owned();
            let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                let length = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                });
                body.len() >= length.unwrap_or_default()
            });
            if size == 0 || complete {
                return Ok(text);
            }
        }
    }

    fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
            body.len()
        );
        [head.as_bytes(), body].concat()
    }

    /// 请求只有固定的几个头和检索内容，没有 Cookie、密钥或用户信息。
    #[tokio::test]
    async fn request_carries_no_credentials() {
        let answer = reply(
            "200 OK",
            "Content-Type: application/json\r\nSet-Cookie: session=marker; Path=/\r\n",
            b"{}",
        );
        let center = Center::new("plain", answer).await;
        for _ in 0..2 {
            let found = center.post(center.trusted()).await.unwrap();
            assert_eq!((found.status, found.body.as_slice()), (200, &b"{}"[..]));
            assert_eq!(found.content_type, "application/json");
        }
        let requests = center.requests.lock().unwrap().clone();
        // 服务端下发的 Cookie 也不会带到下一次请求。
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            let mut lines = head.lines();
            assert_eq!(
                lines.next(),
                Some("POST /knowledge/v1/agent/search HTTP/1.1")
            );
            let mut headers: Vec<(String, &str)> = lines
                .filter_map(|line| line.split_once(": "))
                .map(|(name, value)| (name.to_lowercase(), value))
                .collect();
            headers.sort();
            let host = center.origin.trim_start_matches("https://");
            let length = body.len().to_string();
            assert_eq!(
                headers,
                [
                    ("accept".to_owned(), "application/json"),
                    ("accept-encoding".to_owned(), "identity"),
                    ("content-length".to_owned(), length.as_str()),
                    ("content-type".to_owned(), "application/json"),
                    ("host".to_owned(), host),
                ]
            );
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body, json!({"query": "做种要求", "limit": 3}));
        }
    }

    /// 证书不受信任时不发送任何内容；跳转不跟随。
    #[tokio::test]
    async fn untrusted_certificates_and_redirects_are_not_followed() {
        let location = "Location: http://127.0.0.1:9/elsewhere\r\n";
        let center = Center::new("redirect", reply("307 Temporary Redirect", location, b"")).await;
        assert!(center.post(Verify::System).await.is_err());
        assert!(center.requests.lock().unwrap().is_empty());
        let found = center.post(center.trusted()).await.unwrap();
        assert_eq!(found.status, 307);
        assert_eq!(center.requests.lock().unwrap().len(), 1);
    }

    /// 过大的响应体只读到刚超过上限，由调用方判为无效。
    #[tokio::test]
    async fn oversized_bodies_stop_early() {
        let body = vec![b' '; MAX_RESPONSE_BYTES + 4 * 1024 * 1024];
        let headers = "Content-Type: application/json\r\n";
        let center = Center::new("large", reply("200 OK", headers, &body)).await;
        let found = center.post(center.trusted()).await.unwrap();
        assert!(found.body.len() > MAX_RESPONSE_BYTES);
        assert!(found.body.len() < body.len());
    }
}
