//! `/sites`：查看站点、启用与禁用（Python `app/application/messaging/site.py`）。
//!
//! 用账号密码更新 Cookie 已去掉（#118）：照旧写法发来的只回一句说明，账号仍然不记录、不搜索。

use std::sync::{Arc, LazyLock};

use mp_notify::py;
use mp_runtime::event::BoxFuture;
use regex::Regex;

use crate::context::Context;
use crate::list::{ListSource, Row, Spec};
use crate::view::{number, numbers};

/// 一个站点；不带任何凭据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteItem {
    /// 编号。
    pub id: i64,
    /// 名称。
    pub name: String,
    /// 是否启用。
    pub active: bool,
    /// 是否已配置 Cookie。
    pub has_cookie: bool,
    /// 是否用 `FlareSolverr` 打开。
    pub render: bool,
    /// 域名。
    pub domain: String,
}

/// 站点数据与操作。
pub trait SiteActions: Send + Sync {
    /// 全部站点。
    fn list(&self) -> BoxFuture<'_, Result<Vec<SiteItem>, String>>;
    /// 启用或禁用；站点不存在时为 `None`，否则返回名称。
    fn set_active(&self, id: i64, active: bool) -> BoxFuture<'_, Result<Option<String>, String>>;
}

/// `/sites` 的列表内容。
pub struct Sites(pub Arc<dyn SiteActions>);

impl std::fmt::Debug for Sites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sites").finish_non_exhaustive()
    }
}

static SPEC: Spec = Spec {
    prefix: "sites",
    title: "站点管理",
    item: "站点",
    headers: &["ID", "站点", "状态", "Cookie", "渲染", "域名"],
    buttons: &[
        &[("禁用站点", "disable"), ("启用站点", "enable")],
        &[("刷新列表", "refresh"), ("关闭", "close")],
    ],
    inputs: &["enable", "disable"],
    reload_words: &["刷新", "refresh", "列表", "list"],
    actions: &[],
};

/// 用户照旧写法发来账号时的说明。
pub(crate) const NO_LOGIN: &str =
    "已不支持用账号密码更新 Cookie，请用 CookieCloud 同步，或在站点编辑里粘贴 Cookie";

static COOKIE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:cookie|更新\s*cookie)\s+(.+)$").expect("固定的正则表达式")
});
static ENABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:启用|enable)\s+(.+)$").expect("固定的正则表达式"));
static DISABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:禁用|disable)\s+(.+)$").expect("固定的正则表达式"));

