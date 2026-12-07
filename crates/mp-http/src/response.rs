//! 已读完正文的响应。

use reqwest::header::{CONTENT_TYPE, HeaderMap, SET_COOKIE};
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;

use crate::cookies::Cookies;
use crate::decode::{DetectMode, decode_html, decode_xml, requests_encoding};
use crate::error::HttpError;

/// HTTP 响应（正文已完整读取）。
#[derive(Debug, Clone)]
pub struct Response {
    pub(crate) status: StatusCode,
    pub(crate) url: Url,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
    pub(crate) cookies: Cookies,
}

impl Response {
    /// 状态码。
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// 跟随重定向后的最终 URL。
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// 响应头。
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// `Content-Type` 头（无法按文本读取时为 `None`）。
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok())
    }

    /// 原始正文。
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.body
    }

    /// 取出正文。
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.body
    }

    /// 本次请求（含重定向各跳）中服务端设置的 Cookie 名值，后设置的覆盖先设置的。
    #[must_use]
    pub fn cookies(&self) -> &Cookies {
        &self.cookies
    }

    /// 最终响应自身 `Set-Cookie` 头的原文。
    #[must_use]
    pub fn set_cookie_headers(&self) -> Vec<String> {
        self.headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect()
    }

    /// 文本（httpx `Response.text`）：响应头声明了可识别的 `charset` 时用它，否则 UTF-8；非法字节替换。
    #[must_use]
    pub fn text(&self) -> String {
        let encoding = self
            .content_type()
            .and_then(|ct| {
                ct.split(';').skip(1).find_map(|p| {
                    let (k, v) = p.split_once('=')?;
                    (k.trim().eq_ignore_ascii_case("charset")).then(|| v.trim().trim_matches('"'))
                })
            })
            .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
            .unwrap_or(encoding_rs::UTF_8);
        encoding
            .decode_without_bom_handling(&self.body)
            .0
            .into_owned()
    }

    /// 严格按 UTF-8 解码，失败为 `None`（同步 `RequestUtils.get` 的 `str(content, "utf-8")`）。
    #[must_use]
    pub fn text_utf8(&self) -> Option<String> {
        String::from_utf8(self.body.clone()).ok()
    }

    /// 解析 JSON 正文（不检查状态码，与异步 `get_json` 一致）。
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, HttpError> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    /// HTML 解码（`get_decoded_html_content`），见 [`crate::decode`]。
    #[must_use]
    pub fn decoded_html(&self, mode: DetectMode) -> String {
        decode_html(&self.body, self.content_type(), mode)
    }

    /// XML/RSS 解码（`get_decoded_xml_content`），见 [`crate::decode`]。
    #[must_use]
    pub fn decoded_xml(&self, mode: DetectMode) -> String {
        decode_xml(
            &self.body,
            requests_encoding(self.content_type()).as_deref(),
            mode,
        )
    }
}
