//! 通知图片的签名地址（Python `app/application/messaging/image.py`）。
//!
//! 企业微信服务器取图时不带登录 Cookie，只能凭签名访问 `/system/notification-image`。

use mp_downloader::pyurl::urlparse;
use mp_downloader::qbittorrent::encode::quote_plus;
use mp_torrent::pyurl::urljoin;

use crate::sign::{sign_url, verify_signed_url};

/// 通知图片的签名用途，与图片代理的签名不能互换。
pub const WECHAT_NOTIFICATION_IMAGE: &str = "wechat-notification-image";

/// 是否为豆瓣图片地址。
fn is_douban_image_url(url: &str) -> bool {
    let host = urlparse(url)
        .ok()
        .and_then(|p| p.hostname())
        .unwrap_or_default();
    let host = host.trim_end_matches('.');
    host == "doubanio.com" || host.ends_with(".doubanio.com")
}

/// 生成企业微信服务器可以访问的签名代理地址。
///
/// 只处理豆瓣图片，且要求配置了对外域名（`APP_DOMAIN`）；其他情况原样返回。`api_prefix` 即 `API_V1_STR`。
#[must_use]
pub fn build_wechat_image_url(
    image_url: &str,
    app_domain: &str,
    api_prefix: &str,
    secret: &str,
) -> String {
    let url = mp_config::py_strip(image_url);
    let app_domain = mp_config::py_strip(app_domain);
    let http = urlparse(url)
        .is_ok_and(|p| matches!(p.scheme.as_str(), "http" | "https") && !p.netloc.is_empty());
    if !http || app_domain.is_empty() || !is_douban_image_url(url) {
        return image_url.to_owned();
    }
    let signed = sign_url(url, secret, WECHAT_NOTIFICATION_IMAGE);
    let base = standard_base(app_domain);
    let path = format!(
        "{}/system/notification-image",
        api_prefix.trim_end_matches('/')
    );
    urljoin(&base, &path).map_or_else(
        |_| image_url.to_owned(),
        |proxy| format!("{proxy}?url={}", quote_plus(&signed)),
    )
}

/// `UrlUtils.standardize_base_url`。
fn standard_base(host: &str) -> String {
    let scheme = if host.starts_with("http://") || host.starts_with("https://") {
        ""
    } else {
        "http://"
    };
    let slash = if host.ends_with('/') { "" } else { "/" };
    format!("{scheme}{host}{slash}")
}

/// 校验通知图片地址的签名，返回原图地址；签名无效或不是豆瓣图片时为 `None`。
#[must_use]
pub fn verify_wechat_image_url(url: &str, secret: &str) -> Option<String> {
    verify_signed_url(url, secret, WECHAT_NOTIFICATION_IMAGE).filter(|u| is_douban_image_url(u))
}
