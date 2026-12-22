//! `TNode`（Python `tnode.py`）：用当前登录会话访问接口，请求需带首页给出的 CSRF 令牌。

use super::SiteParser;
use super::api::{child, children, json, number, object, optional_float, raw};
use super::session::{Page, Session, Step};
use super::text::{prepare, re, share_ratio};
use crate::spider::fluxtorrent::is_zero;
use crate::value::py_str;

/// `TNode`。
#[derive(Debug)]
pub(crate) struct TNode;

/// 业务状态为成功。
fn is_ok(status: Option<&serde_json::Value>) -> bool {
    !is_zero(status) && status.and_then(serde_json::Value::as_f64) == Some(200.0)
}

impl SiteParser for TNode {
    /// 登录是否有效由接口响应判断。
    fn logged_in(&mut self, _s: &mut Session<'_>, _html: &str) -> Step<bool> {
        Ok(true)
    }

    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if let Some(found) =
            re!(r#"<meta name="x-csrf-token" content="(.+?)">"#).captures(&prepare(html))
        {
            s.extra_headers = vec![("X-CSRF-TOKEN".to_owned(), found[1].to_owned())];
            // 当前用户接口依赖 Cookie 会话，不需要预先知道用户 ID
            s.pages.detail.url = Some("api/user/getMainInfo".to_owned());
            s.pages.detail_requires_userid = false;
            s.pages.seeding =
                Page::at("api/user/listTorrentActivity?id=&type=seeding&page=1&size=20000");
        }
        Ok(())
    }

    /// 首页不提供用户身份。
    fn base_info(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Ok(detail) = json(html) else {
            return Ok(());
        };
        let detail = object(&detail)?;
        if !is_ok(detail.get("status")) {
            return Ok(());
        }
        let user = child(detail, "data")?;
        s.user.userid = raw(&user, "id");
        s.user.username = raw(&user, "username");
        s.user.user_level = raw(&child(&user, "class")?, "name");
        s.user.join_at = s.datetime(&user.get("regTime").map_or("0".to_owned(), py_str));
        s.user.upload = number(user.get("upload"))?;
        s.user.download = number(user.get("download"))?;
        s.user.ratio = Some(share_ratio(s.user.upload, s.user.download));
        s.user.bonus = optional_float(user.get("bonus"))?;
        s.user.message_unread = 0;
        for field in ["unreadAdmin", "unreadInbox", "unreadSystem"] {
            if let Some(count) = user.get(field) {
                s.user.message_unread += number(Some(count))?;
            }
        }
        Ok(())
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        let Some(payload) = json(html).ok().and_then(|payload| match payload {
            serde_json::Value::Object(payload) => Some(payload),
            _ => None,
        }) else {
            tracing::warn!("{} 做种信息响应无效", s.name);
            return Ok(None);
        };
        if !is_ok(payload.get("status")) {
            return Ok(None);
        }
        let zero = |value: Option<&serde_json::Value>| value.map_or(Ok(0), |v| number(Some(v)));
        let rows = children(&child(&payload, "data")?, "torrents")?
            .iter()
            .map(|torrent| {
                let torrent = object(torrent)?;
                Ok([zero(torrent.get("seeding"))?, zero(torrent.get("size"))?])
            })
            .collect::<Step<_>>()?;
        s.add_seeding(rows);
        Ok(None)
    }
}
