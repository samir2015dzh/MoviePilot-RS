//! 验证码识别（Python `app/adapters/network/ocr.py`）：下载图片，交给 `OCR_HOST` 的识别服务。
//!
//! 只有天空的签到用它；用账号密码登录站点已去掉（#118）。

use serde_json::Value;

use crate::http::{RedirectPolicy, SiteBody, SiteHttp, SiteRequest, open_get, usable};
use crate::value::{py_str, truthy};

/// 识别 `image` 指向的图片（带上站点的 Cookie 与 UA）；图片取不到或没有识别出来时为空文本。
///
/// 图片逐跳取，跳到别的主机时不带 Cookie；Python 由客户端自己跟随跳转。
///
/// # Errors
///
/// 识别服务返回的不是 JSON。
pub async fn recognize(
    http: &dyn SiteHttp,
    ocr_host: &str,
    image: SiteRequest,
) -> Result<String, String> {
    let image = open_get(http, image, RedirectPolicy::Page)
        .await
        .and_then(usable)
        .map(|response| response.content)
        .filter(|content| !content.is_empty());
    let Some(image) = image else {
        return Ok(String::new());
    };
    let reply = http
        .send(SiteRequest {
            post: true,
            url: format!("{}/captcha/image", ocr_host.trim_end_matches('/')),
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: SiteBody::Bytes(image),
            follow_redirects: true,
            ..SiteRequest::default()
        })
        .await
        .ok()
        .and_then(usable);
    let Some(reply) = reply else {
        return Ok(String::new());
    };
    let reply: Value = serde_json::from_slice(&reply.content)
        .map_err(|_| "验证码识别服务返回的内容不是有效 JSON".to_owned())?;
    Ok(reply
        .get("result")
        .filter(|result| truthy(Some(result)))
        .map(py_str)
        .unwrap_or_default())
}
