//! requests 风格的请求构造：显式请求头、表单/JSON/multipart 正文与响应辅助函数。
//!
//! Python 渠道代码用同步 `requests`；这里统一走 `mp-http`（rustls + ring），按调用构造客户端
//! （底层连接池共享），请求头逐项显式给出，保证线上字节与 Python 一致（User-Agent、`Accept`
//! 等库默认头除外，见 crate 文档“有意差异”）。

use std::fmt::Write as _;
use std::time::Duration;

use mp_http::{
    Body, ClientOptions, HttpClient, HttpError, Method, RequestOptions, Response, Verify,
};
use serde_json::Value;

use crate::runtime::multipart_boundary;

/// 一次请求所用的连接参数。
#[derive(Debug, Clone)]
pub struct Transport {
    /// 显式代理
    pub proxy: Option<String>,
    /// 未显式设置代理时读取环境代理
    pub trust_env: bool,
    /// 证书校验
    pub verify: Verify,
}

/// 请求正文。
#[derive(Debug, Clone, Default)]
pub enum Payload {
    /// 无正文
    #[default]
    None,
    /// 原始字节（Content-Type 由调用方放进请求头）
    Raw(Vec<u8>),
    /// `data=dict`：`application/x-www-form-urlencoded`
    Form(Vec<(String, String)>),
    /// `files=`（可带 `data=` 字段）
    Multipart(Multipart),
}

/// requests `files=` 中的一个文件。
#[derive(Debug, Clone)]
pub struct FilePart {
    /// 字段名
    pub field: String,
    /// 文件名
    pub filename: String,
    /// 内容
    pub content: Vec<u8>,
    /// 三元组中的 Content-Type；二元组为 `None`
    pub mime: Option<String>,
}

/// requests/urllib3 multipart 编码。
#[derive(Debug, Clone, Default)]
pub struct Multipart {
    /// 普通字段（先于文件编码）
    pub fields: Vec<(String, String)>,
    /// 文件
    pub files: Vec<FilePart>,
}

/// urllib3 `format_multipart_header_param`：只转义换行与双引号，UTF-8 原样保留。
fn header_param(name: &str, value: &str) -> String {
    let escaped = value
        .replace('\n', "%0A")
        .replace('\r', "%0D")
        .replace('"', "%22");
    format!("{name}=\"{escaped}\"")
}

impl Multipart {
    /// 编码为 `(Content-Type, 正文)`。
    #[must_use]
    pub fn encode(&self) -> (String, Vec<u8>) {
        let boundary = multipart_boundary();
        let mut body = Vec::new();
        let mut part = |headers: Vec<String>, data: &[u8]| {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(headers.join("\r\n").as_bytes());
            body.extend_from_slice(b"\r\n\r\n");
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        };
        for (name, value) in &self.fields {
            part(
                vec![format!(
                    "Content-Disposition: form-data; {}",
                    header_param("name", name)
                )],
                value.as_bytes(),
            );
        }
        for file in &self.files {
            let mut headers = vec![format!(
                "Content-Disposition: form-data; {}; {}",
                header_param("name", &file.field),
                header_param("filename", &file.filename)
            )];
            if let Some(mime) = &file.mime {
                headers.push(format!("Content-Type: {mime}"));
            }
            part(headers, &file.content);
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        (format!("multipart/form-data; boundary={boundary}"), body)
    }
}

/// 发送请求。`headers` 原样作为全部请求头（requests 显式头），正文隐含的 Content-Type
/// 只在头中没有时补充（与 requests `prepare_body` 一致）。
pub async fn send(
    transport: &Transport,
    method: Method,
    url: &str,
    mut headers: Vec<(String, String)>,
    payload: Payload,
    timeout: Duration,
) -> Result<Response, HttpError> {
    let has_content_type = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    let body = match payload {
        Payload::None => Body::Empty,
        Payload::Raw(bytes) => Body::Bytes(bytes),
        Payload::Form(pairs) => {
            if !has_content_type {
                headers.push((
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ));
            }
            Body::Bytes(crate::py::urlencode(&pairs).into_bytes())
        }
        Payload::Multipart(multipart) => {
            let (content_type, bytes) = multipart.encode();
            if !has_content_type {
                headers.push(("Content-Type".to_owned(), content_type));
            }
            Body::Bytes(bytes)
        }
    };
    let client = HttpClient::new(ClientOptions {
        proxy: transport.proxy.clone(),
        timeout: Some(timeout),
        verify: transport.verify.clone(),
        trust_env: transport.trust_env,
        http2: false,
        ..ClientOptions::default()
    });
    client
        .request(
            method,
            url,
            RequestOptions {
                headers: Some(headers),
                body,
                ..RequestOptions::default()
            },
        )
        .await
}

/// 流式下载结果。
#[derive(Debug)]
pub enum Capped {
    /// 完整正文
    Body(Vec<u8>),
    /// 超过上限，已停止读取
    TooLarge,
}

/// `get_res(url, stream=True)` 后按块累计读取：状态码非 200 时不读正文；累计超过 `cap` 时停止。
pub async fn get_capped(
    transport: &Transport,
    url: &str,
    headers: Vec<(String, String)>,
    timeout: Duration,
    cap: usize,
) -> Result<(u16, Capped), HttpError> {
    let client = HttpClient::new(ClientOptions {
        proxy: transport.proxy.clone(),
        timeout: Some(timeout),
        verify: transport.verify.clone(),
        trust_env: transport.trust_env,
        http2: false,
        ..ClientOptions::default()
    });
    let mut response = client
        .request_stream(
            Method::GET,
            url,
            RequestOptions {
                headers: Some(headers),
                ..RequestOptions::default()
            },
        )
        .await?;
    let status = response.status().as_u16();
    if status != 200 {
        return Ok((status, Capped::Body(Vec::new())));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > cap {
            return Ok((status, Capped::TooLarge));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, Capped::Body(body)))
}

/// requests `Response.reason`（标准原因短语，未知状态码为空串）。
#[must_use]
pub fn reason(response: &Response) -> &'static str {
    response.status().canonical_reason().unwrap_or("")
}

