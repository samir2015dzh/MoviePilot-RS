//! 判断聊天文本是否像影视标题（Python `app/domain/title.py`、`app/foundation/url.py` 的 `is_link`）。

use std::sync::LazyLock;

use mp_notify::py;
use regex::Regex;

const MAX_TITLE_WORDS: usize = 10;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("固定的正则表达式")
}

static NON_TITLE: LazyLock<Regex> = LazyLock::new(|| regex(r"^#|^请[问帮你]|[?？]$|^继续$"));
static CHAT_INTENT: LazyLock<Regex> = LazyLock::new(|| {
    regex("帮我|请问|怎么|如何|为什么|可以|能否|推荐|介绍|谢谢|想看|找一下|搜一下")
});
static FEATURE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)第\s*[0-9一二三四五六七八九十百零]+\s*[季集]|S\d{1,2}(?:E\d{1,4})?|E\d{1,4}|(?:19|20)\d{2}",
    )
});
static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| regex(r#"[\s\-_.:：·'"()\[\]【】]+"#));
static LINK: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^(?:(?:http|https|ftp|ftps|sftp|ws|wss)://|[a-zA-Z0-9.-]+(?:\.[a-zA-Z]{2,})?\n?$)")
});

/// 受支持协议的链接、IP 或域名；纯英文单词也算（同 Python）。
#[must_use]
pub fn is_link(value: &str) -> bool {
    LINK.is_match(value)
}

/// 短文本具备影视标题特征，而不是对话或链接。
#[must_use]
pub fn is_media_title_like(value: &str) -> bool {
    let normalized = py::collapse_whitespace(value);
    let normalized = py::strip(&normalized);
    if normalized.is_empty()
        || NON_TITLE.is_match(normalized)
        || count_words(normalized) > MAX_TITLE_WORDS
        || normalized.contains("://")
        || normalized.starts_with("magnet:?")
        || CHAT_INTENT.is_match(normalized)
        || normalized.contains(['，', '。', '！', '？', '!', '?', ',', '；', ';'])
    {
        return false;
    }
    let candidate = FEATURE.replace_all(normalized, "");
    let candidate = SEPARATOR.replace_all(&candidate, "");
    candidate.chars().count() >= 2
        && candidate
            .chars()
            .any(|c| c.is_ascii_alphabetic() || ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// `count_words`：汉字数加英文单词数。
fn count_words(value: &str) -> usize {
    let chinese = value
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fa5}').contains(c))
        .count();
    let english = value
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .count();
    chinese + english
}
