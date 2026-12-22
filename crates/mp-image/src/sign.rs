//! 图片地址签名（Python `SecurityUtils.sign_url`/`verify_signed_url`）。
//!
//! 签名写在 URL 片段里，对相同的地址、用途与密钥结果固定，浏览器缓存才能命中；密钥轮换后旧签名全部失效。

use hmac::{Hmac, KeyInit, Mac};
use mp_downloader::pyurl::{ParseResult, urlparse};
use sha2::Sha256;

use crate::url::parse_qsl;

/// 图片代理用途。
pub const IMAGE_PROXY: &str = "image-proxy";

fn payload(clean: &str, secret: &str, purpose: &str) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC 接受任意长度的密钥"));
    mac.update(purpose.as_bytes());
    mac.update(b"\n");
    mac.update(clean.as_bytes());
    mac
}

fn parse_http(url: &str) -> Option<ParseResult> {
    urlparse(url)
        .ok()
        .filter(|p| matches!(p.scheme.as_str(), "http" | "https") && !p.netloc.is_empty())
}

/// 去掉片段（签名所在处）后的地址；无法解析时为 `None`。
#[must_use]
pub fn strip_signature(url: &str) -> Option<String> {
    let mut parsed = urlparse(url).ok()?;
    parsed.fragment.clear();
    Some(parsed.geturl())
}

/// 给 `http`/`https` 地址加上签名片段，原有片段丢弃；空地址、其他协议与没有主机的地址原样返回。
///
/// Python 对括号不配对的主机抛 `ValueError`，这里原样返回（不签名，图片代理照样拒绝）。
#[must_use]
pub fn sign_url(url: &str, secret: &str, purpose: &str) -> String {
    let Some(mut parsed) = parse_http(url) else {
        return url.to_owned();
    };
    parsed.fragment.clear();
    let clean = parsed.geturl();
    let signature = hex::encode(payload(&clean, secret, purpose).finalize().into_bytes());
    format!("{clean}#mp_sig={signature}&mp_purpose={purpose}")
}

/// 校验签名与用途，成功时返回去掉签名的地址。签名按常数时间比较。
#[must_use]
pub fn verify_signed_url(url: &str, secret: &str, purpose: &str) -> Option<String> {
    let mut parsed = parse_http(url)?;
    let mut signature = None;
    let mut signed_purpose = None;
    for (name, value) in parse_qsl(&parsed.fragment) {
        match name.as_str() {
            "mp_sig" => signature = Some(value),
            "mp_purpose" => signed_purpose = Some(value),
            _ => {}
        }
    }
    let signature = signature?;
    // `hexdigest()` 只有小写，大写写法在 Python 里也不相等。
    let canonical = signature
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if signed_purpose.as_deref() != Some(purpose) || !canonical {
        return None;
    }
    let signature = hex::decode(signature).ok()?;
    parsed.fragment.clear();
    let clean = parsed.geturl();
    payload(&clean, secret, purpose)
        .verify_slice(&signature)
        .ok()?;
    Some(clean)
}
