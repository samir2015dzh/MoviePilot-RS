//! U2：九点以后答一道题，随机选一个答案，只提交一次；提交后最多回读三次确认。

use std::time::Duration;

use mp_lxml::Document;
use mp_site_access::page::is_logged_in;

use super::{
    ALREADY, EXPIRED, NO_REPLY, NOT_ACCEPTED, NOT_CONFIRMED, Outcome, SIGNED, TOO_EARLY, Visitor,
};
use crate::evidence::shows;

const PAGE: &str = "https://u2.dmhy.org/showup.php";
/// 每道题的答案个数。
const ANSWERS: usize = 4;

/// 已登录，并且显示当天的完成提示。发言区会引用站点公告里的“視為簽到失敗”，不能因此否定；导航栏可能还是昨天的状态，不算。
fn signed(page: &str) -> bool {
    const DONE: [&str; 1] = [r"(?:感谢|感謝)[，,]\s*(?:今天|今日)已[签簽]到[。.!]"];
    let asking = |document: Document| {
        let asked = document.root().select("//input[@name='req']");
        !asked.expect("固定的 XPath").is_empty()
    };
    is_logged_in(page)
        && Document::html(page).is_some_and(|document| !asking(document))
        && shows(page, &DONE, true)
}

pub(super) async fn sign(visitor: &Visitor<'_>) -> Outcome {
    if visitor.hour < 9 {
        return Err(TOO_EARLY.to_owned());
    }
    let page = visitor.page(PAGE).await;
    if page.is_empty() {
        return Err(NO_REPLY.to_owned());
    }
    if !is_logged_in(&page) {
        return Err(EXPIRED.to_owned());
    }
    if signed(&page) {
        return Ok(ALREADY);
    }
    let lost = || Err("签到失败".to_owned());
    let Some(document) = Document::html(&page) else {
        return lost();
    };
    // 带一次性参数的才是答题表单，历史查询的表单不是。
    let forms = document.root().select("//form[.//input[@name='req']]");
    let Some(form) = forms.expect("固定的 XPath").into_iter().next() else {
        tracing::error!("{} 签到失败，未获取到相关签到参数", visitor.site.name);
        return lost();
    };
    let values = |xpath: &str| form.strings(xpath).expect("固定的 XPath");
    let hidden = ["req", "hash", "form", "_csrf"].map(|name| {
        let value = values(&format!(".//input[@name='{name}']/@value"));
        (name, value.into_iter().next())
    });
    let names = values(".//td/input[@type='submit']/@name");
    let answers = values(".//td/input[@type='submit']/@value");
    let count = names.len().min(answers.len()).min(ANSWERS);
    if count == 0 || hidden.iter().any(|(_, value)| value.is_none()) {
        tracing::error!("{} 签到失败，未获取到相关签到参数", visitor.site.name);
        return lost();
    }
    let answer = visitor.host.random(count);
    let mut form: Vec<(&str, &str)> = hidden
        .iter()
        .map(|(name, value)| (*name, value.as_deref().unwrap_or_default()))
        .collect();
    form.push(("message", "一切随缘~"));
    form.push((&names[answer], &answers[answer]));

    let mut request = visitor.form("https://u2.dmhy.org/showup.php?action=show");
    request.headers = [
        ("User-Agent", visitor.site.ua.as_str()),
        ("Referer", PAGE),
        ("Origin", "https://u2.dmhy.org"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .to_vec();
    let reply = visitor.site.submit(visitor.access, request, &form).await;
    if reply.is_none_or(|reply| reply.status != 200) {
        return Err(NOT_ACCEPTED.to_owned());
    }
    for attempt in 0..3 {
        if attempt > 0 {
            visitor.host.pause(Duration::from_secs(1)).await;
        }
        if signed(&visitor.page(PAGE).await) {
            return Ok(SIGNED);
        }
    }
    Err(NOT_CONFIRMED.to_owned())
}
