//! 页面上的登录与签到证据（原 `result.py`）。
//!
//! 只看用户看得见的内容：脚本、注释、模板和隐藏元素里的文字都不算；没有明确的完成提示时，登录状态、HTTP 200 或签到按钮消失都不
//! 说明已经签到。

use std::sync::LazyLock;

use mp_lxml::{Document, Node};
use mp_site_access::page;
use regex::Regex;

/// 宿主只认三个挑战页标题，这里补充常见挑战页与拦截页的标题片段。
const CHALLENGE_TITLES: [&str; 9] = [
    "just a moment",
    "attention required",
    "checking your browser",
    "verifying you are human",
    "one more step",
    "ddos-guard",
    "请稍候",
    "人机验证",
    "安全验证",
];
/// 挑战页与拦截页的正文特征。正常页面也会带 `challenge-platform` 的脚本，单凭它不算。
const CHALLENGE_BODIES: [&str; 9] = [
    "cf_chl_opt",
    "challenge-platform/h/",
    "orchestrate/chl_page",
    "cf-browser-verification",
    "cf-error-details",
    "attention required! | cloudflare",
    "verifying you are human",
    "enable javascript and cookies to continue",
    "checking your browser before accessing",
];

macro_rules! pattern {
    ($name:ident, $text:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).expect("固定正则"));
    };
}

pattern!(SPACE, r"\s+");
pattern!(
    HIDDEN_STYLE,
    r"(?i)(?:display\s*:\s*none|visibility\s*:\s*hidden)"
);
pattern!(LOGOUT, r"(?i)\b(?:logout|logoff|signout)\b");
pattern!(
    NEGATIVE,
    r"(?:签到|簽到)(?:失败|失敗|未成功)|(?:未|没有|沒有)(?:签到|簽到)成功"
);
pattern!(
    NOT_YET,
    r"^(?:(?:您|你)?(?:今天|今日)?(?:尚未|还未|還未|未|没有|沒有)(?:签到|簽到)[！!。.]?)$"
);
pattern!(
    DONE,
    concat!(
        r"^(?:(?:签到成功|簽到成功|(?:今日|今天)(?:已签到|已簽到|已经签到|已經簽到)|已经打卡)[✓✔✅]?[！!。.]?",
        r"(?:[（(]连续\d+天[，,]今日获得\d+魔力值[）)])?)$"
    )
);
pattern!(
    DONE_BARE,
    r"^(?:(?:已签到|已簽到|已经签到|已經簽到)[！!。.]?)$"
);
pattern!(
    REWARD,
    concat!(
        r"(?:您|你)(?:今天|今日)(?:已(?:经)?签(?:到|过到)|已經簽到)(?:过|過|了)|",
        r"(?:本次|此次)(?:签到|簽到)(?:您)?(?:获得|獲得)(?:了)?\d|(?:签到|簽到)已得\d|",
        r"(?:今天|今日)(?:签到|簽到)(?:您|你)?(?:获得|獲得)(?:了)?\d+(?:点|點)魔力值"
    )
);
pattern!(
    ATTENDED,
    concat!(
        r"(?i)You have already attend, no refresh please\.|",
        r"You have already attended \d+ days, Continuous \d+ days, this time you will get \d+ bonus\."
    )
);
pattern!(ACTION_PREFIX, r"^(?:模拟登录|登录|签到)失败\s*[，,:：]?\s*");
pattern!(PIXELS, r"\d+px");
pattern!(NUMBERED, r"#\d+");

/// 去掉全部空白。
pub(crate) fn squeeze(text: &str) -> String {
    SPACE.replace_all(text, "").into_owned()
}

/// 连续空白换成一个空格，去掉首尾空白。
pub(crate) fn collapse(text: &str) -> String {
    let text = SPACE.replace_all(text, " ");
    mp_config::py_strip(&text).to_owned()
}

/// 去掉动作前缀后合并失败原因，相同的只留一个。
pub(crate) fn merge_failures(messages: &[&str]) -> String {
    let mut reasons: Vec<(String, String)> = Vec::new();
    for part in messages.iter().flat_map(|text| text.split(['；', ';'])) {
        let part = ACTION_PREFIX.replace(mp_config::py_strip(part), "");
        let reason = mp_config::py_strip(&part).to_owned();
        let key = SPACE.replace_all(&reason, " ");
        let key = key.trim_end_matches(['！', '!', '。', '.']).to_owned();
        if !key.is_empty() && reasons.iter().all(|(seen, _)| *seen != key) {
            reasons.push((key, reason));
        }
    }
    let reasons: Vec<String> = reasons.into_iter().map(|(_, reason)| reason).collect();
    reasons.join("；")
}