/// 按次序匹配，返回操作与其后的内容。
pub(crate) fn matched<'a>(
    text: &'a str,
    rules: &[(&'static str, &LazyLock<Regex>)],
) -> Option<(&'static str, &'a str)> {
    rules.iter().find_map(|(action, rule)| {
        let captures = rule.captures(text)?;
        Some((*action, captures.get(1)?.as_str()))
    })
}

/// 批量操作的结果说明。
pub(crate) fn summary(done: &[String], missing: &[String], verb: &str, item: &str) -> String {
    if done.is_empty() && !missing.is_empty() {
        return format!("未找到{item}：{}", missing.join(", "));
    }
    let mut text = verb.to_owned();
    if !done.is_empty() {
        text.push('：');
        text.push_str(&done.join(", "));
    }
    if !missing.is_empty() {
        text.push_str("；未找到：");
        text.push_str(&missing.join(", "));
    }
    text
}

impl Sites {
    async fn set_active(&self, input: &str, active: bool) -> Result<String, String> {
        let ids = numbers(input);
        if ids.is_empty() {
            return Ok("请输入至少一个有效的站点 ID".into());
        }
        let (mut changed, mut missing) = (Vec::new(), Vec::new());
        for id in ids {
            match self.0.set_active(id, active).await? {
                Some(name) => changed.push(name),
                None => missing.push(id.to_string()),
            }
        }
        let action = if active { "启用" } else { "禁用" };
        let verb = format!("已{action} {} 个站点", changed.len());
        Ok(summary(&changed, &missing, &verb, "站点"))
    }
}

impl ListSource for Sites {
    fn spec(&self) -> &'static Spec {
        &SPEC
    }

    fn rows(&self) -> BoxFuture<'_, Result<Vec<Row>, String>> {
        Box::pin(async {
            let sites = self.0.list().await?;
            Ok(sites
                .into_iter()
                .map(|site| {
                    let state = if site.active { "启用" } else { "禁用" };
                    let cookie = if site.has_cookie {
                        "已配置"
                    } else {
                        "未配置"
                    };
                    let render = if site.render { "是" } else { "否" };
                    Row {
                        line: format!(
                            "{}. {} | 状态：{state} | Cookie：{cookie} | 渲染：{render} | 域名：{}",
                            site.id, site.name, site.domain
                        ),
                        cells: vec![
                            site.id.to_string(),
                            site.name,
                            state.into(),
                            cookie.into(),
                            render.into(),
                            site.domain,
                        ],
                    }
                })
                .collect())
        })
    }

    fn hints(&self, awaiting: Option<&str>) -> (&'static str, &'static str) {
        const IDS: &str = "输入一个或多个站点 ID；输入 `取消` 返回列表，输入 `退出` 结束交互。";
        match awaiting {
            Some("enable") => (
                "当前操作：启用站点，请输入站点 ID，多个 ID 用空格分隔。",
                IDS,
            ),
            Some("disable") => (
                "当前操作：禁用站点，请输入站点 ID，多个 ID 用空格分隔。",
                IDS,
            ),
            _ => (
                "",
                "可输入：`启用 <id...>`、`禁用 <id...>`、`n`、`p`、`刷新`、`退出`。",
            ),
        }
    }

    fn parse<'a>(&self, text: &'a str) -> Option<(&'static str, &'a str)> {
        matched(
            text,
            &[
                ("cookie", &COOKIE),
                ("enable", &ENABLE),
                ("disable", &DISABLE),
            ],
        )
    }

    fn run<'a>(
        &'a self,
        _context: &'a Context,
        action: &'static str,
        input: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            match action {
                "cookie" => Ok(NO_LOGIN.into()),
                _ => self.set_active(input, action == "enable").await,
            }
        })
    }

    fn act<'a>(
        &'a self,
        _context: &'a Context,
        _action: &'static str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// 不写入历史、日志与事件的站点账号。
const MASK: &str = "（站点账号，内容不记录）";

/// 带有站点账号密码的命令或输入（`/sites cookie …`、`cookie …`）的可公开版本；不涉及时为 `None`。
///
/// `open` 表示用户正打开着站点列表，此时“cookie …”一定是账号输入。
#[must_use]
pub(crate) fn redacted(text: &str, open: bool) -> Option<String> {
    let text = py::strip(text);
    let (command, rest) = match text.split_once(py::is_py_space) {
        Some((command, rest)) if command.starts_with('/') => (Some(command), py::strip(rest)),
        _ => (None, text),
    };
    let input = COOKIE.captures(rest)?.get(1)?.as_str();
    let mut words = input.split(py::is_py_space).filter(|word| !word.is_empty());
    let id = words.next().is_some_and(|word| number(word).is_some());
    // 单独的“cookie …”要像一条账号输入，避免误伤片名；命令参数里的一律隐藏。
    let login = id && (2..=3).contains(&words.count());
    match command {
        Some(command) => Some(format!("{command} cookie{MASK}")),
        None => (open || login || !rest.starts_with(['c', 'C'])).then(|| format!("cookie{MASK}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_logins_are_masked() {
        for text in [
            "/sites cookie 1 user secret",
            "/SITES@bot  更新 cookie 1 user secret 123456",
            "/sites cookie secret",
            "cookie 1 user secret",
            " 更新cookie 1 user secret code",
        ] {
            let masked = redacted(text, false).unwrap();
            assert!(
                !masked.contains("secret") && !masked.contains("user"),
                "{masked}"
            );
        }
        for text in [
            "/sites",
            "/sites 启用 1",
            "cookie",
            "Cookie 时代 第一季",
            "cookie 1 a",
        ] {
            assert_eq!(redacted(text, false), None, "{text}");
        }
        assert!(redacted("cookie x user secret", true).is_some());
        assert_eq!(redacted("启用 1", true), None);
    }
}
