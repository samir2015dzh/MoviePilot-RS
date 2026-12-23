//! 听听歌：从首页取一次性的签到参数，提交一次。

use std::sync::LazyLock;

use regex::Regex;

use super::{ALREADY, EXPIRED, NO_REPLY, NOT_ACCEPTED, Outcome, SIGNED, Visitor};
use crate::evidence::shows;

static TIMESTAMP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"signed_timestamp: "(\d{10})"#).expect("固定正则"));
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"signed_token: "(.*)""#).expect("固定正则"));

pub(super) async fn sign(visitor: &Visitor<'_>) -> Outcome {
    let home = visitor.page("https://totheglory.im").await;
    if home.is_empty() {
        return Err(NO_REPLY.to_owned());
    }
    if home.contains("login.php") {
        return Err(EXPIRED.to_owned());
    }
    if shows(&home, &[r#"<b style="color:green;">已签到</b>"#], false) {
        return Ok(ALREADY);
    }
    let (Some(timestamp), Some(token)) = (TIMESTAMP.captures(&home), TOKEN.captures(&home)) else {
        return Err("签到失败，获取签到参数失败".to_owned());
    };
    let form = [
        ("signed_timestamp", &timestamp[1]),
        ("signed_token", &token[1]),
    ];
    let request = visitor.form("https://totheglory.im/signed.php");
    let reply = visitor.site.submit(visitor.access, request, &form).await;
    let Some(reply) = reply.filter(|reply| reply.status == 200) else {
        return Err(NOT_ACCEPTED.to_owned());
    };
    let reply = String::from_utf8_lossy(&reply.content);
    if shows(&reply, &["您已连续签到"], false) {
        return Ok(SIGNED);
    }
    if shows(&reply, &["亲，您今天已签到过，不要太贪哦"], false) {
        return Ok(ALREADY);
    }
    Err("签到失败，未知原因".to_owned())
}