/// 保留下来的页面内容。
enum Piece {
    Text(String),
    Element(String),
}

/// 不显示的元素；它后面的文字仍然显示。
fn never_shown(node: Node<'_>) -> bool {
    matches!(
        node.name(),
        "" | "head" | "script" | "style" | "template" | "noscript" | "textarea"
    ) || node.get("hidden").is_some()
        || node.get("aria-hidden") == Some("true")
        || (node.name() == "input" && node.get("type") == Some("hidden"))
}

fn push_text(pieces: &mut Vec<Piece>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Piece::Text(last)) = pieces.last_mut() {
        last.push_str(text);
    } else {
        pieces.push(Piece::Text(text.to_owned()));
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 用样式隐藏的元素连同紧跟着的文字一起去掉（`lxml` 的 `remove` 就是这样）。
fn styled_away(node: Node<'_>) -> bool {
    node.get("style")
        .is_some_and(|style| HIDDEN_STYLE.is_match(style))
}

fn write_children(node: Node<'_>, out: &mut String) {
    let mut pieces = Vec::new();
    push_text(&mut pieces, node.text().unwrap_or_default());
    let mut dropping = false;
    for child in node.children() {
        if !never_shown(child) {
            dropping = styled_away(child);
            if !dropping {
                let mut text = String::new();
                write_element(child, &mut text);
                pieces.push(Piece::Element(text));
            }
        }
        if !dropping {
            push_text(&mut pieces, child.tail().unwrap_or_default());
        }
    }
    for piece in pieces {
        match piece {
            Piece::Text(text) => out.push_str(&escape(&text)),
            Piece::Element(html) => out.push_str(&html),
        }
    }
}

const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "frame", "hr", "img", "input", "link", "meta", "param",
    "source", "wbr",
];

fn write_element(node: Node<'_>, out: &mut String) {
    let name = node.name();
    out.push('<');
    out.push_str(name);
    for (key, value) in node.attributes() {
        let value = escape(value).replace('"', "&quot;");
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        out.push_str(&value);
        out.push('"');
    }
    out.push('>');
    if VOID.contains(&name) {
        return;
    }
    write_children(node, out);
    out.push_str("</");
    out.push_str(name);
    out.push('>');
}

/// 用户看得见的那部分页面。
pub(crate) fn visible_html(source: &str) -> String {
    let Some(document) = Document::html(source) else {
        return String::new();
    };
    let mut out = String::new();
    write_element(document.root(), &mut out);
    out
}

fn elements<'a>(document: &'a Document, xpath: &str) -> Vec<Node<'a>> {
    document.root().select(xpath).expect("固定的 XPath")
}

/// 人机验证页或拦截页：宿主认识的特征之外，再看标题与正文。
#[must_use]
pub fn is_challenge_page(source: &str) -> bool {
    if source.is_empty() {
        return false;
    }
    if page::under_challenge(source) {
        return true;
    }
    let lowered = source.to_lowercase();
    if CHALLENGE_BODIES.iter().any(|mark| lowered.contains(mark)) {
        return true;
    }
    let Some(document) = Document::html(source) else {
        return false;
    };
    let title: Vec<String> = elements(&document, "//title//text()")
        .into_iter()
        .map(Node::string)
        .collect();
    let title = collapse(&title.join(" ")).to_lowercase();
    CHALLENGE_TITLES.iter().any(|mark| title.contains(mark))
}

