//! 接口文档的内容（工单 #96）：两个文档页与 `OpenAPI` 文档，路由见 [`crate::routes::api_docs`]。
//!
//! `OpenAPI` 文档由 Python 版的文档去掉没有实现的接口与不再引用的模型得到，压缩后编进程序，不在运行时生成。每次请求边解压边
//! 发送，解压出来的内容不保留：未开放或没有人访问时不占内存，访问时每个连接只有解压缓冲。Python 版首次访问后常驻 20 至 30 MB。
//!
//! 文件由 `tests/api_docs_http.rs` 按路由登记表与 `contracts/api_docs/document.json` 生成，登记表变化而没有重新生成时测试报错。
//! 文档里随配置变化的只有接口前缀（`API_V1_STR`）与项目名（`PROJECT_NAME`），在文件里各用一个控制字符占位；JSON 文本里的控制
//! 字符一定是转义写法，不会与占位混淆。

use std::fmt::Write as _;
use std::io::{self, Read};
use std::sync::OnceLock;

use axum::body::{Body, Bytes};
use flate2::read::GzDecoder;
use futures_util::stream;

/// 接口前缀的占位字节。
pub const PREFIX_MARK: u8 = 0x01;
/// 项目名的占位字节。
pub const TITLE_MARK: u8 = 0x02;

/// 压缩后的 `OpenAPI` 文档。
static DOCUMENT: &[u8] = include_bytes!("api_docs/openapi.gz");
const SWAGGER: &str = include_str!("api_docs/swagger.html");
const REDOC: &str = include_str!("api_docs/redoc.html");
/// Swagger UI 的 `OAuth2` 回调页。
pub(crate) const OAUTH2_REDIRECT: &str = include_str!("api_docs/oauth2_redirect.html");

/// 每次解压的字节数。
const BLOCK: usize = 32 * 1024;

/// 边解压边替换占位的文档内容。
struct Document {
    decoder: GzDecoder<&'static [u8]>,
    prefix: Vec<u8>,
    title: Vec<u8>,
}

impl Document {
    fn new(prefix: &str, title: &str) -> Self {
        Self {
            decoder: GzDecoder::new(DOCUMENT),
            prefix: json_text(prefix),
            title: json_text(title),
        }
    }

    /// 下一段内容；读完后为 `None`。
    fn next(&mut self) -> io::Result<Option<Bytes>> {
        let mut block = vec![0; BLOCK];
        let read = self.decoder.read(&mut block)?;
        if read == 0 {
            return Ok(None);
        }
        block.truncate(read);
        if !block.contains(&PREFIX_MARK) && !block.contains(&TITLE_MARK) {
            return Ok(Some(block.into()));
        }
        let mut output = Vec::with_capacity(read + self.prefix.len() + self.title.len());
        for byte in block {
            match byte {
                PREFIX_MARK => output.extend_from_slice(&self.prefix),
                TITLE_MARK => output.extend_from_slice(&self.title),
                byte => output.push(byte),
            }
        }
        Ok(Some(output.into()))
    }
}

/// 文档的字节数。内容不变，占位个数只统计一次。
fn length(prefix: &str, title: &str) -> io::Result<usize> {
    static COUNTS: OnceLock<(usize, usize, usize)> = OnceLock::new();
    let (fixed, prefixes, titles) = if let Some(counts) = COUNTS.get() {
        *counts
    } else {
        let mut decoder = GzDecoder::new(DOCUMENT);
        let mut block = vec![0; BLOCK];
        let (mut total, mut prefixes, mut titles) = (0, 0, 0);
        loop {
            let read = decoder.read(&mut block)?;
            if read == 0 {
                break;
            }
            total += read;
            for byte in &block[..read] {
                prefixes += usize::from(*byte == PREFIX_MARK);
                titles += usize::from(*byte == TITLE_MARK);
            }
        }
        *COUNTS.get_or_init(|| (total - prefixes - titles, prefixes, titles))
    };
    Ok(fixed + prefixes * json_text(prefix).len() + titles * json_text(title).len())
}

/// `OpenAPI` 文档的字节数与响应体。
pub(crate) fn openapi(prefix: &str, title: &str) -> io::Result<(usize, Body)> {
    let length = length(prefix, title)?;
    let document = Document::new(prefix, title);
    let body = stream::unfold(Some(document), |document| async {
        let mut document = document?;
        match document.next() {
            Ok(Some(block)) => Some((Ok(block), Some(document))),
            Ok(None) => None,
            Err(error) => Some((Err(error), None)),
        }
    });
    Ok((length, Body::from_stream(body)))
}

