//! Audiences 的定制页面与站内信（Python `nexus_audiences.py`）。

use std::collections::{HashMap, HashSet};

use mp_lxml::Node;
use mp_torrent::transport::BoxFuture;
use regex::Regex;
use serde_json::Value;

use super::super::session::{Page, ParseError, Session, Step, UnreadMessage, page};
use super::super::text::{first_text, has_class, parse_float, parse_int, parse_size, re, strip};
use super::{Nexus, php};
use crate::value::{text_or_empty, truthy};

/// 有未读消息但数量未知。
const UNKNOWN_UNREAD: i64 = 99_999;
/// 未读私信列表；第一页不能带页码。
const MAILBOX: &str = "messages.php?action=viewmailbox&box=1&unread=yes";

/// Audiences。
#[derive(Debug, Default)]
pub(crate) struct NexusAudiences {
    /// 已请求的私信页数
    pages: usize,
    /// 已收集的消息地址
    seen: HashSet<String>,
    /// 列表页上的消息预览，详情页改版时使用
    previews: HashMap<String, UnreadMessage>,
}

impl Nexus for NexusAudiences {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.pages.user_mail = Some(MAILBOX.to_owned());
        s.pages.system_mail = None;
    }

    fn message_unread(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if let Some(document) = page(html)? {
            let tools = document.root().select(concat!(
                r#"//a[contains(@class, "site-userbar__compact-tool") and contains(@href, "messages.php") "#,
                r#"and (contains(@class, "site-userbar__compact-tool--has-unread") "#,
                r#"or .//*[contains(@class, "site-userbar__compact-tool-badge--unread")])]"#,
                r#"|//a[contains(@href, "messages.php") "#,
                r#"and (contains(@title, "收件箱") or contains(@aria-label, "收件箱"))]"#,
            ))?;
            for link in &tools {
                if let Some(unread) = inbox_unread(*link)? {
                    s.user.message_unread = unread;
                    return Ok(());
                }
            }
            if !tools.is_empty() {
                return Ok(());
            }
        }
        php::message_unread(s, html)
    }

    fn unread_links(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        links: &mut Vec<String>,
    ) -> Step<Option<String>> {
        let Some(document) = page(html)? else {
            return Ok(None);
        };
        let root = document.root();
        let mut found = root.strings(concat!(
            r#"//tr[.//img[contains(concat(" ", normalize-space(@class), " "), " unreadpm ") "#,
            r#"or @alt="Unread" or @title="未读"]]/td/a[contains(@href, "viewmessage")]/@href"#,
        ))?;
        found.extend(self.item_links(s, root)?);
        let mut fresh = Vec::new();
        for link in &found {
            if self.seen.insert(s.url(link)?) {
                fresh.push(link.clone());
            }
        }
        if fresh.is_empty() {
            if !found.is_empty() {
                tracing::warn!("{} 未读消息页只发现重复消息链接，停止后续翻页", s.name);
            }
            return Ok(None);
        }
        links.extend(fresh);
        let expected = s.user.message_unread;
        let enough = !s.read_force
            && expected > 0
            && expected != UNKNOWN_UNREAD
            && i64::try_from(self.seen.len()).unwrap_or(i64::MAX) >= expected;
        if enough {
            return Ok(None);
        }
        self.pages += 1;
        Ok(Some(format!("{MAILBOX}&page={}", self.pages)))
    }

    fn message_content(&mut self, _s: &mut Session<'_>, html: &str) -> Step<UnreadMessage> {
        if let Some(document) = page(html)? {
            let root = document.root();
            let message = UnreadMessage {
                head: clean_first(root, &format!("//*[{}]", has_class("pm-hero__title")))?,
                date: clean_first(
                    root,
                    &format!(
                        r#"//*[{} and .//*[{} and normalize-space()="日期"]]//*[{}]"#,
                        has_class("pm-view__meta"),
                        has_class("pm-view__label"),
                        has_class("pm-view__value"),
                    ),
                )?,
                content: clean_first(root, &format!("//*[{}]", has_class("pm-view__body")))?,
                source: None,
            };
            if !is_empty(&message) {
                return Ok(message);
            }
        }
        php::message_content(html)
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::traffic_info(s, html)?;
        userbar(s, html)
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::detail_info(self, s, html)?;
        userbar(s, html)
    }

    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            let mut links = Vec::new();
            if s.user.message_unread > 0 || s.read_force {
                let mut next = Some(MAILBOX.to_owned());
                while let Some(path) = next {
                    let html = s.fetch_page(&path, &Page::default()).await?;
                    next = self.unread_links(s, &html, &mut links)?;
                }
            }
            let count = i64::try_from(links.len()).unwrap_or(i64::MAX);
            if s.user.message_unread == UNKNOWN_UNREAD || (count > 0 && s.user.message_unread == 0)
            {
                s.user.message_unread = count;
            }
            for link in links {
                let html = s.fetch_page(&link, &Page::default()).await?;
                let mut message = Nexus::message_content(self, s, &html)?;
                if let Some(preview) = self.previews.get(&s.url(&link)?) {
                    fill(&mut message.head, preview.head.as_ref());
                    fill(&mut message.date, preview.date.as_ref());
                    fill(&mut message.content, preview.content.as_ref());
                }
                if is_empty(&message) {
                    tracing::warn!("{} 信息链接 {link} 解析结果为空，跳过消息通知", s.name);
                    continue;
                }
                s.user.message_unread_contents.push(message);
            }
            Ok(())
        })
    }

    fn seeding_pages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            let mut page = s.pages.seeding.clone();
            let Some(path) = page.target().map(str::to_owned) else {
                return Ok(());
            };
            let referer = s.url(s.pages.detail.url.as_deref().unwrap_or_default())?;
            page.headers = vec![("Referer".to_owned(), referer)];
            let html = s.fetch_page(&path, &page).await?;
            seeding_total(s, &html)
        })
    }
}

