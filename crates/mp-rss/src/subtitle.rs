//! 从 RSS 描述取副标题与标签（官方 v3.3.5 的 0dca682ef 与 c63b21009）。
//!
//! 订阅模式为 RSS 时，过滤规则里的中字、特效等多半写在副标题里。描述可能是整页详情，只有短的、或明确标出“副标题”的才用。

use std::sync::LazyLock;

use regex::Regex;

use crate::link::unescape;

const MAX_SUBTITLE: usize = 200;
const MAX_LABEL: usize = 24;
const MAX_LINES: usize = 3;
/// 出现其中一个就是详情正文。
const DETAIL_MARKS: &[&str] = &[
    "<img",
    "<table",
    "<fieldset",
    "<iframe",
    "<script",
    "<style",
    "[img]",
    "[quote]",
    "mediainfo",
    "◎译",
    "◎譯",
    "◎片",
    "◎年",
    "unique id",
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("固定的正则合法")
}

static BREAK: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)<br\s*/?>|</(?:p|div|li|tr|h[1-6])>"));
static TAG: LazyLock<Regex> = LazyLock::new(|| regex("<[^>]+>"));
static BADGE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)<span\b[^>]*class=["'](?:[^"']*[\s_-])?(?:tag|tags|label|labels|badge)(?:[\s_-][^"']*)?["'][^>]*>([^<]{1,40})</span>"#,
    )
});
/// 指向影视资料站的链接，文字只是“豆瓣”“TMDB”这类来源名。
static MEDIA_LINK: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?is)<a\b[^>]*\bhref=["']https?://(?:[\w-]+\.)*(?:themoviedb\.org|douban\.com|imdb\.com|bgm\.tv|thetvdb\.com)[/"'][^>]*>.*?</a>"#,
    )
});
static SUBTITLE_LINE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?im)^\s*(?:副标题|副標題|subtitle)\s*[:：]\s*(.+)$"));
static LABEL_LINE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?im)^\s*(?:标签|標籤|tags?)\s*[:：]\s*(.+)$"));

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plain(html: &str) -> String {
    unescape(&TAG.replace_all(html, " "))
}

/// 拆分、去重后的短标签，保留首次出现的顺序。
fn labels<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for value in values {
        for part in plain(value).split([',', '，', '、', ';', '|', '/']) {
            let label = squeeze(part);
            let label = label.trim_matches(['[', ']', '【', '】', '(', ')', '（', '）']);
            let known = |known: &String| known.to_lowercase() == label.to_lowercase();
            if !label.is_empty() && label.chars().count() <= MAX_LABEL && !found.iter().any(known) {
                found.push(label.to_owned());
            }
        }
    }
    found
}

fn subtitle(html: &str) -> Option<String> {
    let text = squeeze(&plain(html));
    (!text.is_empty() && text.chars().count() <= MAX_SUBTITLE).then_some(text)
}

/// 描述里的副标题与标签；副标题与标题相同、描述只有资料站链接时没有副标题。
pub(crate) fn from_description(description: &str, title: &str) -> (Option<String>, Vec<String>) {
    if description.trim().is_empty() {
        return (None, Vec::new());
    }
    let badges = BADGE.captures_iter(description);
    let mut tags: Vec<&str> = badges
        .filter_map(|found| Some(found.get(1)?.as_str()))
        .collect();
    let lines = plain(&BREAK.replace_all(description, "\n"));
    let filled: Vec<String> = lines
        .lines()
        .map(squeeze)
        .filter(|line| !line.is_empty())
        .collect();
    let lowered = description.to_lowercase();
    let detailed = DETAIL_MARKS.iter().any(|mark| lowered.contains(mark))
        || filled.len() > MAX_LINES
        || filled.join(" ").chars().count() > MAX_SUBTITLE;
    if detailed {
        let named = SUBTITLE_LINE.captures(&lines);
        let named = named.and_then(|found| subtitle(found.get(1)?.as_str()));
        let listed = LABEL_LINE.captures_iter(&lines);
        tags.extend(listed.filter_map(|found| Some(found.get(1)?.as_str())));
        return (named, labels(tags.into_iter()));
    }
    let without_links = MEDIA_LINK.replace_all(description, " ");
    let only_links = without_links != description
        && !plain(&without_links)
            .chars()
            .any(|c| c.is_alphanumeric() || c == '_');
    let text = (!only_links).then(|| subtitle(description)).flatten();
    let text = text.filter(|text| *text != squeeze(title));
    (text, labels(tags.into_iter()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_short_descriptions_become_subtitles() {
        let long = "长".repeat(201);
        let cases = [
            ("", None, vec![]),
            ("第1集 | 中字&amp;特效", Some("第1集 | 中字&特效"), vec![]),
            ("  Movie.2026  ", None, vec![]),
            (
                r#"<span class="tag">中字</span> <span class="badge tags">官方, DIY</span> 导演剪辑版"#,
                Some("中字 官方, DIY 导演剪辑版"),
                vec!["中字", "官方", "DIY"],
            ),
            // 只有评分来源的链接不是副标题，后面有正文的照常用。
            (
                r#"<a href="https://movie.douban.com/subject/1/">豆瓣</a> / <a href="https://www.themoviedb.org/movie/1">TMDB</a>"#,
                None,
                vec![],
            ),
            (
                r#"<a href="https://movie.douban.com/subject/1/">豆瓣</a> 国语中字"#,
                Some("豆瓣 国语中字"),
                vec![],
            ),
            // 整页详情只取明确标出来的。
            (
                "<img src='a.jpg'><p>副标题：全 12 集</p><p>标签：中字/完结</p><p>简介</p>",
                Some("全 12 集"),
                vec!["中字", "完结"],
            ),
            ("一<br>二<br>三<br>四", None, vec![]),
            (long.as_str(), None, vec![]),
        ];
        for (description, text, tags) in cases {
            let found = from_description(description, "Movie.2026");
            assert_eq!(found.0.as_deref(), text, "{description}");
            assert_eq!(found.1, tags, "{description}");
        }
    }
}
