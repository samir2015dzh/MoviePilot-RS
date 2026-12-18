//! 限流识别：`app/domain/torrent.py` 的 `rate_limit_cooldown` 与
//! `app/application/torrent/download.py` 的 `torrent_rate_limit_error`。

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::transport::TorrentResponse;

static DAILY_SCOPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[当當]天|每天|每日|今日|daily").expect("正则合法"));
static DAILY_ACTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"下载|下載|download").expect("正则合法"));
static DAILY_LIMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"最多|上限|限[额額]|次[数數]|limit|quota").expect("正则合法"));
// 时长只识别 ASCII 数字（Python `\d` 还接受其他文字的十进制数字，站点提示中不会出现）
static FREQUENCY_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"request frequency limit,?\s*please try in\s+([0-9]+)\s+seconds?")
        .expect("正则合法")
});
static WAIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9]+)\s*(秒|分[钟鐘]?|小[时時]|seconds?|minutes?|hours?)").expect("正则合法")
});
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").expect("正则合法"));
static FREQUENCY_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Request\s+frequency\s+limit,?\s*please\s+try\s+in\s+\d+\s+seconds?\.?")
        .expect("正则合法")
});

const KEYWORDS: [&str; 12] = [
    "限流",
    "流控",
    "请求太多",
    "请求过多",
    "请求频繁",
    "请求过于频繁",
    "請求太多",
    "請求過多",
    "請求頻繁",
    "請求過於頻繁",
    "too many requests",
    "rate limit",
];

/// 十进制数字串转整数，超出范围时取上限（Python 整数无上限）。
fn saturating_number(digits: &str) -> u64 {
    digits.parse::<u64>().unwrap_or(u64::MAX)
}

/// `rate_limit_cooldown`：识别种子下载限流语义并返回冷却秒数；未知错误返回 `None`。
#[must_use]
pub fn rate_limit_cooldown(message: Option<&str>) -> Option<u64> {
    let text = message.unwrap_or("").to_lowercase();
    if DAILY_SCOPE.is_match(&text) && DAILY_ACTION.is_match(&text) && DAILY_LIMIT.is_match(&text) {
        return Some(86400);
    }
    if let Some(caps) = FREQUENCY_LIMIT.captures(&text) {
        return Some(saturating_number(&caps[1]).max(1));
    }
    if !KEYWORDS.iter().any(|keyword| text.contains(keyword)) {
        return None;
    }
    let Some(caps) = WAIT.captures(&text) else {
        return Some(3600);
    };
    let unit = &caps[2];
    let multiplier = if unit.starts_with('小') || unit.starts_with("hour") {
        3600
    } else if unit.starts_with('分') || unit.starts_with("minute") {
        60
    } else {
        1
    };
    Some(
        saturating_number(&caps[1])
            .saturating_mul(multiplier)
            .max(3600),
    )
}

/// `bytes.lstrip()`：去掉开头的 ASCII 空白。
pub(crate) fn lstrip_bytes(content: &[u8]) -> &[u8] {
    let start = content
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c'))
        .unwrap_or(content.len());
    &content[start..]
}

/// Python 真值判断（JSON 值）。
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str.split()` 后以单个空格连接。
fn collapse_whitespace(text: &str) -> String {
    text.split(crate::pyurl::py_isspace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `torrent_rate_limit_error`：在种子解析前提取 JSON 或 HTML 中明确的限流提示。
///
/// JSON 正文按 UTF-8 解析（Python `json.loads` 还会识别 UTF-16/32 编码）。
#[must_use]
pub fn torrent_rate_limit_error(response: Option<&TorrentResponse>) -> Option<String> {
    let response = response?;
    let stripped = lstrip_bytes(&response.content);
    if stripped.starts_with(b"{") {
        let payload: Value = serde_json::from_slice(&response.content).unwrap_or(Value::Null);
        if let Value::Object(map) = &payload {
            let message = map
                .get("message")
                .filter(|v| json_truthy(v))
                .or_else(|| map.get("msg"));
            if let Some(Value::String(message)) = message
                && rate_limit_cooldown(Some(message)).is_some()
            {
                return Some(format!("站点限流：{message}"));
            }
        }
    }
    if matches!(response.status, 403 | 429) || stripped.starts_with(b"<") {
        let text = TAG.replace_all(&response.text, " ");
        if let Some(found) = FREQUENCY_SENTENCE.find(&text) {
            return Some(format!("站点限流：{}", collapse_whitespace(found.as_str())));
        }
    }
    if response.status == 429 {
        return Some("触发站点流控，请稍后重试".to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_rules() {
        assert_eq!(
            rate_limit_cooldown(Some("今日下载次数已达上限")),
            Some(86400)
        );
        assert_eq!(
            rate_limit_cooldown(Some("Request frequency limit, please try in 30 seconds.")),
            Some(30)
        );
        assert_eq!(
            rate_limit_cooldown(Some("请求过于频繁，请 5 分钟后再试")),
            Some(3600)
        );
        assert_eq!(rate_limit_cooldown(Some("限流，2小时后再试")), Some(7200));
        assert_eq!(rate_limit_cooldown(Some("rate limit")), Some(3600));
        assert_eq!(rate_limit_cooldown(Some("其他错误")), None);
        assert_eq!(rate_limit_cooldown(None), None);
    }
}
