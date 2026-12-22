//! 知行（Python `zhixing.py`）。

use std::collections::HashMap;

use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::bitpt::{count_pages, has_id, normalize, user_link};
use super::session::{Page, ParseError, Session, Step, html as parse_html};
use super::text::{has_class, need_float, parse_size, re, strip};
use crate::value::text_or_empty;

/// 知行。
#[derive(Debug, Default)]
pub(crate) struct Zhixing {
    /// 已登录并完成页面配置
    ready: bool,
    /// 基础资料中的做种数量与容量，做种列表没有条目时使用
    summary: Option<(i64, i64)>,
}

impl SiteParser for Zhixing {
    /// 未登录时由调用方给出统一说明。
    fn logged_in(&mut self, _s: &mut Session<'_>, html: &str) -> Step<bool> {
        has_id(html, "um")
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        s.pages.basic = Page::at("user/{uid}/");
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.user_mail = None;
        s.pages.system_mail = None;
        self.ready = true;
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if html.is_empty() {
            return Ok(());
        }
        let mut info = HashMap::new();
        if let Some(document) = parse_html(html)? {
            for line in document
                .root()
                .select(&format!("//div[{}]//p", has_class("user-details-tabs")))?
            {
                let line = line.string();
                let Some((key, value)) = line.split_once('：').or_else(|| line.split_once(':'))
                else {
                    continue;
                };
                let value = value.split('(').next().unwrap_or_default();
                let value = strip(value).split("查看").next().unwrap_or_default();
                info.insert(strip(key).to_owned(), strip(value).to_owned());
            }
        }
        let field = |key: &str| info.get(key).map(String::as_str);
        s.user.userid = field("UID").into();
        s.user.username = field("用户名").into();
        s.user.user_level = field("用户组").into();
        s.user.join_at = field("注册时间").map_or(Value::Null, |date| s.datetime(date));
        s.user.upload = field("上传流量").map_or(0, size);
        s.user.download = field("下载流量").map_or(0, size);
        s.user.ratio = Some(field("共享率").map_or(Ok(0.0), need_float)?);
        s.user.bonus = Some(field("保种积分").map_or(Ok(0.0), need_float)?);
        s.user.message_unread = 0;
        s.user.seeding = field("当前保种数量").map_or(Ok(0), |count| {
            count.parse().map_err(|_| ParseError::structure())
        })?;
        s.user.seeding_size = field("当前保种容量").map_or(0, size);
        self.summary = Some((s.user.seeding, s.user.seeding_size));
        Ok(())
    }

    fn parse<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            super::run(self, s).await?;
            if let Some(userid) = user_link(&s.index, re!(r"/user/(\d+)/"))? {
                s.user.userid = userid.into();
            }
            let userid = text_or_empty(Some(&s.user.userid));
            if self.ready && !userid.is_empty() {
                let html = s
                    .fetch_page(&format!("user/{userid}/"), &Page::default())
                    .await?;
                self.base_info(s, &html)?;
                s.user.seeding = 0;
                s.user.seeding_size = 0;
                // 做种列表用资料页给出的用户 ID
                let base = s.url(&format!("user/{}/seeding", s.userid()))?;
                count_pages(s, |number| format!("{base}/p{number}"), torrents).await?;
                if s.user.seeding == 0
                    && let Some((seeding, size)) = self.summary
                {
                    s.user.seeding = seeding;
                    s.user.seeding_size = size;
                }
            }
            normalize(s);
            Ok(())
        })
    }
}

/// 没有单位的数字按字节计。
fn size(value: &str) -> i64 {
    if re!(r"^\d+(\.\d+)?$").is_match(value) {
        parse_size(&format!("{value} B"))
    } else {
        parse_size(value)
    }
}

/// 一页做种列表中各种子的体积。
fn torrents(html: &str) -> Step<Vec<i64>> {
    let Some(document) = parse_html(html)? else {
        return Ok(Vec::new());
    };
    let mut sizes = Vec::new();
    for row in document.root().select("//tr[@id]")? {
        if !re!(r"^t\d+").is_match(row.get("id").unwrap_or_default()) {
            continue;
        }
        let cells = row.select(&format!(".//td[{}]", has_class("r")))?;
        if let Some(cell) = cells.first() {
            let link = cell.select(".//a")?.first().map(|a| a.string());
            sizes.push(parse_size(strip(&link.unwrap_or_else(|| cell.string()))));
        }
    }
    Ok(sizes)
}
