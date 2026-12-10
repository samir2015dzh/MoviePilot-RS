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
/// 只接受 5 字节以上的 PNG/JPEG，返回 `(内容, 扩展名)`。
pub async fn load_image(image: &str, trust_env: bool) -> Option<(Vec<u8>, &'static str)> {
    let content = if image.starts_with("data:image/") {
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
    } else if image.starts_with("https://") || image.starts_with("http://") {
        let transport = Transport {
            proxy: None,
            trust_env,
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
