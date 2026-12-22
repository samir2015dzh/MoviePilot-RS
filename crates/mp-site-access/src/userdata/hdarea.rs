//! 高清视界用户汇总接口（Python `hdarea.py`）；失败时不改用网页解析，也不留下半份数据。

use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};

use super::SiteParser;
use super::session::{Account, Session, Step};
use crate::module::rate_config;
use crate::spider::common::{ApiContext, hide, is_rate_limited, json_or_none};
use crate::spider::hdarea::{INTEGER, KEY_REQUIRED, number, response_data};
use crate::spider::keyed::{Checked, KeyedSite, integer};
use crate::value::{py_str, text_or_empty, truthy};

/// 高清视界。
#[derive(Debug)]
pub(crate) struct HdArea;

/// 以 API Key 单次读取用户资料；校验全部通过后才写入结果。
pub(super) async fn keyed_profile(
    s: &mut Session<'_>,
    path: &str,
    key_required: &str,
    label: &str,
    parse: impl Fn(&Session<'_>, u16, &Value, &str) -> Checked<Account>,
) {
    let site = KeyedSite {
        name: s.name.clone(),
        api_url: Some(text_or_empty(s.site.get("api_url")))
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| format!("{}/api/v1", s.site_url.trim_end_matches('/')))
            .trim_end_matches('/')
            .to_owned(),
        site_url: s.site_url.clone(),
        apikey: mp_config::py_strip(&s.apikey).to_owned(),
        context: ApiContext {
            ua: s.ua.clone().unwrap_or_default(),
            use_proxy: s.proxy.is_some(),
            proxy: s.proxy.clone(),
            timeout: 60,
        },
        rate: rate_config(s.site),
    };
    let result = async {
        if site.apikey.is_empty() {
            return Err(key_required.to_owned());
        }
        let response = site
            .get(s.access, path, Vec::new())
            .await?
            .ok_or_else(|| format!("无法连接 {label} API"))?;
        let payload = json_or_none(&response).unwrap_or_default();
        parse(s, response.status, &payload, &site.apikey)
    };
    match result.await {
        Ok(user) => s.user = user,
        Err(message) => {
            let message = hide(&message, &site.apikey);
            if is_rate_limited(&message) {
                s.access.defer_site(&site.rate, &message);
            }
            tracing::warn!("{} 用户数据刷新失败：{message}", s.name);
            s.user.err_msg = Some(message);
        }
    }
}

/// 不为空白的用户名。
pub(super) fn username(user: &Map<String, Value>, error: &str) -> Checked<Value> {
    user.get("username")
        .filter(|name| {
            name.as_str()
                .is_some_and(|name| !mp_config::py_strip(name).is_empty())
        })
        .cloned()
        .ok_or_else(|| error.to_owned())
}

#[allow(clippy::cast_precision_loss)]
fn account(s: &Session<'_>, status: u16, payload: &Value, apikey: &str) -> Checked<Account> {
    let data = response_data(status, payload, apikey)?;
    let count = |name: &str| integer(data.get(name), 0, INTEGER);
    let or_zero = |name: &str| {
        data.get(name)
            .map_or(Ok(0), |v| integer(Some(v), 0, INTEGER))
    };
    if data.get("enabled") == Some(&Value::Bool(false)) {
        return Err("HDArea 账号已被禁用".to_owned());
    }
    let username = username(data, "HDArea API 用户名无效")?;
    let userid = integer(data.get("id"), 1, INTEGER)?;
    let (upload, download) = (count("uploaded")?, count("downloaded")?);
    let user_level = match data.get("class_name").filter(|v| truthy(Some(v))) {
        Some(Value::String(name)) => name.clone(),
        Some(_) => return Err("HDArea API 用户等级无效".to_owned()),
        None => data
            .get("class")
            .filter(|v| truthy(Some(v)))
            .map_or(String::new(), py_str),
    };
    let ratio = match data.get("share_ratio") {
        None | Some(Value::Null) if download == 0 => 0.0,
        None | Some(Value::Null) => upload as f64 / download as f64,
        ratio => number(ratio)?,
    };
    let bonus = data.get("seedbonus").map_or(Ok(0.0), |v| number(Some(v)))?;
    let user = Account {
        username,
        userid: userid.into(),
        user_level: user_level.into(),
        join_at: s.json_datetime(data.get("added")),
        upload,
        download,
        ratio: Some(ratio),
        bonus: Some(bonus),
        seeding: count("seeding_count")?,
        seeding_size: count("seeding_size")?,
        leeching: or_zero("leeching_count")?,
        message_unread: or_zero("unread_messages_count")?,
        ..Account::default()
    };
    // 发布与完成数量不保存，但无效时同样拒绝整份资料
    or_zero("uploaded_torrents_count")?;
    or_zero("completed_torrents_count")?;
    Ok(user)
}

impl SiteParser for HdArea {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.allow_fallback = false;
    }

    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn parse<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            keyed_profile(s, "/user/profile", KEY_REQUIRED, "HDArea", account).await;
            Ok(())
        })
    }
}
