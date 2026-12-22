//! 可乐会员数据接口（Python `colapt.py`）；失败时不改用网页解析，也不留下半份数据。

use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use super::SiteParser;
use super::hdarea::{keyed_profile, username};
use super::session::{Account, Session, Step};
use super::text::{float, re};
use crate::spider::colapt::{INTEGER, KEY_REQUIRED, local_time, response_data};
use crate::spider::keyed::{Checked, integer};

/// 可乐。
#[derive(Debug)]
pub(crate) struct ColaPt;

/// 分享率与瓶盖余额这类定点小数文本。
fn decimal(value: Option<&Value>, signed: bool) -> Checked<f64> {
    value
        .and_then(Value::as_str)
        .filter(|text| {
            re!(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?$").is_match(text)
                && (signed || !text.starts_with('-'))
        })
        .and_then(float)
        .ok_or_else(|| "ColaPT API 数值字段无效".to_owned())
}

fn account(s: &Session<'_>, status: u16, payload: &Value, apikey: &str) -> Checked<Account> {
    let data = response_data(status, payload, apikey)?;
    let count = |name: &str| integer(data.get(name), 0, INTEGER);
    let user = data
        .get("user")
        .and_then(Value::as_object)
        .ok_or("ColaPT API 用户身份无效")?;
    let userid = integer(user.get("id"), 1, INTEGER)?;
    let username = username(user, "ColaPT API 用户名无效")?;
    let join_at = local_time(s.access, data.get("joined_at"))?;
    if join_at.is_null() {
        return Err("ColaPT API 时间字段无效".to_owned());
    }
    let user_level = data.get("class_name").cloned().unwrap_or_default();
    if !user_level.is_null() && !user_level.is_string() {
        return Err("ColaPT API 用户等级无效".to_owned());
    }
    // 流量取计费口径，与站点分享率一致
    let (upload, download) = (
        count("billed_uploaded_bytes")?,
        count("billed_downloaded_bytes")?,
    );
    let ratio = match data.get("ratio") {
        // 没有计费下载量
        None | Some(Value::Null) => None,
        ratio => Some(decimal(ratio, false)?),
    };
    let user = Account {
        username,
        userid: userid.into(),
        user_level,
        join_at,
        upload,
        download,
        ratio,
        bonus: Some(decimal(data.get("points_balance"), true)?),
        seeding: count("seeding")?,
        seeding_size: data
            .get("seeding_bytes")
            .map_or(Ok(0), |v| integer(Some(v), 0, INTEGER))?,
        leeching: count("leeching")?,
        message_unread: count("unread_messages")?,
        ..Account::default()
    };
    // 完成数量不保存，但无效时同样拒绝整份资料
    count("completions")?;
    Ok(user)
}

impl SiteParser for ColaPt {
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
            keyed_profile(s, "/me/stats", KEY_REQUIRED, "ColaPT", account).await;
            Ok(())
        })
    }
}
