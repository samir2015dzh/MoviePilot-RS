//! 通知图片读取（Python `app.adapters.system.attachment.load_image`）与海报下载接口。

use std::sync::Arc;
use std::time::Duration;

use mp_http::Verify;
use mp_image::{ImageConfig, ImageProxy};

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

/// 经图片代理抓取（Python `ImageHelper().fetch_image(url)`）：每一跳只连接检查过的地址，内容必须是图片。
///
/// 配置在每次抓取时取当前值；`allowed_domains` 与 `secret` 用不到，可以留空。
#[derive(Clone)]
pub struct ProxyImageFetcher {
    /// 图片代理，应与图片接口共用一个实例
    pub images: Arc<ImageProxy>,
    /// 当前配置
    pub config: Arc<dyn Fn() -> ImageConfig + Send + Sync>,
}

impl std::fmt::Debug for ProxyImageFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyImageFetcher")
    }
}

impl ImageFetcher for ProxyImageFetcher {
    fn fetch_image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let config = (self.config)();
            let image = self.images.fetch_internal(&config, url, None, false);
            Some(image.await?.content)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 海报地址来自消息内容，本机与内网地址不能连接，除非是配置过的媒体服务器。
    #[tokio::test]
    async fn posters_on_internal_addresses_need_a_trusted_host() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, data) in [
            (b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0][..]),
            (b"IDAT", &[0x78, 0x9c, 0x63, 0, 0, 0, 1, 0, 1][..]),
            (b"IEND", &[][..]),
        ] {
            png.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
            png.extend(kind);
            png.extend(data);
            png.extend(crc32(&[kind, data].concat()).to_be_bytes());
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let content = png.clone();
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 4096]).await.unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                content.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&content).await.unwrap();
        });
        let cache = std::env::temp_dir().join(format!("mp-notify-image-{}", std::process::id()));
        let fetcher = |trusted: Vec<String>| ProxyImageFetcher {
            images: Arc::new(ImageProxy::new(&cache)),
            config: Arc::new(move || ImageConfig {
                trusted_hosts: trusted.clone(),
                ..ImageConfig::default()
            }),
        };
        let url = format!("http://{host}/a.png");
        assert_eq!(fetcher(Vec::new()).fetch_image(&url).await, None);
        assert!(!served.is_finished());
        assert_eq!(fetcher(vec![host]).fetch_image(&url).await, Some(png));
        served.await.unwrap();
        std::fs::remove_dir_all(cache).unwrap();
    }

    fn crc32(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        })
    }
}
