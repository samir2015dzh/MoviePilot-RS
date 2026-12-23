//! 彩虹岛：答一道题，随机选一个答案，只提交一次；提交后回读页面确认。

use mp_lxml::Document;

use super::{
    ALREADY, EXPIRED, NO_REPLY, NOT_ACCEPTED, NOT_CONFIRMED, Outcome, SIGNED, Visitor, first,
};
use crate::evidence::shows;
use crate::web::Site;

const PAGE: &str = "https://ptchdbits.co/bakatest.php";
const DONE: [&str; 1] = ["今天已经签过到了"];

pub(super) async fn sign(visitor: &Visitor<'_>) -> Outcome {
    let page = visitor.page(PAGE).await;
    if page.is_empty() {
        return Err(NO_REPLY.to_owned());
    }
    if page.contains("login.php") {
        return Err(EXPIRED.to_owned());
    }
    if shows(&page, &DONE, false) {
        return Ok(ALREADY);
    }
    let Some(document) = Document::html(&page) else {
        return Err("签到失败".to_owned());
    };
    let asked = "//td[@class='text' and contains(text(),'请问：')]/text()";
    let asked = first(&document, asked).and_then(|text| {
        let (_, question) = text.split_once("请问：")?;
        (!question.is_empty() && !question.starts_with('\n')).then_some(())
    });
    let options = "//input[@name='choice[]']/@value";
    let options = document.root().strings(options).expect("固定的 XPath");
    let question = first(&document, "//input[@name='questionid']/@value");
    let (Some(()), Some(question), false) = (asked, question, options.is_empty()) else {
        return Err("签到失败，未获取到签到问题".to_owned());
    };
    let form = [
        ("questionid", question.as_str()),
        ("choice[]", &options[visitor.host.random(options.len())]),
        ("usercomment", "太难了！"),
        ("wantskip", "不会"),
    ];
    let reply = visitor.form(PAGE);
    let reply = visitor.site.submit(visitor.access, reply, &form).await;
    let Some(reply) = reply.filter(|reply| reply.status == 200) else {
        return Err(NOT_ACCEPTED.to_owned());
    };
    if shows(&reply.text, &[r"\d+点魔力值"], false) {
        // 奖励数字也会出现在答题说明里，不用浏览器、按缺省超时回读一次，看站点是不是显示已签到。
        let site = Site {
            timeout: None,
            ..visitor.site.clone()
        };
        let checked = site.source(visitor.access, PAGE, false).await;
        return if shows(&checked, &DONE, false) {
            Ok(SIGNED)
        } else {
            Err(NOT_CONFIRMED.to_owned())
        };
    }
    if shows(&reply.text, &DONE, false) {
        return Ok(ALREADY);
    }
    Err("签到失败，请到页面查看".to_owned())
}
