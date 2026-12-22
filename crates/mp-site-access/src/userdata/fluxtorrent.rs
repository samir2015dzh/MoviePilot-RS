//! `FluxTorrent` 兼容层（Python `fluxtorrent.py`）：只读接口，自行申请站点额度；失败时不改用网页解析。

use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::api::{envelope, float, int, raw};
use super::session::{Session, Step};
use crate::spider::fluxtorrent::{FluxSite, is_zero};
use crate::value::{py_str, text_or_empty, truthy};

/// 说明里对接口的称呼。
const API: (&str, &str) = ("接口", "接口");

/// `FluxTorrent`。
#[derive(Debug)]
pub(crate) struct FluxTorrent;

fn is_success(payload: &Value) -> bool {
    is_zero(payload.get("code"))
}

/// 请求一个接口；没有响应时为空串。
async fn fetch(s: &Session<'_>, site: &FluxSite, path: &str) -> Step<String> {
    Ok(site
        .get(s.access, path, &[])
        .await?
        .map_or(String::new(), |response| response.text))
}

impl SiteParser for FluxTorrent {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.allow_fallback = false;
    }

    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        s.pages.traffic.url = None;
        let Some(user) = envelope(s, html, "获取用户信息", API, is_success, "message")
            .filter(|user| !user.is_empty())
        else {
            return Ok(());
        };
        s.user.userid = raw(&user, "id");
        s.user.username = raw(&user, "username");
        s.user.user_level = Some(raw(&user, "class_name"))
            .filter(|level| truthy(Some(level)))
            .unwrap_or_else(|| text_or_empty(user.get("class")).into());
        s.user.upload = int(&user, "uploaded")?;
        s.user.download = int(&user, "downloaded")?;
        // 只上传未下载时站点把分享率记为无穷大
        s.user.ratio = Some(if user.get("ratio_infinite") == Some(&Value::Bool(true)) {
            0.0
        } else {
            float(&user, "ratio")?
        });
        s.user.bonus = Some(float(&user, "seedbonus")?);
        s.user.seeding = int(&user, "seeding")?;
        let either = |names: [&'static str; 2]| {
            names
                .into_iter()
                .find(|name| truthy(user.get(*name)))
                .unwrap_or(names[1])
        };
        s.user.seeding_size = int(&user, either(["seeding_size", "seedingSize"]))?;
        if let Some(date) = user
            .get(either(["join_at", "joinTime"]))
            .filter(|date| truthy(Some(date)))
        {
            s.user.join_at = s.datetime(&py_str(date));
        }
        // 老版本兼容层缺少做种或注册时间时，再查一次聚合接口补齐
        let known = |name: &str| user.get(name).is_some_and(|value| !value.is_null());
        if !(known("seeding")
            && (known("seeding_size") || known("seedingSize"))
            && (known("join_at") || known("joinTime")))
        {
            s.pages.traffic.url = Some("/api/v1/plugins/ptppUserInfo".to_owned());
        }
        Ok(())
    }

    /// 只补齐缺少的字段；补充接口失败不影响已经取得的资料。
    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let info = envelope(s, html, "获取做种统计", API, is_success, "message");
        s.user.err_msg = None;
        let Some(info) = info else {
            return Ok(());
        };
        if s.user.seeding == 0 {
            s.user.seeding = int(&info, "seeding")?;
        }
        if s.user.seeding_size == 0 {
            s.user.seeding_size = int(&info, "seedingSize")?;
        }
        if !truthy(Some(&s.user.join_at)) {
            s.user.join_at = info
                .get("joinTime")
                .filter(|date| truthy(Some(date)))
                .map_or(Value::Null, |date| s.datetime(&py_str(date)));
        }
        Ok(())
    }

    fn parse<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            if s.apikey.is_empty() && s.token.is_empty() {
                tracing::warn!("{} 未设置 apikey/token，跳过后续操作", s.name);
                return Ok(());
            }
            let mut site = FluxSite::new(s.access, s.site);
            site.context.timeout = 60;
            site.token = if s.apikey.is_empty() {
                s.token.clone()
            } else {
                s.apikey.clone()
            };
            let html = fetch(s, &site, "/api/v1/compat/nexusphp/user.json").await?;
            self.base_info(s, &html)?;
            if let Some(path) = s.pages.traffic.url.clone() {
                let html = fetch(s, &site, &path).await?;
                self.traffic_info(s, &html)?;
            }
            Ok(())
        })
    }
}
