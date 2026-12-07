//! 响应正文解码（Python `RequestUtils.get_decoded_html_content` / `get_decoded_xml_content`）。
//!
//! 编码探测用 chardetng 代替 Python 的 chardet，解码用 `encoding_rs`。chardetng 不给出数值置信度，
//! 因此 `ENCODING_DETECTION_MIN_CONFIDENCE` 不再使用：需要「置信度足够」的地方一律采信 chardetng
//! 的结果；带 UTF-8 BOM 的内容按 chardet 的做法记为 `UTF-8-SIG`（解码时去掉 BOM）。

use std::sync::LazyLock;

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, UTF_8};
use regex::Regex;

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

static UTF8_CHARSET: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r#"(?i)charset=["']?utf-8["']?"#).unwrap_or_else(|_| unreachable!())
});

static XML_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^[ \t\n\r\x0b\x0c]*(?:\x{feff})?<\?xml[^>]*encoding[ \t\n\r\x0b\x0c]*=[ \t\n\r\x0b\x0c]*["']([^"']+)["']"#)
        .unwrap_or_else(|_| unreachable!())
});

/// 编码探测策略（`ENCODING_DETECTION_PERFORMANCE_MODE`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetectMode {
    /// 性能模式（默认）：响应头、BOM、正文里的 `charset=utf-8` 依次判断，都没有再用 chardetng
    #[default]
    Performance,
    /// 兼容模式：先用 chardetng（采信其结果），再依次看 BOM、正文、响应头
    Compatible,
}

impl DetectMode {
    /// 由配置项 `ENCODING_DETECTION_PERFORMANCE_MODE` 得到。
    #[must_use]
    pub fn from_performance_flag(performance_mode: bool) -> Self {
        if performance_mode {
            Self::Performance
        } else {
            Self::Compatible
        }
    }
}

/// 探测出的编码；`strip_bom` 对应 Python 的 `utf-8-sig`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detected {
    /// 编码
    pub encoding: &'static Encoding,
    /// 解码时是否去掉开头的 UTF-8 BOM
    pub strip_bom: bool,
}

impl Detected {
    const UTF8: Self = Self {
        encoding: UTF_8,
        strip_bom: false,
    };

    /// 严格解码，遇到非法字节返回 `None`（Python `bytes.decode(encoding)`）。
    #[must_use]
    pub fn decode_strict(&self, content: &[u8]) -> Option<String> {
        let content = if self.strip_bom {
            content.strip_prefix(UTF8_BOM).unwrap_or(content)
        } else {
            content
        };
        self.encoding
            .decode_without_bom_handling_and_without_replacement(content)
            .map(std::borrow::Cow::into_owned)
    }
}

/// chardetng 的猜测（Python `chardet.detect(content)["encoding"]` 的替代）。
#[must_use]
pub fn guess(content: &[u8]) -> Detected {
    if content.starts_with(UTF8_BOM) {
        return Detected {
            encoding: UTF_8,
            strip_bom: true,
        };
    }
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(content, true);
    Detected {
        encoding: detector.guess(None, Utf8Detection::Allow),
        strip_bom: false,
    }
}

fn header_says_utf8(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| UTF8_CHARSET.is_match(ct.as_bytes()))
}

/// HTML 响应的编码（Python `detect_encoding_from_html_response`）。
///
/// 响应头与正文只识别 `charset=utf-8`（与 Python 一致：其他声明交给探测器判断）。
#[must_use]
pub fn detect_html_encoding(
    content: &[u8],
    content_type: Option<&str>,
    mode: DetectMode,
) -> Detected {
    let bom = content.starts_with(UTF8_BOM);
    let body_says_utf8 = || UTF8_CHARSET.is_match(content);
    match mode {
        DetectMode::Performance => {
            if header_says_utf8(content_type) || bom || body_says_utf8() {
                Detected::UTF8
            } else {
                guess(content)
            }
        }
        // chardetng 的结果视作置信度足够，后续 BOM、正文、响应头的判断不会再走到。
        DetectMode::Compatible => guess(content),
    }
}

/// 解码 HTML 响应（Python `get_decoded_html_content`）：按探测出的编码严格解码，失败时改用
/// 探测器猜测的编码并替换非法字节。
#[must_use]
pub fn decode_html(content: &[u8], content_type: Option<&str>, mode: DetectMode) -> String {
    if content.is_empty() {
        return String::new();
    }
    let detected = detect_html_encoding(content, content_type, mode);
    if let Some(text) = detected.decode_strict(content) {
        return text;
    }
    let apparent = guess(content);
    let content = if apparent.strip_bom {
        content.strip_prefix(UTF8_BOM).unwrap_or(content)
    } else {
        content
    };
    apparent
        .encoding
        .decode_without_bom_handling(content)
        .0
        .into_owned()
}

