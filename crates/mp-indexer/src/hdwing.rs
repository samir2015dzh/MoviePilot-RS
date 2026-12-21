//! `HDWinG` 列表页的促销标识补全（纯函数部分）。
//!
//! 对齐 Python `app/modules/indexer/spider/hdwing.py`：列表页只输出按种子 ID 标记的占位符，促销状态要
//! 带 CSRF 令牌批量请求 `ajax_promotion.php` 取回，再填回占位符，通用选择器才能识别优惠。这里提供请求
//! 前的判断（占位符、Turnstile 门控、CSRF）、接口载荷的校验与净化（剔除注释、脚本等不渲染容器与隐藏
//! 蜜罐）以及填回占位符；发请求与站点限流由索引器模块（工单 #67）负责。

use std::collections::BTreeMap;
use std::sync::LazyLock;

use ego_tree::NodeId;
use fancy_regex::{Captures, Regex};
use scraper::{ElementRef, Html, Node};
use serde_json::Value;

use crate::engine::py_str;

/// 促销状态接口路径（相对站点根地址）。
pub const PROMOTION_PAGE: &str = "ajax_promotion.php";
/// 列表页路径（促销请求的 Referer，相对站点根地址）。
pub const TORRENTS_PAGE: &str = "torrents.php";

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?P<opening><span\b(?=[^>]*\sclass\s*=\s*(['"])(?:[^'"]*\s)?sp_state_placeholder"#,
        r#"(?:\s[^'"]*)?\2)(?=[^>]*\sid\s*=\s*(['"])(?P<id>\d+)\3)[^>]*>)\s*(?P<closing></span\s*>)"#,
    ))
    .expect("固定正则")
});
static CSRF_META_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)<meta\b(?=[^>]*\sname\s*=\s*(['"])x-csrf\1)"#,
        r#"(?=[^>]*\scontent\s*=\s*(['"])(?P<token>[^'"]+)\2)[^>]*>"#,
    ))
    .expect("固定正则")
});
static CSRF_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)logout\.php\?[^'"<>]*?\bcsrf=([\w-]+)"#).expect("固定正则"));
static TURNSTILE_GATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?is)<[^>]*\bid\s*=\s*(['"])turnstile_gate\1[^>]*>"#,
        r#"|<script\b[^>]*>(?:(?!</script>).)*?\bajax_turnstile\.php\b"#,
    ))
    .expect("固定正则")
});

/// 促销补全前的判断结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionPlan {
    /// 页面没有占位符，不需要补全。
    NoPlaceholder,
    /// 促销查询受 Turnstile 门控，未验证请求只会拿到蜜罐，跳过补全。
    TurnstileGated,
    /// 页面缺少占位符 ID 或 CSRF 令牌，跳过补全。
    MissingToken,
    /// 需要请求促销接口：表单为 `ids[]`（每个 ID 一项）与 `csrf`。
    Request {
        /// 去重后的种子 ID（保持出现顺序）。
        torrent_ids: Vec<String>,
        /// CSRF 令牌。
        csrf: String,
    },
}

/// 判断列表页是否需要以及能否请求促销接口。
#[must_use]
pub fn promotion_plan(html_text: &str) -> PromotionPlan {
    if !html_text.contains("sp_state_placeholder") {
        return PromotionPlan::NoPlaceholder;
    }
    if is_turnstile_gated(html_text) {
        return PromotionPlan::TurnstileGated;
    }
    let torrent_ids = placeholder_ids(html_text);
    match extract_csrf(html_text) {
        Some(csrf) if !torrent_ids.is_empty() => PromotionPlan::Request { torrent_ids, csrf },
        _ => PromotionPlan::MissingToken,
    }
}

/// 页面里占位符的种子 ID（去重，保持出现顺序）。
#[must_use]
pub fn placeholder_ids(html_text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for captures in PLACEHOLDER_RE.captures_iter(html_text).flatten() {
        if let Some(id) = captures.name("id")
            && !ids.iter().any(|existing| existing == id.as_str())
        {
            ids.push(id.as_str().to_string());
        }
    }
    ids
}

/// 读取 CSRF 令牌：优先 `<meta name="x-csrf">`，回退到退出链接参数。
#[must_use]
pub fn extract_csrf(html_text: &str) -> Option<String> {
    if let Ok(Some(captures)) = CSRF_META_RE.captures(html_text)
        && let Some(token) = captures.name("token")
    {
        return Some(token.as_str().to_string());
    }
    CSRF_LINK_RE
        .captures(html_text)
        .ok()
        .flatten()
        .and_then(|captures| captures.get(1))
        .map(|token| token.as_str().to_string())
}

/// 页面是否要求先完成 Turnstile 校验。
#[must_use]
pub fn is_turnstile_gated(html_text: &str) -> bool {
    TURNSTILE_GATE_RE.is_match(html_text).unwrap_or(false)
}

