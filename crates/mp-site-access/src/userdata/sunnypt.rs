//! `SunnyPT`（Python `sunnypt.py`）。

use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::api::{envelope, float, headers, int, message, raw};
use super::session::{Mode, Page, Session, Step};
use super::text::round_half_up;
use crate::spider::fields::items;
use crate::spider::sunnypt::is_success;
use crate::value::{py_str, text_or_empty, truthy};

/// 说明里对接口的称呼。
const API: (&str, &str) = (" API ", "API ");

/// `SunnyPT`。
#[derive(Debug)]
pub(crate) struct SunnyPt;

impl SunnyPt {
    /// 一页未读消息；返回是否还有下一页。
    fn messages(s: &mut Session<'_>, html: &str) -> Step<bool> {
        let Some(data) =
            envelope(s, html, "获取未读消息", API, is_success, "msg").filter(|d| !d.is_empty())
        else {
            return Ok(false);
        };
        s.user.message_unread = int(&data, "unread_count")?;
        for item in items(data.get("items"))? {
            let Some(item) = item.as_object().filter(|i| truthy(i.get("unread"))) else {
                continue;
            };
            let created = s.json_datetime(item.get("created_at"));
            if let Some(mut message) = message(raw(item, "title"), created, raw(item, "content")) {
                message.source = Some(
                    item.get("id")
                        .filter(|id| !id.is_null())
                        .map(|id| format!("sunnypt-message:{}", py_str(id))),
                );
                s.user.message_unread_contents.push(message);
            }
        }
        Ok(truthy(data.get("has_more")))
    }
}

impl SiteParser for SunnyPt {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.mode = Mode::ApiKey;
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        let api = Some(text_or_empty(s.site.get("api_url")))
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| "https://api.sunnypt.top/api/v1/mp".to_owned());
        s.base_url = format!("{}/", api.trim_end_matches('/'));
        s.pages.basic = Page::at("profile");
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.seeding.url = None;
        s.extra_headers = headers(&[
            ("Accept", "application/json"),
            ("User-Agent", s.ua.as_deref().unwrap_or_default()),
            ("X-API-Key", &s.apikey),
        ]);
        s.extra_headers.retain(|(_, value)| !value.is_empty());
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(user) =
            envelope(s, html, "获取用户信息", API, is_success, "msg").filter(|d| !d.is_empty())
        else {
            return Ok(());
        };
        s.user.userid = raw(&user, "id");
        s.user.username = raw(&user, "username");
        s.user.user_level = Some(raw(&user, "level"))
            .filter(|level| truthy(Some(level)))
            .unwrap_or_else(|| Value::from(text_or_empty(user.get("class"))));
        s.user.join_at = s.json_datetime(user.get("registered_at"));
        s.user.upload = int(&user, "uploaded")?;
        s.user.download = int(&user, "downloaded")?;
        s.user.ratio = Some(round_half_up(float(&user, "ratio")?));
        s.user.bonus = Some(float(&user, "bonus")?);
        s.user.seeding = int(&user, "seeding_count")?;
        s.user.seeding_size = int(&user, "seeding_size")?;
        s.user.leeching = int(&user, "leeching_count")?;
        s.user.leeching_size = int(&user, "leeching_size")?;
        s.user.message_unread = int(&user, "unread_messages")?;
        Ok(())
    }

    /// 逐页读取未读消息；不标记已读，避免通知投递失败后丢失。
    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            let mut previous = String::new();
            for number in 1_u32.. {
                let path = format!("messages?unread_only=true&page={number}&page_size=100");
                let html = s.fetch_page(&path, &Page::default()).await?;
                if html == previous && !html.is_empty() {
                    tracing::warn!("{} 未读消息的下一页与上一页相同，停止翻页", s.name);
                    break;
                }
                if !Self::messages(s, &html)? {
                    break;
                }
                previous = html;
            }
            Ok(())
        })
    }
}