/// XML 声明里的编码（Python `detect_xml_declared_encoding`）：只看前 512 字节中的 ASCII 字符。
#[must_use]
pub fn detect_xml_declared_encoding(content: &[u8]) -> Option<String> {
    let head: String = content
        .iter()
        .take(512)
        .filter(|b| b.is_ascii())
        .map(|b| char::from(*b))
        .collect();
    XML_DECLARATION
        .captures(&head)
        .map(|c| mp_config::py_strip(&c[1]).to_owned())
}

/// HTTP 客户端默认编码是否低可信（latin-1 一类），见 Python `is_low_confidence_http_encoding`。
#[must_use]
pub fn is_low_confidence_http_encoding(encoding: Option<&str>) -> bool {
    encoding.is_some_and(|e| {
        matches!(
            mp_config::py_strip(e)
                .to_lowercase()
                .replace('_', "-")
                .as_str(),
            "iso-8859-1" | "latin-1" | "latin1"
        )
    })
}

/// requests 从响应头推导的编码（`requests.utils.get_encoding_from_headers`）：`charset` 参数；
/// 没有时 `text/*` 为 `ISO-8859-1`，`application/json` 为 `utf-8`。
#[must_use]
pub fn requests_encoding(content_type: Option<&str>) -> Option<String> {
    let content_type = content_type?;
    let mut parts = content_type.split(';');
    let mime = mp_config::py_strip(parts.next().unwrap_or_default());
    let strip = |s: &str| {
        s.trim_matches(|c| c == '"' || c == '\'' || c == ' ')
            .to_owned()
    };
    let mut charset = None;
    for param in parts {
        let param = mp_config::py_strip(param);
        if let Some((key, value)) = param.split_once('=')
            && strip(key).to_lowercase() == "charset"
        {
            // 与 requests 一样后出现的参数覆盖前面的。
            charset = Some(strip(value));
        }
    }
    if charset.is_some() {
        return charset;
    }
    if mime.contains("text") {
        return Some("ISO-8859-1".to_owned());
    }
    if mime.contains("application/json") {
        return Some("utf-8".to_owned());
    }
    None
}

/// 按 Python 编码名找对应的解码器；`utf-8-sig` 去 BOM，其余按 WHATWG 标签（`gb2312` 等映射到超集）。
fn lookup(label: &str) -> Option<Detected> {
    let normalized = label.to_lowercase().replace('_', "-");
    if normalized == "utf-8-sig" || normalized == "utf8-sig" {
        return Some(Detected {
            encoding: UTF_8,
            strip_bom: true,
        });
    }
    Encoding::for_label(normalized.as_bytes()).map(|encoding| Detected {
        encoding,
        strip_bom: false,
    })
}

fn try_decode<'a>(
    content: &[u8],
    candidates: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    let mut seen = Vec::new();
    for candidate in candidates.into_iter().flatten() {
        let label = mp_config::py_strip(candidate);
        if label.is_empty() || seen.contains(&label.to_lowercase()) {
            continue;
        }
        seen.push(label.to_lowercase());
        if let Some(text) = lookup(label).and_then(|d| d.decode_strict(content)) {
            return Some(text);
        }
    }
    None
}

/// 解码 XML 响应（Python `get_decoded_xml_content`）：优先尊重 XML 声明，避免 latin-1 类默认编码吞掉
/// UTF-8 内容。`response_encoding` 为 [`requests_encoding`] 的结果。
#[must_use]
pub fn decode_xml(content: &[u8], response_encoding: Option<&str>, mode: DetectMode) -> String {
    if content.is_empty() {
        return String::new();
    }
    if let Some(declared) = detect_xml_declared_encoding(content)
        && let Some(text) = try_decode(content, [Some(declared.as_str())])
    {
        return text;
    }
    let apparent = guess(content);
    let apparent_name = if apparent.strip_bom {
        "utf-8-sig"
    } else {
        apparent.encoding.name()
    };
    let trusted_response = response_encoding.filter(|e| !is_low_confidence_http_encoding(Some(e)));
    let trusted_apparent =
        Some(apparent_name).filter(|e| !is_low_confidence_http_encoding(Some(e)));
    if mode == DetectMode::Performance
        && let Some(text) = try_decode(content, [Some("utf-8"), trusted_response, trusted_apparent])
    {
        return text;
    }
    if let Some(text) = try_decode(content, [Some(apparent_name)]) {
        return text;
    }
    if mode == DetectMode::Compatible
        && let Some(text) = try_decode(content, [Some("utf-8"), trusted_response, trusted_apparent])
    {
        return text;
    }
    if let Some(text) = try_decode(
        content,
        [
            Some(apparent_name),
            Some("utf-8"),
            Some(apparent_name),
            response_encoding,
        ],
    ) {
        return text;
    }
    String::from_utf8_lossy(content).into_owned()
}