impl NexusAudiences {
    /// 新版私信列表中的未读消息，同时记下预览。
    fn item_links(&mut self, s: &Session<'_>, root: Node<'_>) -> Step<Vec<String>> {
        let row = has_class("pm-item-row");
        let mut rows = root.select(&format!("//*[{row} and {}]", has_class("is-unread")))?;
        if rows.is_empty() {
            rows = root.select(&format!(
                r#"//*[{row} and .//*[{} or @title="未读"]]"#,
                has_class("pm-item__status--unread")
            ))?;
        }
        let mut links = Vec::new();
        for row in rows {
            let Some(link) = first_text(row, r#".//a[contains(@href, "viewmessage")]/@href"#)?
                .filter(|link| !link.is_empty())
            else {
                continue;
            };
            let part = |name: &str| clean_first(row, &format!(".//*[{}]", has_class(name)));
            self.previews.insert(
                s.url(&link)?,
                UnreadMessage {
                    head: part("pm-item__subject")?,
                    date: part("pm-item__time")?,
                    content: part("pm-item__preview")?,
                    source: None,
                },
            );
            links.push(link);
        }
        Ok(links)
    }
}

/// 空白规整后的首个匹配文本，空文本为 `None`。
fn clean_first(node: Node<'_>, xpath: &str) -> Step<Option<String>> {
    Ok(node
        .select(xpath)?
        .first()
        .map(|n| clean(&n.string()))
        .filter(|text| !text.is_empty()))
}

/// 连续空白（含不换行空格）合并为一个空格并去掉首尾。
fn clean(text: &str) -> String {
    super::super::text::squeeze(text)
}

fn fill(value: &mut Option<String>, preview: Option<&String>) {
    if value.as_ref().is_none_or(String::is_empty) {
        *value = preview.cloned();
    }
}

/// 标题、时间、正文都没有内容。
fn is_empty(message: &UnreadMessage) -> bool {
    [&message.head, &message.date, &message.content]
        .into_iter()
        .flatten()
        .all(|text| strip(text).is_empty())
}

/// 做种汇总行。
fn seeding_total(s: &mut Session<'_>, html: &str) -> Step {
    let Some(document) = page(html)? else {
        return Ok(());
    };
    let Some(total) = document
        .root()
        .select(r#"//table[@class="table table-bordered"]//tr[td[1][normalize-space()="Total"]]"#)?
        .first()
        .copied()
    else {
        return Ok(());
    };
    s.user.seeding = first_text(total, "./td[2]/text()")?.map_or(0, |v| parse_int(&v));
    s.user.seeding_size = first_text(total, "./td[3]/text()")?.map_or(0, |v| parse_size(&v));
    Ok(())
}

/// 顶部用户栏，覆盖通用规则的误判。
fn userbar(s: &mut Session<'_>, html: &str) -> Step {
    let Some(document) = page(html)? else {
        return Ok(());
    };
    let root = document.root();
    let bar = root
        .select(&format!("//*[{}]", has_class("site-userbar")))?
        .first()
        .copied();
    let mut nodes = bar
        .unwrap_or(root)
        .select(".//*[@data-uploader-url or @data-uploader-stats]")?;
    if bar.is_none() {
        // 没有用户栏时只认当前用户的卡片；页面只有一张卡片时也可用，多张时不猜测。
        let own: Vec<Node<'_>> = if truthy(Some(&s.user.userid)) {
            let pattern = Regex::new(&format!(
                r"userdetails\.php\?id={}(?:&|$)",
                regex::escape(&s.userid())
            ))
            .map_err(|_| ParseError::structure())?;
            nodes
                .iter()
                .copied()
                .filter(|node| {
                    node.get("data-uploader-url")
                        .is_some_and(|url| pattern.is_match(url))
                })
                .collect()
        } else {
            Vec::new()
        };
        if !own.is_empty() {
            nodes = own;
        } else if nodes.len() != 1 {
            nodes.clear();
        }
    }
    for node in nodes {
        identity(s, node);
        stats(s, node.get("data-uploader-stats").unwrap_or_default());
    }
    // 统计数据里没有分享率，从紧凑指标中读取
    for (class, key) in [
        ("ratio", "ratio"),
        ("uploaded", "upload"),
        ("downloaded", "download"),
        ("bonus", "bonus"),
        ("active", "active"),
    ] {
        let node = has_class(&format!("site-userbar__compact-metric--{class}"));
        let mut values = root.strings(&format!(
            "//*[{node}]//span[normalize-space()][last()]/text()"
        ))?;
        if values.is_empty() {
            values = root.strings(&format!("//*[{node}]/text()"))?;
        }
        if let Some(value) = values.last() {
            set_metric(s, key, strip(value));
        }
    }
    Ok(())
}

/// 用户卡片上的用户 ID、用户名与等级。
fn identity(s: &mut Session<'_>, node: Node<'_>) {
    let url = node.get("data-uploader-url").unwrap_or_default();
    if let Some(found) = re!(r"userdetails\.php\?id=(\d+)").captures(url) {
        s.user.userid = found[1].into();
    }
    let name = strip(node.get("data-uploader-label").unwrap_or_default());
    if !name.is_empty() {
        s.user.username = name.into();
    }
    let badge = node.get("data-uploader-badge").unwrap_or_default();
    php::set_level(s, badge, true);
}

/// 用户卡片上的结构化统计。
fn stats(s: &mut Session<'_>, text: &str) {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return;
    };
    for item in items.iter().filter(|item| item.is_object()) {
        let field = |name: &str| text_or_empty(item.get(name));
        let label = field("label");
        let label = label.trim_matches([' ', '：', ':']);
        let tone = field("tone");
        let tone = strip(&tone);
        let key = if tone.is_empty() { label } else { tone };
        set_metric(s, key, strip(&field("value")));
    }
}

