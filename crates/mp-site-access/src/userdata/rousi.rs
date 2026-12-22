//! `Rousi.pro`（Python `rousi.py`）：资料用个人 API Key 读取，站内消息用网页登录的 Authorization 读取。

use mp_site::domain::extract_domain;
use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::api::{Object, child, children, float, headers, int, json, number, object, raw, text};
use super::session::{Headers, Mode, Page, ParseError, Session, Step, UnreadMessage};
use super::text::round;
use crate::http::SiteRequest;
use crate::spider::fluxtorrent::is_zero;
use crate::value::{py_str, text_or_empty, truthy};

/// `Rousi.pro`。
#[derive(Debug)]
pub(crate) struct Rousi;

/// 一页未读消息；请求失败时为空对象。
async fn messages(s: &Session<'_>, headers: &Headers, page: i64) -> Step<Object> {
    let request = SiteRequest {
        url: s.url("api/messages")?,
        params: vec![
            ("page".to_owned(), page.to_string()),
            ("page_size".to_owned(), "100".to_owned()),
            ("unread_only".to_owned(), "true".to_owned()),
        ],
        ..request(s, headers)
    };
    let response = s.access.http().send(request).await.ok();
    if let Some(response) = response.as_ref().filter(|response| response.status == 200) {
        let payload: Value = serde_json::from_slice(&response.content)
            .map_err(|_| ParseError("接口响应不是有效 JSON".to_owned()))?;
        let payload = object(&payload)?;
        if is_zero(payload.get("code")) {
            return Ok(raw(payload, "data")
                .as_object()
                .cloned()
                .unwrap_or_default());
        }
    }
    let status = response.map_or("无响应".to_owned(), |r| r.status.to_string());
    tracing::warn!("{} 站点解析消息失败，状态码: {status}", s.name);
    Ok(Object::new())
}

fn request(s: &Session<'_>, headers: &Headers) -> SiteRequest {
    SiteRequest {
        headers: headers.clone(),
        proxy: s.proxy.clone(),
        timeout: Some(60),
        follow_redirects: true,
        ..SiteRequest::default()
    }
}

impl SiteParser for Rousi {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.mode = Mode::ApiKey;
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        s.base_url = format!("https://{}", extract_domain(Some(&s.site_url))?);
        let key = s.site.get("apikey").map_or("None".to_owned(), py_str);
        s.pages.basic = Page {
            headers: headers(&[
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
                ("Authorization", &format!("Bearer {key}")),
            ]),
            ..Page::at("api/v1/profile")
        };
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.seeding.url = None;
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Ok(payload) = json(html) else {
            return Ok(());
        };
        let Some(payload) = payload.as_object() else {
            s.user.err_msg = Some("用户数据响应结构无效".to_owned());
            return Ok(());
        };
        if !is_zero(payload.get("code")) {
            let message = text_or_empty(payload.get("message"));
            tracing::warn!("{} API 错误: {message}", s.name);
            s.user.err_msg = Some(if message.is_empty() {
                "未知错误".to_owned()
            } else {
                message
            });
            return Ok(());
        }
        let Some(user) = payload.get("data").and_then(Value::as_object) else {
            return Ok(());
        };
        s.user.userid = raw(user, "id");
        s.user.username = raw(user, "username");
        s.user.user_level = Some(raw(user, "level_text"))
            .filter(|level| truthy(Some(level)))
            .unwrap_or_else(|| raw(user, "role_text"));
        if let Some(date) = user.get("registered_at").and_then(Value::as_str)
            && !date.is_empty()
        {
            let date = s.datetime(date);
            let date = date.as_str().unwrap_or_default();
            s.user.join_at = date.chars().take(19).collect::<String>().into();
        }
        s.user.upload = int(user, "uploaded")?;
        s.user.download = int(user, "downloaded")?;
        s.user.ratio = Some(round(float(user, "ratio")?, 2));
        s.user.bonus = Some(float(user, "karma")?);
        let active = child(user, "seeding_leeching_data")?;
        s.user.seeding = int(&active, "seeding_count")?;
        s.user.seeding_size = int(&active, "seeding_size")?;
        s.user.leeching = int(&active, "leeching_count")?;
        s.user.leeching_size = int(&active, "leeching_size")?;
        Ok(())
    }

    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            if s.token.is_empty() {
                tracing::warn!("{} 站点未配置 Authorization 请求头，跳过消息解析", s.name);
                return Ok(());
            }
            let authorization = if s.token.starts_with("Bearer ") {
                s.token.clone()
            } else {
                format!("Bearer {}", s.token)
            };
            let headers = headers(&[
                ("User-Agent", s.ua.as_deref().unwrap_or_default()),
                ("Accept", "application/json, text/plain, */*"),
                ("Authorization", &authorization),
            ]);
            let first = messages(s, &headers, 0).await?;
            let total = first
                .get("total_pages")
                .map_or(Ok(0), |v| number(Some(v)))?;
            let mut items = children(&first, "messages")?.to_vec();
            for page in 1..total {
                let more = messages(s, &headers, page).await?;
                items.extend_from_slice(children(&more, "messages")?);
            }
            s.user.message_unread = i64::try_from(items.len()).unwrap_or(i64::MAX);
            for item in &items {
                let item = object(item)?;
                let date = s.json_datetime(item.get("created_at"));
                s.user.message_unread_contents.push(UnreadMessage {
                    head: text(raw(item, "title")),
                    date: text(date),
                    content: text(raw(item, "content")),
                    source: None,
                });
            }
            // 全部设为已读
            let read = SiteRequest {
                post: true,
                url: s.url("api/messages/read-all")?,
                ..request(s, &headers)
            };
            let _ = s.access.http().send(read).await;
            Ok(())
        })
    }
}