/// 看得见的密码框。
fn has_password(document: &Document) -> bool {
    elements(document, "//input").into_iter().any(|input| {
        input
            .get("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
    })
}

/// 看得见的登录表单：页面确实在要密码，才说明 Cookie 已经失效。
#[must_use]
pub fn has_login_form(source: &str) -> bool {
    Document::html(&visible_html(source)).is_some_and(|document| has_password(&document))
}

/// 看得见的用户导航或退出入口；人机验证页和带登录表单的页面不算。
#[must_use]
pub fn has_login_evidence(source: &str) -> bool {
    const PLACES: [&str; 6] = [
        "href",
        "action",
        "formaction",
        "data-url",
        "onclick",
        "lay-on",
    ];
    const LABELS: [&str; 5] = ["退出登录", "退出登錄", "登出", "logout", "signout"];
    if is_challenge_page(source) {
        return false;
    }
    let source = visible_html(source);
    let Some(document) = Document::html(&source) else {
        return false;
    };
    if has_password(&document) {
        return false;
    }
    if page::is_logged_in(&source) {
        return true;
    }
    let entries = "//a | //button | //form | //*[@role='button'] | //shark-icon-button";
    elements(&document, entries).into_iter().any(|node| {
        let points = |name: &&str| node.get(name).is_some_and(|value| LOGOUT.is_match(value));
        PLACES.iter().any(points)
            || (node.name() != "form"
                && LABELS.contains(&squeeze(&node.string()).to_lowercase().as_str()))
    })
}

/// 按钮上的字：`value`，没有时用内容。
fn label(node: Node<'_>) -> String {
    match node.get("value").filter(|value| !value.is_empty()) {
        Some(value) => squeeze(value),
        None => squeeze(&node.string()),
    }
}

/// 看得见的当天完成提示或本次奖励；还能签到的表单和否定的提示优先，按没有签到算。
#[must_use]
pub fn has_signin_evidence(source: &str) -> bool {
    const BUTTONS: [&str; 8] = [
        "签到",
        "簽到",
        "立即签到",
        "立即簽到",
        "每日签到",
        "打卡",
        "checkin",
        "checkinnow",
    ];
    if is_challenge_page(source) {
        return false;
    }
    let Some(document) = Document::html(&visible_html(source)) else {
        return false;
    };
    if !elements(&document, "//input[@type='password']").is_empty() {
        return false;
    }
    let texts: Vec<String> = elements(&document, "//text()")
        .into_iter()
        .map(Node::string)
        .collect();
    let text = collapse(&texts.join(" "));
    let compact = squeeze(&text);
    if NEGATIVE.is_match(&compact) {
        return false;
    }
    let buttons = elements(&document, "//input[@type='submit'] | //button");
    if buttons
        .into_iter()
        .any(|node| BUTTONS.contains(&label(node).to_lowercase().as_str()))
    {
        return false;
    }
    let all = elements(&document, "//*");
    if all
        .iter()
        .any(|node| NOT_YET.is_match(&squeeze(&node.string())))
    {
        return false;
    }
    let whole = squeeze(source);
    let shown = all.into_iter().any(|node| {
        let kind = node.get("type").unwrap_or_default().to_lowercase();
        if node.name() == "input" && !matches!(kind.as_str(), "button" | "submit") {
            return false;
        }
        let label = label(node);
        // 单独的“已签到”只认接口直接返回的这几个字和签到状态控件，日历里的图例和历史格子不算。
        DONE.is_match(&label)
            || (DONE_BARE.is_match(&label)
                && (whole == label
                    || matches!(node.name(), "input" | "button")
                    || (node.name() == "a"
                        && node
                            .get("href")
                            .is_some_and(|href| href.contains("attendance.php")))))
    });
    shown || REWARD.is_match(&compact) || ATTENDED.is_match(&text)
}

/// 专用签到自己认的提示（原 `sign_in_result`）：`marks` 是正则，带 `<` 或 `value=` 的查页面源码，其余只查文字，属性里的不算。
/// `mark_wins` 为真时，页面别处出现“签到失败”之类的字样也不推翻它。
pub(crate) fn shows(source: &str, marks: &[&str], mark_wins: bool) -> bool {
    let html = visible_html(source);
    let html = PIXELS.replace_all(&html, "");
    let html = NUMBERED.replace_all(&html, "");
    let text = Document::html(&html).map_or_else(String::new, |page| page.root().string());
    let found = marks.iter().any(|mark| {
        let place = if mark.contains('<') || mark.contains("value=") {
            &*html
        } else {
            &text
        };
        Regex::new(mark).expect("固定正则").is_match(place)
    });
    found && (mark_wins || !NEGATIVE.is_match(&text))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::contract;

    #[test]
    fn pages_are_judged_like_the_original() {
        for sample in contract()["pages"].as_array().unwrap() {
            let html = sample["html"].as_str().unwrap();
            let judged = json!({
                "name": sample["name"],
                "html": html,
                "is_challenge_page": is_challenge_page(html),
                "has_login_form": has_login_form(html),
                "has_login_evidence": has_login_evidence(html),
                "has_signin_evidence": has_signin_evidence(html),
            });
            assert_eq!(&judged, sample);
        }
    }

    #[test]
    fn marks_are_found_like_the_original() {
        for sample in contract()["marks"].as_array().unwrap() {
            let marks = sample["marks"].as_array().unwrap().iter();
            let marks: Vec<&str> = marks.map(|mark| mark.as_str().unwrap()).collect();
            let html = sample["html"].as_str().unwrap();
            assert_eq!(
                json!(shows(html, &marks, false)),
                sample["found"],
                "{sample}"
            );
        }
    }
}