/// Swagger UI 页面。
pub(crate) fn swagger(title: &str, openapi: &str, redirect: &str) -> String {
    render(
        SWAGGER,
        &[
            ("title", html_text(title)),
            ("openapi", script_text(openapi)),
            ("redirect", script_text(redirect)),
        ],
    )
}

/// `ReDoc` 页面。
pub(crate) fn redoc(title: &str, openapi: &str) -> String {
    render(
        REDOC,
        &[("title", html_text(title)), ("openapi", html_text(openapi))],
    )
}

/// 替换模板里的 `{{名称}}`；只扫描模板，填入的内容不再替换。
fn render(template: &str, values: &[(&str, String)]) -> String {
    let mut output = String::with_capacity(template.len() + 64);
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{") {
        output.push_str(before);
        let (name, tail) = after.split_once("}}").unwrap_or((after, ""));
        if let Some((_, value)) = values.iter().find(|(key, _)| *key == name) {
            output.push_str(value);
        }
        rest = tail;
    }
    output.push_str(rest);
    output
}

/// JSON 字符串引号之间的内容。
fn json_text(value: &str) -> Vec<u8> {
    let quoted = serde_json::Value::from(value).to_string();
    quoted.as_bytes()[1..quoted.len() - 1].to_vec()
}

/// 放进 HTML 正文或属性的文本。
fn html_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#x27;"),
            character => output.push(character),
        }
    }
    output
}

/// 放进 `<script>` 里单引号字符串的文本：引号、反斜杠、标记符号、控制字符与行分隔符写成 `\uXXXX`。
fn script_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        let special = matches!(
            character,
            '\\' | '\'' | '"' | '`' | '<' | '>' | '&' | '\u{2028}' | '\u{2029}'
        );
        if special || character.is_control() {
            let _ = write!(output, "\\u{:04x}", u32::from(character));
        } else {
            output.push(character);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "</title></script><script>alert(1)</script>'\"\\\n\u{2028}{{openapi}}&";

    #[test]
    fn configured_text_cannot_leave_its_place() {
        let page = swagger(HOSTILE, HOSTILE, HOSTILE);
        assert_eq!(page.matches("<script").count(), 2);
        assert_eq!(page.matches("</script>").count(), 2);
        assert_eq!(page.matches("</title>").count(), 1);
        assert!(page.contains("{{openapi}}&amp; - Swagger UI</title>"));
        let url = page
            .lines()
            .find(|line| line.trim_start().starts_with("url: "))
            .unwrap();
        assert_eq!(
            url.trim(),
            "url: '\\u003c/title\\u003e\\u003c/script\\u003e\\u003cscript\\u003ealert(1)\\u003c/script\\u003e\
             \\u0027\\u0022\\u005c\\u000a\\u2028{{openapi}}\\u0026',"
        );
        let page = redoc(HOSTILE, HOSTILE);
        assert_eq!(page.matches("<script").count(), 1);
        assert_eq!(page.matches("</title>").count(), 1);
        assert!(page.contains("alert(1)&lt;/script&gt;&#x27;&quot;\\"));
    }

    #[test]
    fn ordinary_text_is_unchanged() {
        assert_eq!(script_text("/api/v1/openapi.json"), "/api/v1/openapi.json");
        assert_eq!(html_text("MoviePilot 媒体库"), "MoviePilot 媒体库");
        assert_eq!(json_text("a\"b\\\n中"), "a\\\"b\\\\\\n中".as_bytes());
    }

    #[test]
    fn blocks_add_up_to_the_declared_length() {
        for (prefix, title) in [("/api/v1", "MoviePilot"), ("", ""), ("/a\"b", "中文\n名称")] {
            let mut document = Document::new(prefix, title);
            let mut bytes = Vec::new();
            while let Some(block) = document.next().unwrap() {
                bytes.extend_from_slice(&block);
            }
            assert_eq!(bytes.len(), length(prefix, title).unwrap());
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["info"]["title"], title);
            assert_eq!(
                value["info"]["version"],
                crate::catalog::app_version(),
                "文档版本与程序不符"
            );
        }
    }
}
