//! 站点页面规则：登录状态（`SiteUtils.is_logged_in`）、挑战页（`under_challenge`）、页面地址与请求头校验
//! （`app/domain/site.py`、`app/adapters/network/cloudflare.py`）。

use std::sync::LazyLock;

use mp_torrent::pyurl::{UrlError, urljoin};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};

/// 挑战页标题（忽略大小写整体比较）。
const CHALLENGE_TITLES: [&str; 3] = ["just a moment...", "请稍候…", "ddos-guard"];

static CHALLENGE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(concat!(
        "#cf-challenge-running, .ray_id, .attack-box, #cf-please-wait, #challenge-spinner, ",
        "#trk_jschal_js, td.info #js_info, div.vc div.text-box h2"
    ))
    .expect("选择器合法")
});
static TITLE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("title").expect("选择器合法"));
static NOSCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</?noscript[^>]*>").expect("正则合法"));

/// 解析页面。`html5ever` 把 `noscript` 的内容当文本，libxml2 当普通元素，这里先去掉标签以保持一致。
fn parse(html: &str) -> Html {
    Html::parse_document(&NOSCRIPT.replace_all(html, ""))
}

fn attr_contains(element: ElementRef<'_>, name: &str, needle: &str) -> bool {
    element.attr(name).is_some_and(|v| v.contains(needle))
}

/// 登出、个人中心等只有登录后才出现的入口。
fn is_user_entry(element: ElementRef<'_>) -> bool {
    match element.value().name() {
        "a" => {
            ["href", "data-url", "onclick", "lay-on"]
                .iter()
                .any(|name| attr_contains(element, name, "logout"))
                || attr_contains(element, "href", "mybonus")
                || attr_contains(element, "href", "usercp")
                || element.attr("id") == Some("myitem")
        }
        "form" => attr_contains(element, "action", "logout"),
        "div" => element.attr("class") == Some("user-info-side"),
        _ => false,
    }
}

/// `SiteUtils.is_logged_in`：没有密码框，且有登出或用户面板入口。
#[must_use]
pub fn is_logged_in(html: &str) -> bool {
    let document = parse(html);
    let mut found = false;
    for element in document.tree.nodes().filter_map(ElementRef::wrap) {
        if element.value().name() == "input" && element.attr("type") == Some("password") {
            return false;
        }
        found = found || is_user_entry(element);
    }
    found
}

/// `under_challenge`：标题或选择器命中已知的人机验证页。
#[must_use]
pub fn under_challenge(html: &str) -> bool {
    if html.is_empty() {
        return false;
    }
    let document = parse(html);
    let title = document
        .select(&TITLE)
        .flat_map(|element| element.text())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    CHALLENGE_TITLES.contains(&title.as_str())
        || document.select(&CHALLENGE_SELECTOR).next().is_some()
}

/// `resolve_page_url`：站点资源声明的页面路径解析为绝对地址；没有路径时为站点地址。
///
/// # Errors
///
/// 地址无法切分（Python `urljoin` 的 `ValueError`）。
pub fn resolve_page_url(site_url: &str, page_path: &str) -> Result<String, UrlError> {
    let path = mp_config::py_strip(page_path);
    if path.is_empty() {
        return Ok(site_url.to_owned());
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        return Ok(path.to_owned());
    }
    urljoin(
        &format!("{}/", site_url.trim_end_matches('/')),
        path.trim_start_matches('/'),
    )
}

/// `is_valid_http_header_value`：能否作为请求头值发送。
#[must_use]
pub fn is_valid_http_header_value(value: &str) -> bool {
    value == mp_config::py_strip(value)
        && value.chars().all(|c| {
            let code = u32::from(c);
            (code >= 0x20 || c == '\t') && code != 0x7f && code <= 0xff
        })
}
