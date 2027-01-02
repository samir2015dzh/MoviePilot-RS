//! 极速之星（Python `bitpt.py`）。

use std::collections::HashMap;

use mp_lxml::Node;
use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::session::{Page, Session, Step, html as parse_html};
use super::text::{first_text, has_class, need_float, parse_size, re, strip};
use crate::value::text_or_empty;

/// 极速之星。
#[derive(Debug, Default)]
pub(crate) struct Bitpt {
    /// 已登录并完成页面配置
    ready: bool,
}

impl SiteParser for Bitpt {
    /// 未登录时由调用方给出统一说明。
    fn logged_in(&mut self, _s: &mut Session<'_>, html: &str) -> Step<bool> {
        has_id(html, "userinfotop")
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        s.pages.basic = Page::at("userdetails.php?uid={uid}");
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.user_mail = None;
        s.pages.system_mail = None;
        s.pages.seeding.params = [("t", "myseed"), ("st", "2"), ("d", "desc")]
            .map(|(k, v)| (k.to_owned(), v.into()))
            .to_vec();
        self.ready = true;
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = parse_html(html)? else {
            return Ok(());
        };
        let Some(table) = document
            .root()
            .select(&format!("//table[{}]", has_class("frmtable")))?
            .first()
            .copied()
        else {
            return Ok(());
        };
        let mut info = HashMap::new();
        for row in table.select(".//tr")? {
            if let [key, value] = row.select(".//td")?.as_slice() {
                info.insert(text(*key), text(*value));
            }
        }
        let field = |key: &str| info.get(key).map(String::as_str);
        s.user.userid = field("UID").into();
        s.user.username = field("用户名")
            .and_then(|name| name.split('\u{a0}').next())
            .into();
        s.user.user_level = field("用户级别").into();
        s.user.join_at = field("注册时间").map_or(Value::Null, |date| s.datetime(date));
        s.user.upload = field("上传流量").map_or(0, parse_size);
        s.user.download = field("下载流量").map_or(0, parse_size);
        s.user.ratio = Some(field("共享率").map_or(Ok(0.0), need_float)?);
        s.user.bonus = Some(
            re!(r"累计([\d.]+)")
                .captures(field("星辰").unwrap_or_default())
                .map_or(Ok(0.0), |found| need_float(&found[1]))?,
        );
        s.user.message_unread = 0;
        s.user.seeding = 0;
        s.user.seeding_size = 0;
        Ok(())
    }

    fn parse<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            super::run(self, s).await?;
            if let Some(userid) = user_link(&s.index, re!(r"userdetails\.php\?uid=(\d+)"))? {
                s.user.userid = userid.into();
            }
            if self.ready {
                let userid = text_or_empty(Some(&s.user.userid));
                if !userid.is_empty() {
                    let path = format!("userdetails.php?uid={userid}");
                    let html = s.fetch_page(&path, &Page::default()).await?;
                    self.base_info(s, &html)?;
                }
                let base = s.url("browse.php")?;
                count_pages(
                    s,
                    |number| format!("{base}?t=myseed&st=2&d=desc&p={number}"),
                    torrents,
                )
                .await?;
            }
            normalize(s);
            Ok(())
        })
    }
}

/// 页面是否有指定 `id` 的元素。
pub(super) fn has_id(html: &str, id: &str) -> Step<bool> {
    let Some(document) = parse_html(html)? else {
        return Ok(false);
    };
    Ok(!document
        .root()
        .select(&format!(r#"//*[@id="{id}"]"#))?
        .is_empty())
}

/// 首个地址匹配的链接中的用户 ID。
pub(super) fn user_link(html: &str, pattern: &regex::Regex) -> Step<Option<String>> {
    let Some(document) = parse_html(html)? else {
        return Ok(None);
    };
    Ok(document
        .root()
        .strings("//a/@href")?
        .iter()
        .find_map(|href| pattern.captures(href))
        .map(|found| found[1].to_owned()))
}

/// 从第 1 页起逐页累加做种数量与体积，直到没有条目。
pub(super) async fn count_pages(
    s: &mut Session<'_>,
    url: impl Fn(u32) -> String + Send,
    torrents: fn(&str) -> Step<Vec<i64>>,
) -> Step {
    let mut previous = String::new();
    for number in 1_u32.. {
        let html = s.fetch(&url(number), &Page::default()).await?;
        let sizes = torrents(&html)?;
        if sizes.is_empty() {
            break;
        }
        if html == previous {
            tracing::warn!("{} 做种列表的下一页与上一页相同，停止翻页", s.name);
            break;
        }
        s.user.seeding += i64::try_from(sizes.len()).unwrap_or(i64::MAX);
        s.user.seeding_size += sizes.iter().sum::<i64>();
        previous = html;
    }
    Ok(())
}

/// 文本字段没有值时统一为空文本。
pub(super) fn normalize(s: &mut Session<'_>) {
    for value in [
        &mut s.user.userid,
        &mut s.user.username,
        &mut s.user.user_level,
        &mut s.user.join_at,
    ] {
        *value = text_or_empty(Some(value)).into();
    }
}

fn text(node: Node<'_>) -> String {
    strip(&node.string()).to_owned()
}

/// 一页做种列表中各种子的体积。
fn torrents(html: &str) -> Step<Vec<i64>> {
    let Some(document) = parse_html(html)? else {
        return Ok(Vec::new());
    };
    let Some(table) = document
        .root()
        .select(&format!("//table[{}]", has_class("torrenttable")))?
        .first()
        .copied()
    else {
        return Ok(Vec::new());
    };
    let mut sizes = Vec::new();
    for row in table.select(".//tr")?.into_iter().skip(1) {
        let classes = row.get("class").unwrap_or_default();
        if !classes.split_whitespace().any(|class| class == "btr") {
            continue;
        }
        let cells = row.select(&format!(".//td[{}]", has_class("r")))?;
        let Some(cell) = cells.first() else { continue };
        let size = first_text(*cell, ".//a")?.unwrap_or_else(|| text(*cell));
        if !size.is_empty() {
            sizes.push(parse_size(&size));
        }
    }
    Ok(sizes)
}