/// 校验促销接口载荷并提取每条种子的可见促销片段；结构异常或全部不可见时为空。
#[must_use]
pub fn parse_promotion_response(payload: &Value) -> BTreeMap<String, String> {
    let Some(result) = payload.as_object() else {
        return BTreeMap::new();
    };
    if result.get("status").and_then(Value::as_f64) != Some(200.0) {
        return BTreeMap::new();
    }
    let Some(Value::Object(states)) = result.get("message") else {
        return BTreeMap::new();
    };
    let mut promotion = BTreeMap::new();
    for (torrent_id, state) in states {
        let state = match state {
            Value::Object(state) => state.clone(),
            other if !truthy(other) => serde_json::Map::new(),
            _ => return BTreeMap::new(),
        };
        let text = |key: &str| {
            state
                .get(key)
                .filter(|value| truthy(value))
                .map(py_str)
                .unwrap_or_default()
        };
        let fragment = format_promotion_fragment(&text("sp_state"), &text("timeout"));
        if !fragment.is_empty() {
            promotion.insert(torrent_id.clone(), fragment);
        }
    }
    promotion
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Bool(true) => true,
    }
}

/// 净化并组装单条种子的促销标识与限时信息：`<p>标识</p>限时`，都不可见时为空。
#[must_use]
pub fn format_promotion_fragment(sp_state: &str, timeout: &str) -> String {
    let state = sanitize_promotion_part(sp_state);
    let timeout = sanitize_promotion_part(timeout);
    if state.is_empty() && timeout.is_empty() {
        return String::new();
    }
    format!("<p>{state}</p>{timeout}")
}

/// 把促销片段填回列表页占位符；没有对应片段的占位符保持原样。
#[must_use]
pub fn inject_promotions(html_text: &str, promotion: &BTreeMap<String, String>) -> String {
    if !html_text.contains("sp_state_placeholder") || promotion.is_empty() {
        return html_text.to_string();
    }
    PLACEHOLDER_RE
        .replace_all(html_text, |captures: &Captures<'_>| {
            let whole = captures.get(0).map_or("", |matched| matched.as_str());
            let id = captures.name("id").map_or("", |matched| matched.as_str());
            match promotion.get(id) {
                Some(fragment) => format!(
                    "{}{fragment}{}",
                    captures
                        .name("opening")
                        .map_or("", |matched| matched.as_str()),
                    captures
                        .name("closing")
                        .map_or("", |matched| matched.as_str()),
                ),
                None => whole.to_string(),
            }
        })
        .into_owned()
}

/// 内联样式是否把元素声明为不可见（`display:none`、`visibility:hidden|collapse`、`opacity:0`）。
fn has_hidden_style(style: &str) -> bool {
    style.split(';').any(|declaration| {
        let Some((property, value)) = declaration.split_once(':') else {
            return false;
        };
        let property = property.trim().to_lowercase();
        let mut value = value.trim().to_lowercase();
        if let Some(stripped) = value.strip_suffix("!important") {
            value = stripped.trim().to_string();
        }
        match property.as_str() {
            "display" => value == "none",
            "visibility" => value == "hidden" || value == "collapse",
            "opacity" => value.parse::<f64>().is_ok_and(|opacity| opacity == 0.0),
            _ => false,
        }
    })
}

fn is_hidden_node(node: &Node) -> bool {
    match node {
        Node::Element(element) => {
            matches!(element.name(), "script" | "style" | "noscript" | "template")
                || element
                    .attrs()
                    .any(|(name, _)| name.eq_ignore_ascii_case("hidden"))
                || element.attr("style").is_some_and(has_hidden_style)
        }
        Node::Text(_) => false,
        _ => true,
    }
}

/// 把单段促销 HTML 当独立片段解析，剔除注释、不渲染容器与隐藏元素后输出可见部分。
fn sanitize_promotion_part(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let mut fragment = Html::parse_fragment(&format!("<div>{raw}</div>"));
    let Some(wrapper_id) = fragment
        .root_element()
        .children()
        .filter_map(ElementRef::wrap)
        .find(|element| element.value().name() == "div")
        .map(|element| element.id())
    else {
        return String::new();
    };
    let hidden: Vec<NodeId> = fragment
        .tree
        .get(wrapper_id)
        .map(|wrapper| {
            wrapper
                .descendants()
                .skip(1)
                .filter(|node| is_hidden_node(node.value()))
                .map(|node| node.id())
                .collect()
        })
        .unwrap_or_default();
    for id in hidden {
        if let Some(mut node) = fragment.tree.get_mut(id) {
            node.detach();
        }
    }
    let Some(wrapper) = fragment.tree.get(wrapper_id).and_then(ElementRef::wrap) else {
        return String::new();
    };
    let has_elements = wrapper.children().any(|child| child.value().is_element());
    if !has_elements && wrapper.text().collect::<String>().trim().is_empty() {
        return String::new();
    }
    wrapper.inner_html().trim().to_string()
}
