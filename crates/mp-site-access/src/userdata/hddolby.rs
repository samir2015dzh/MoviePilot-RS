//! 高清杜比（Python `hddolby.py`）：资料与做种走接口，消息正文仍从网页读取。

use mp_site::domain::extract_domain;
use mp_torrent::transport::BoxFuture;

use super::SiteParser;
use super::api::{Object, children, float, headers, int, json, level, number, object, raw};
use super::nexus::NexusPhp;
use super::session::{Mode, Page, ParseError, Session, Step};
use super::text::round;
use crate::spider::fluxtorrent::is_zero;
use crate::value::{text_or_empty, truthy};

/// 等级编号从 0 起对应的名称。
const LEVELS: [&str; 23] = [
    "Peasant",
    "User",
    "Power User",
    "Elite User",
    "Crazy User",
    "Insane User",
    "Veteran User",
    "Extreme User",
    "Ultimate User",
    "Nexus Master",
    "VIP",
    "Retiree",
    "Helper",
    "Seeder",
    "Transferrer",
    "Uploader",
    "Torrent Manager",
    "Forum Moderator",
    "Coder",
    "Moderator",
    "Administrator",
    "Sysop",
    "Staff Leader",
];

/// 高清杜比。
#[derive(Debug)]
pub(crate) struct HdDolby;

/// 业务状态为 0 的响应；没有响应或业务失败时为 `None`。
fn payload(html: &str) -> Step<Option<Object>> {
    if html.is_empty() {
        return Ok(None);
    }
    let payload = json(html)?;
    if !truthy(Some(&payload)) {
        return Ok(None);
    }
    let payload = object(&payload)?;
    Ok(is_zero(payload.get("status")).then(|| payload.clone()))
}

impl SiteParser for HdDolby {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.mode = Mode::ApiKey;
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        let mut api = text_or_empty(s.site.get("api_url"));
        if api.is_empty() {
            api = format!("https://api.{}/api/v1", extract_domain(Some(&s.base_url))?);
        }
        s.base_url = format!("{}/", api.trim_end_matches('/'));
        let headers = headers(&[
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/plain, */*"),
        ]);
        let page = |url: &str| Page {
            headers: headers.clone(),
            ..Page::at(url)
        };
        s.pages.basic = page("user/data");
        s.pages.seeding = page("user/peers");
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.user_mail = None;
        s.pages.system_mail = None;
        s.extra_headers = vec![("x-api-key".to_owned(), s.apikey.clone())];
        s.extra_headers.retain(|(_, value)| !value.is_empty());
        Ok(())
    }

    #[allow(clippy::cast_precision_loss)]
    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let users = payload(html)?.map(|payload| raw(&payload, "data"));
        let Some(users) = users.filter(|users| truthy(Some(users))) else {
            return Ok(());
        };
        let user = object(users.get(0).ok_or_else(ParseError::structure)?)?;
        s.user.userid = raw(user, "id");
        s.user.username = raw(user, "username");
        s.user.user_level = level(user, "class", "1", &LEVELS, 0);
        s.user.join_at = raw(user, "added");
        s.user.upload = int(user, "uploaded")?;
        s.user.download = int(user, "downloaded")?;
        s.user.ratio = Some(if s.user.download == 0 {
            0.0
        } else {
            round(s.user.upload as f64 / s.user.download as f64, 2)
        });
        s.user.bonus = Some(float(user, "seedbonus")?);
        s.user.message_unread = int(user, "unread_messages")?;
        Ok(())
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        let Some(payload) = payload(html)? else {
            return Ok(None);
        };
        let rows = children(&payload, "data")?
            .iter()
            .map(|torrent| {
                let torrent = object(torrent)?;
                let seeders = torrent.get("seeders").filter(|v| truthy(Some(v)));
                Ok([
                    seeders.map_or(Ok(1), |_| int(torrent, "seeders"))?,
                    number(torrent.get("size"))?,
                ])
            })
            .collect::<Step<_>>()?;
        s.add_seeding(rows);
        Ok(None)
    }

    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            if s.user.message_unread == 0 {
                return Ok(());
            }
            if s.cookie.is_none() {
                tracing::warn!(
                    "{} 未配置 Cookie，无法读取站点消息正文（接口仅提供未读数量：{}）",
                    s.name,
                    s.user.message_unread
                );
                return Ok(());
            }
            let mut web = Session::new(s.access, s.site, &s.site_url, true)?;
            web.user.message_unread = s.user.message_unread;
            NexusPhp.unread_messages(&mut web).await?;
            s.user.message_unread_contents = web.user.message_unread_contents;
            Ok(())
        })
    }
}
