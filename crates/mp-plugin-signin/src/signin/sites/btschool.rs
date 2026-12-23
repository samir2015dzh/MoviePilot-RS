//! 学校：打开首页看有没有签到，没有就打开签到地址。

use mp_site_access::page::is_logged_in;

use super::{ALREADY, EXPIRED, NO_REPLY, NOT_ACCEPTED, NOT_CONFIRMED, Outcome, SIGNED, Visitor};
use crate::evidence::has_signin_evidence;

pub(super) async fn sign(visitor: &Visitor<'_>) -> Outcome {
    let home = visitor.page("https://pt.btschool.club").await;
    if home.is_empty() {
        return Err(NO_REPLY.to_owned());
    }
    if !is_logged_in(&home) {
        return Err(EXPIRED.to_owned());
    }
    if has_signin_evidence(&home) {
        return Ok(ALREADY);
    }
    let reply = visitor.page("https://pt.btschool.club/index.php?action=addbonus");
    let reply = reply.await;
    if reply.is_empty() {
        return Err(NOT_ACCEPTED.to_owned());
    }
    if is_logged_in(&reply) && has_signin_evidence(&reply) {
        return Ok(SIGNED);
    }
    Err(NOT_CONFIRMED.to_owned())
}