/// requests `bool(response)`：`status_code < 400`。
#[must_use]
pub fn ok(response: &Response) -> bool {
    response.status().as_u16() < 400
}

/// `json.loads` 失败（`json.JSONDecodeError`），消息尽量与 Python 一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonDecodeError(pub String);

impl std::fmt::Display for JsonDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JsonDecodeError {}

fn position(text: &str, char_index: usize) -> String {
    let before: String = text.chars().take(char_index).collect();
    let line = before.matches('\n').count() + 1;
    let column = match before.rfind('\n') {
        Some(index) => before[index + 1..].chars().count() + 1,
        None => char_index + 1,
    };
    let mut out = String::new();
    let _ = write!(out, "line {line} column {column} (char {char_index})");
    out
}

/// Python `json.loads(text)`。
pub fn json_loads(text: &str) -> Result<Value, JsonDecodeError> {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Ok(value),
        Err(error) => {
            let skip = text
                .chars()
                .take_while(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                .count();
            let rest: String = text.chars().skip(skip).collect();
            let starts_value = [
                "{",
                "[",
                "\"",
                "null",
                "true",
                "false",
                "NaN",
                "Infinity",
                "-Infinity",
            ]
            .iter()
            .any(|p| rest.starts_with(p))
                || rest
                    .trim_start_matches('-')
                    .starts_with(|c: char| c.is_ascii_digit());
            if starts_value {
                Err(JsonDecodeError(error.to_string()))
            } else {
                Err(JsonDecodeError(format!(
                    "Expecting value: {}",
                    position(text, skip)
                )))
            }
        }
    }
}

/// requests `Response.json()`：按 UTF-8（错误替换）解码后 `json.loads`。
pub fn response_json(response: &Response) -> Result<Value, JsonDecodeError> {
    json_loads(&String::from_utf8_lossy(response.bytes()))
}

/// requests `Response.text`（本模块只处理 UTF-8 文本）。
#[must_use]
pub fn response_text(response: &Response) -> String {
    String::from_utf8_lossy(response.bytes()).into_owned()
}

/// 响应头取值（大小写不敏感）。
#[must_use]
pub fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Python 异常类型名风格的传输错误描述（`requests.exceptions.ConnectionError` 等）。
#[must_use]
pub fn error_type_name(error: &HttpError) -> &'static str {
    match error.kind() {
        mp_http::ErrorKind::Timeout => "ReadTimeout",
        mp_http::ErrorKind::Connect | mp_http::ErrorKind::Protocol => "ConnectionError",
        mp_http::ErrorKind::Other => match error {
            HttpError::InvalidUrl(_) => "InvalidURL",
            HttpError::InvalidHeader { .. } => "InvalidHeader",
            HttpError::InvalidProxy(_) => "InvalidProxyURL",
            _ => "RequestException",
        },
    }
}

