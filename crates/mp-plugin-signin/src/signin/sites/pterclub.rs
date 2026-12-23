//! 猫站：签到接口在站点自己的地址上，应答是 JSON。

use mp_torrent::pyurl::urljoin;
use serde_json::Value;

use super::{ALREADY, EXPIRED, NO_REPLY, Outcome, SIGNED, Visitor};
use crate::evidence::has_signin_evidence;

pub(super) async fn sign(visitor: &Visitor<'_>) -> Outcome {
    let base = visitor.site.url.trim_end_matches('/');
    let url = urljoin(base, "attendance-ajax.php").map_err(|_| NO_REPLY.to_owned())?;
    let text = visitor.page(&url).await;
    if text.is_empty() {
        return Err(NO_REPLY.to_owned());
    }
    if text.contains("login.php") {
        return Err(EXPIRED.to_owned());
    }
    let Ok(Value::Object(reply)) = serde_json::from_str(&text) else {
        return Err("签到失败，签到接口返回数据异常".to_owned());
    };
    let text = |key: &str| reply.get(key).and_then(Value::as_str).unwrap_or_default();
    match text("status") {
        "1" => Ok(SIGNED),
        "0" if has_signin_evidence(text("message")) => Ok(ALREADY),
        _ => Err("签到失败，签到接口未返回明确的成功或重复签到结果".to_owned()),
    }
}
