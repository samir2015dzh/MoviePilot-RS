//! 馒头（Python `mtorrent.py`）。

use mp_site::domain::extract_domain;
use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::api::{
    Object, child, children, float, headers, int, json, level, message, object, optional_float, raw,
};
use super::session::{Mode, Page, Params, Session, Step};
use crate::value::truthy;

/// 等级编号从 1 起对应的名称。
const LEVELS: [&str; 18] = [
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
    "Uploader",
    "Moderator",
    "Administrator",
    "Sysop",
    "Staff",
    "Offer memberStaff",
    "Bet memberStaff",
];

/// 馒头。
#[derive(Debug)]
pub(crate) struct MTorrent;

/// 业务码为成功的响应；没有响应或业务失败时为 `None`。
fn payload(html: &str) -> Step<Option<Object>> {
    if html.is_empty() {
        return Ok(None);
    }
    let payload = json(html)?;
    if !truthy(Some(&payload)) {
        return Ok(None);
    }
    let payload = object(&payload)?;
    Ok((payload.get("code") == Some(&"0".into())).then(|| payload.clone()))
}

/// 一页做种列表中的做种人数与大小；结构不完整的条目跳过。
fn torrents(html: &str) -> Step<Vec<[i64; 2]>> {
    let Some(payload) = payload(html)? else {
        return Ok(Vec::new());
    };
    let Some(items) = payload
        .get("data")
        .and_then(|data| data.get("data"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .filter_map(|item| item.get("torrent")?.as_object())
        .map(|torrent| Ok([int(torrent, "source")?, int(torrent, "size")?]))
        .collect()
}

fn params<const N: usize>(items: [(&str, Value); N]) -> Params {
    items.map(|(name, value)| (name.to_owned(), value)).to_vec()
}

/// 当前做种总数；查询失败时为 0。
async fn seeder_count(s: &mut Session<'_>) -> i64 {
    let page = Page {
        params: params([("uid", s.user.userid.clone())]),
        ..Page::default()
    };
    let count = async {
        let html = s.fetch_page("api/tracker/myPeerStatus", &page).await?;
        if html.is_empty() {
            return Ok(0);
        }
        int(&child(object(&json(&html)?)?, "data")?, "seeder")
    };
    count.await.unwrap_or_else(|error: super::ParseError| {
        tracing::error!("获取做种数失败: {error}");
        0
    })
}

impl SiteParser for MTorrent {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.mode = Mode::ApiKey;
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        s.base_url = format!("https://api.{}", extract_domain(Some(&s.base_url))?);
        s.pages.basic = Page {
            params: params([("uid", s.user.userid.clone())]),
            ..Page::at("api/member/profile")
        };
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.system_mail = None;
        s.pages.user_mail = Some("api/msg/search".to_owned());
        s.pages.mail_params = params([
            ("keyword", "".into()),
            ("box", "-2".into()),
            ("type", "pageNumber".into()),
            ("pageSize", 100.into()),
        ]);
        s.pages.seeding = Page {
            headers: headers(&[
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/plain, */*"),
            ]),
            ..Page::at("api/member/getUserTorrentList")
        };
        s.extra_headers = headers(&[("x-api-key", &s.apikey)]);
        s.extra_headers.retain(|(_, value)| !value.is_empty());
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(payload) = payload(html)? else {
            return Ok(());
        };
        let user = child(&payload, "data")?;
        s.user.userid = raw(&user, "id");
        s.user.username = raw(&user, "username");
        s.user.user_level = Some(raw(&user, "roleName"))
            .filter(|name| truthy(Some(name)))
            .unwrap_or_else(|| level(&user, "role", "1", &LEVELS, 1));
        s.user.join_at = raw(&child(&user, "memberStatus")?, "createdDate");
        let count = child(&user, "memberCount")?;
        s.user.upload = int(&count, "uploaded")?;
        s.user.download = int(&count, "downloaded")?;
        // 空分享率表示站点未提供有效比值，不能与真实的 0 合并
        s.user.ratio = optional_float(count.get("shareRate"))?;
        s.user.bonus = Some(float(&count, "bonus")?);
        s.read_force = true;
        Ok(())
    }

    /// 消息列表直接带正文；记下后逐条设为已读。
    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            let Some(path) = s.pages.user_mail.clone().filter(|_| s.read_force) else {
                return Ok(());
            };
            let page = Page {
                params: s.pages.mail_params.clone(),
                ..Page::default()
            };
            let html = s.fetch_page(&path, &page).await?;
            let Some(payload) = payload(&html)? else {
                return Ok(());
            };
            for item in children(&child(&payload, "data")?, "data")? {
                let item = object(item)?;
                if !truthy(item.get("unread")) {
                    continue;
                }
                if let Some(message) = message(
                    raw(item, "title"),
                    raw(item, "createdDate"),
                    raw(item, "context"),
                ) {
                    s.user.message_unread_contents.push(message);
                    let read = Page {
                        params: params([("msgId", raw(item, "id"))]),
                        ..Page::default()
                    };
                    s.fetch_page("api/msg/markRead", &read).await?;
                }
            }
            Ok(())
        })
    }

    /// 逐页读取做种列表，直到没有条目或达到站点给出的做种总数。
    fn seeding_pages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            if !s.has_userid() {
                tracing::warn!("{} 未解析到有效用户 ID，跳过做种信息请求", s.name);
                return Ok(());
            }
            let mut page = s.pages.seeding.clone();
            for number in 1_u32.. {
                page.params = params([
                    ("pageNumber", number.into()),
                    ("pageSize", 200.into()),
                    ("type", "SEEDING".into()),
                    ("userid", s.user.userid.clone()),
                ]);
                let html = s.fetch_page("api/member/getUserTorrentList", &page).await?;
                let rows = torrents(&html)?;
                // 汇总可能滞后于明细，空页不再推进
                if rows.is_empty() {
                    break;
                }
                s.add_seeding(rows);
                if s.user.seeding >= seeder_count(s).await {
                    break;
                }
            }
            Ok(())
        })
    }
}