/// `UrlUtils.standardize_base_url(host)`：补结尾 `/`，非 HTTP(S) 开头时补 `http://`。
#[must_use]
pub fn standardize_base_url(host: &str) -> String {
    if host.is_empty() {
        return String::new();
    }
    let mut host = host.to_owned();
    if !host.ends_with('/') {
        host.push('/');
    }
    if !host.starts_with("http://") && !host.starts_with("https://") {
        host = format!("http://{host}");
    }
    host
}

/// `urllib.parse.urljoin(base, rel)` 的常用子集：绝对地址原样返回，`/` 开头替换路径，
/// 其余相对基址最后一个 `/` 拼接。按字符串处理，保留模板中的 `{...}` 占位符。
#[must_use]
pub fn urljoin(base: &str, rel: &str) -> String {
    if rel.is_empty() {
        return base.to_owned();
    }
    if rel.contains("://") {
        return rel.to_owned();
    }
    let origin_end = base.find("://").map_or(0, |i| {
        base[i + 3..].find('/').map_or(base.len(), |j| i + 3 + j)
    });
    if let Some(path) = rel.strip_prefix('/') {
        return format!("{}/{path}", &base[..origin_end]);
    }
    let without_query = base.split(['?', '#']).next().unwrap_or(base);
    let dir_end = without_query
        .rfind('/')
        .filter(|&i| i >= origin_end)
        .map_or(without_query.len(), |i| i + 1);
    let dir = &without_query[..dir_end];
    if dir.len() == origin_end {
        return format!("{dir}/{rel}");
    }
    format!("{dir}{rel}")
}

/// `UrlUtils.adapt_request_url(host, endpoint)`。
#[must_use]
pub fn adapt_request_url(host: &str, endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return endpoint.to_owned();
    }
    let host = standardize_base_url(host);
    if host.is_empty() {
        return endpoint.to_owned();
    }
    urljoin(&host, endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_errors_match_python() {
        assert_eq!(
            json_loads("<html>").unwrap_err().0,
            "Expecting value: line 1 column 1 (char 0)"
        );
        assert_eq!(
            json_loads("\n  oops").unwrap_err().0,
            "Expecting value: line 2 column 3 (char 3)"
        );
        assert_eq!(
            json_loads("").unwrap_err().0,
            "Expecting value: line 1 column 1 (char 0)"
        );
    }

    #[test]
    fn multipart_layout() {
        let mp = Multipart {
            fields: vec![("chat_id".into(), "1".into())],
            files: vec![FilePart {
                field: "media".into(),
                filename: "a\"b.txt".into(),
                content: b"xyz".to_vec(),
                mime: Some("text/plain".into()),
            }],
        };
        let (ct, body) = mp.encode();
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").unwrap();
        assert_eq!(boundary.len(), 32);
        let text = String::from_utf8(body).unwrap().replace(boundary, "B");
        assert_eq!(
            text,
            "--B\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n1\r\n--B\r\nContent-Disposition: form-data; name=\"media\"; filename=\"a%22b.txt\"\r\nContent-Type: text/plain\r\n\r\nxyz\r\n--B--\r\n"
        );
    }

    #[test]
    fn adapt_url() {
        assert_eq!(
            adapt_request_url("http://127.0.0.1:1/x", "cgi-bin/gettoken?corpid=a"),
            "http://127.0.0.1:1/x/cgi-bin/gettoken?corpid=a"
        );
        assert_eq!(
            adapt_request_url("qyapi.example", "cgi-bin/a?t={access_token}"),
            "http://qyapi.example/cgi-bin/a?t={access_token}"
        );
        assert_eq!(urljoin("http://h:1/api", "/bot1:x/"), "http://h:1/bot1:x/");
        assert_eq!(urljoin("http://h:1", "/bot1:x/"), "http://h:1/bot1:x/");
        assert_eq!(
            urljoin("http://h:1/bot1/", "getMe"),
            "http://h:1/bot1/getMe"
        );
    }
}
