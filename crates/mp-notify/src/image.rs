//! 通知图片读取（Python `app.adapters.system.attachment.load_image`）与海报下载接口。

use std::time::Duration;

use mp_http::Verify;

use crate::fsio;
use crate::http::{self, Capped, Transport};
use crate::py;
use crate::runtime::BoxFuture;

/// 统一图片输入上限 10 MiB。
pub const IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;

/// 下载海报等远程图片（Python `ImageHelper().fetch_image(url)`，含缓存与代理策略，属于宿主层）。
pub trait ImageFetcher: Send + Sync {
    /// 获取图片字节；失败返回 `None`。
    fn fetch_image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>>;
}

/// 直接按 URL 下载的简单实现（不含 Python `ImageHelper` 的缓存）。
#[derive(Debug, Clone)]
pub struct DirectImageFetcher {
    /// 代理
    pub proxy: Option<String>,
    /// 读取环境代理
    pub trust_env: bool,
}

impl ImageFetcher for DirectImageFetcher {
    fn fetch_image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let transport = Transport {
                proxy: self.proxy.clone(),
                trust_env: self.trust_env,
                verify: Verify::Disabled,
            };
            match http::get_capped(
                &transport,
                url,
                Vec::new(),
                Duration::from_secs(20),
                IMAGE_MAX_BYTES,
            )
            .await
            {
                Ok((200, Capped::Body(body))) if !body.is_empty() => Some(body),
                _ => None,
            }
        })
    }
}

/// `load_image(image)`：data URL（严格 base64）、HTTP(S)（30 秒、最多 10 MiB）或本地路径；
/// 只接受 5 字节以上的 PNG/JPEG，返回 `(内容, 扩展名)`。远程地址经 `env.images` 下载（见其说明）。
pub async fn load_image(
    image: &str,
    env: &crate::runtime::NotifyEnv,
) -> Option<(Vec<u8>, &'static str)> {
    let remote = image.starts_with("https://") || image.starts_with("http://");
    let content = if let Some(images) = env.images.as_ref().filter(|_| remote) {
        images.fetch_image(image).await?
    } else if image.starts_with("data:image/") {
        let Some((header, encoded)) = image.split_once(',') else {
            tracing::warn!(target: "mp_notify", "读取通知原图失败：ValueError");
            return None;
        };
        if !header.ends_with(";base64") || encoded.len() > IMAGE_MAX_BYTES.div_ceil(3) * 4 {
            return None;
        }
        if let Ok(content) = py::b64decode_strict(encoded) {
            content
        } else {
            tracing::warn!(target: "mp_notify", "读取通知原图失败：Error");
            return None;
        }
    } else if remote {
        let transport = Transport {
            proxy: None,
            trust_env: env.trust_env,
            verify: Verify::Disabled,
        };
        let headers = vec![(
            "Content-Type".to_owned(),
            "application/x-www-form-urlencoded; charset=UTF-8".to_owned(),
        )];
        match http::get_capped(
            &transport,
            image,
            headers,
            Duration::from_secs(30),
            IMAGE_MAX_BYTES,
        )
        .await
        {
            Ok((200, Capped::Body(body))) => body,
            _ => return None,
        }
    } else if !image.contains("://") {
        if let Ok(content) = fsio::read_capped(image, IMAGE_MAX_BYTES + 1) {
            content
        } else {
            tracing::warn!(target: "mp_notify", "读取通知原图失败：FileNotFoundError");
            return None;
        }
    } else {
        return None;
    };
    if !(content.len() > 5 && content.len() <= IMAGE_MAX_BYTES) {
        return None;
    }
    if content.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((content, ".png"));
    }
    if content.starts_with(b"\xff\xd8\xff") {
        return Some((content, ".jpg"));
    }
    None
}

#[cfg(test)]
mod injected {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::clawbot::bot::{MemoryStateStore, WechatClawBot};
    use crate::runtime::NotifyEnv;
    use crate::wechat::app::WeChat;

    /// 拒绝一切地址，只记录被问到的。
    #[derive(Default)]
    struct Refusing(Mutex<Vec<String>>);

    impl ImageFetcher for Refusing {
        fn fetch_image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>> {
            self.0.lock().unwrap().push(url.to_owned());
            Box::pin(async { None })
        }
    }

    /// 注入下载端口后，三种渠道读取远程图片都只问端口，不自己连接消息里的地址。
    #[tokio::test]
    async fn remote_images_only_go_through_the_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/a.png", listener.local_addr().unwrap());
        let images = Arc::new(Refusing::default());
        let env = NotifyEnv {
            trust_env: false,
            images: Some(Arc::clone(&images) as _),
            ..NotifyEnv::default()
        };
        assert_eq!(load_image(&url, &env).await, None);

        let config = json!({"WECHATCLAWBOT_BASE_URL": "http://127.0.0.1:9", "WECHATCLAWBOT_DEFAULT_TARGET": "u"});
        let store = Arc::new(MemoryStateStore::default());
        let bot = WechatClawBot::new(config.as_object().unwrap(), None, None, env.clone(), store);
        for native in [false, true] {
            bot.send_msg(None, None, Some(&url), Some("u"), None, native)
                .await;
        }

        // 企业微信创建时要先取得令牌，由本机替身应答。
        let platform = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", platform.local_addr().unwrap());
        let config = json!({"WECHAT_CORPID": "c", "WECHAT_APP_SECRET": "s", "WECHAT_APP_ID": "1", "WECHAT_PROXY": address});
        let token = async {
            let (mut stream, _) = platform.accept().await.unwrap();
            let _ = stream.read(&mut [0; 4096]).await.unwrap();
            let body = r#"{"errcode": 0, "access_token": "t", "expires_in": 7200}"#;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(body.as_bytes()).await.unwrap();
        };
        let (wechat, ()) = tokio::join!(WeChat::new(config.as_object().unwrap(), env), token);
        let wechat = wechat.unwrap();
        wechat
            .send_msg(None, None, Some(&url), Some("u"), None, true)
            .await;

        assert_eq!(*images.0.lock().unwrap(), vec![url; 4]);
        let connected = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(connected.is_err(), "不应连接消息里的地址");
    }
}
