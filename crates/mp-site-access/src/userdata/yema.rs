//! `YemaPT` 开放接口（Python `yema.py`）。

use super::SiteParser;
use super::api::{float, headers, int, raw};
use super::session::{Mode, Page, Session, Step};
use super::text::round;
use crate::value::{py_str, text_or_empty, truthy};

/// `YemaPT`。
#[derive(Debug)]
pub(crate) struct Yema;

impl SiteParser for Yema {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.mode = Mode::ApiKey;
    }

    fn site_page(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        s.pages.basic = Page {
            post: true,
            ..Page::at("openApi/user/fetchBasicInfo.json")
        };
        s.pages.detail.url = None;
        s.pages.traffic.url = None;
        s.pages.seeding.url = None;
        s.pages.user_mail = None;
        s.pages.system_mail = None;
        s.extra_headers = headers(&[
            ("Authorization", &s.apikey),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/plain, */*"),
            ("User-Agent", s.ua.as_deref().unwrap_or_default()),
        ]);
        s.extra_headers.retain(|(_, value)| !value.is_empty());
        Ok(())
    }

    #[allow(clippy::cast_precision_loss)]
    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let payload = if html.is_empty() {
            Err("获取用户信息失败，未收到开放 API 响应".to_owned())
        } else {
            match serde_json::from_str(html) {
                Ok(serde_json::Value::Object(payload)) => Ok(payload),
                Ok(_) => Err("获取用户信息失败，开放 API 响应结构无效".to_owned()),
                Err(_) => Err("获取用户信息失败，开放 API 响应不是有效 JSON".to_owned()),
            }
        };
        let user = payload.and_then(|payload| {
            let data = payload.get("data").and_then(serde_json::Value::as_object);
            data.filter(|_| truthy(payload.get("success")))
                .cloned()
                .ok_or_else(|| {
                    Some(text_or_empty(payload.get("errorMessage")))
                        .filter(|message| !message.is_empty())
                        .unwrap_or_else(|| "获取用户信息失败".to_owned())
                })
        });
        let user = match user {
            Ok(user) => user,
            Err(message) => {
                tracing::warn!("{} 获取用户信息失败：{message}", s.name);
                s.user.err_msg = Some(message);
                return Ok(());
            }
        };
        s.user.userid = raw(&user, "id");
        s.user.username = raw(&user, "name");
        s.user.user_level = match user.get("level") {
            None | Some(serde_json::Value::Null) => serde_json::Value::Null,
            Some(level) => py_str(level).into(),
        };
        s.user.join_at = s.json_datetime(user.get("registerTime"));
        s.user.upload = int(&user, "promotionUploadSize")?;
        s.user.download = int(&user, "promotionDownloadSize")?;
        let base = if s.user.download == 0 {
            1
        } else {
            s.user.download
        };
        s.user.ratio = Some(round(s.user.upload as f64 / base as f64, 2));
        s.user.bonus = Some(float(&user, "bonus")?);
        Ok(())
    }
}
