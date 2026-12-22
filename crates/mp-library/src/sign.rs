//! 图片代理地址签名（Python `SecurityUtils.sign_url`，用途固定为 `image-proxy`）。
//!
//! 签名写在 URL 片段里，对相同的地址与密钥结果固定，浏览器缓存才能命中；密钥轮换后旧签名全部失效。

use hmac::{Hmac, KeyInit, Mac};
use mp_downloader::pyurl::urlparse;
use sha2::Sha256;

/// 图片代理用途。
pub const IMAGE_PROXY: &str = "image-proxy";

/// 给 `http`/`https` 地址加上签名片段，原有片段丢弃；空地址、其他协议与没有主机的地址原样返回。
///
/// Python 对括号不配对的主机抛 `ValueError`，这里原样返回（不签名，图片代理照样拒绝）。
#[must_use]
pub fn sign_url(url: &str, secret: &str) -> String {
    let Ok(mut parsed) = urlparse(url) else {
        return url.to_owned();
    };
    if !matches!(parsed.scheme.as_str(), "http" | "https") || parsed.netloc.is_empty() {
        return url.to_owned();
    }
    parsed.fragment.clear();
    let clean = parsed.geturl();
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC 接受任意长度的密钥"));
    mac.update(IMAGE_PROXY.as_bytes());
    mac.update(b"\n");
    mac.update(clean.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    format!("{clean}#mp_sig={signature}&mp_purpose={IMAGE_PROXY}")
}