fn set_metric(s: &mut Session<'_>, key: &str, value: &str) {
    if value.is_empty() {
        return;
    }
    match key {
        "uploaded" | "上传量" | "upload" => s.user.upload = parse_size(value),
        "downloaded" | "下载量" | "download" => s.user.download = parse_size(value),
        "bonus" | "爆米花" => s.user.bonus = Some(parse_float(value)),
        "ratio" => s.user.ratio = Some(parse_float(value)),
        "active" | "活跃" => {
            if let Some(found) = re!(r"↑\s*(\d+)\s*/\s*↓\s*(\d+)").captures(value) {
                s.user.seeding = parse_int(&found[1]);
                s.user.leeching = parse_int(&found[2]);
            }
        }
        _ => {}
    }
}

/// 收件箱入口上的未读数。
fn inbox_unread(link: Node<'_>) -> Step<Option<i64>> {
    for name in ["title", "aria-label"] {
        if let Some(count) = link.get(name).and_then(unread_pair) {
            return Ok(Some(count));
        }
    }
    let badge = r#".//*[contains(@class, "site-userbar__compact-tool-badge--unread")]"#;
    for text in link.strings(&format!("{badge}/text()"))? {
        if let Some(count) = unread_pair(&text) {
            return Ok(Some(count));
        }
        // 只认明确的未读角标，普通收件箱总数不算未读
        let text = clean(&text);
        if re!(r"^\d[\d,]*$").is_match(&text) {
            return Ok(Some(parse_int(&text)));
        }
    }
    let marked = link
        .get("class")
        .is_some_and(|class| class.contains("site-userbar__compact-tool--has-unread"))
        || !link.select(badge)?.is_empty();
    Ok(marked.then_some(UNKNOWN_UNREAD))
}

/// `总数/未读数` 中的未读数。
fn unread_pair(text: &str) -> Option<i64> {
    re!(r"(?:收件箱\s*)?(\d[\d,]*)\s*/\s*(\d[\d,]*)")
        .captures(&clean(text))
        .map(|found| parse_int(&found[2]))
}
