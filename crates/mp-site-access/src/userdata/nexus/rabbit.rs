//! `NexusRabbit` 站点（Python `nexus_rabbit.py`）：资料在网页上，做种列表走接口。
//!
//! Python 版还有读取站内信并标记已读的代码，但只在页面给出未读数时才执行，而该解析器从不设置未读数，
//! 所以实际不会请求；这里同样不读取消息。

use serde_json::{Value, json};

use super::super::SiteParser;
use super::super::session::{Page, ParseError, Session, Step, page};
use super::super::text::{first_text, json_size, parse_float, parse_size, prepare, re, strip};
use crate::value::py_int;

/// `NexusRabbit` 站点。
#[derive(Debug)]
pub(crate) struct NexusRabbit;

impl SiteParser for NexusRabbit {
    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let html = prepare(html);
        let Some(found) = re!(r"user.php\?id=(\d+)").captures(&html) else {
            return Ok(());
        };
        let userid = &found[1];
        s.user.userid = userid.into();
        s.pages.detail.url = Some(format!("user.php?id={userid}"));
        s.pages.traffic.url = None;
        s.pages.user_mail = None;
        s.pages.system_mail = None;
        s.pages.seeding = Page {
            url: Some("api/general".to_owned()),
            params: vec![
                ("page".to_owned(), 1.into()),
                ("limit".to_owned(), 5_000_000.into()),
                ("action".to_owned(), "userTorrentsList".into()),
                (
                    "data".to_owned(),
                    json!({"type": "seeding", "id": py_int(&s.user.userid)?}),
                ),
            ],
            headers: [
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/plain, */*"),
                // 没有这一项时接口返回空数据
                ("X-Requested-With", "XMLHttpRequest"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .to_vec(),
            post: false,
        };
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if let Some(document) = page(html)?
            && let Some(bonus) = first_text(
                document.root(),
                r#"//div[contains(text(), "奶糖余额")]/following-sibling::div[1]/text()"#,
            )?
        {
            s.user.bonus = Some(parse_float(&bonus));
        }
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = page(html)? else {
            return Ok(());
        };
        let Some(info) = document
            .root()
            .select(r#"//div[contains(@class, "layui-hares-user-info-right")]"#)?
            .first()
            .copied()
        else {
            return Ok(());
        };
        let field = |label: &str, rest: &str| {
            first_text(
                info,
                &format!(r#".//span[contains(text(), "{label}")]{rest}"#),
            )
        };
        let value = |label: &str| -> Step<Option<String>> {
            Ok(field(label, "/text()")?.map(|text| {
                let prefix = format!("{label}：");
                text.strip_prefix(&prefix).unwrap_or(&text).to_owned()
            }))
        };
        if let Some(name) = field("用户名", "/a/span/text()")? {
            s.user.username = name.into();
        }
        if let Some(level) = field("等级", "/b/text()")? {
            s.user.user_level = level.into();
        }
        if let Some(date) = field("注册日期", "/text()")? {
            let date = strip(&date).split('\r').next().unwrap_or_default();
            s.user.join_at = s.datetime(date.strip_prefix("注册日期：").unwrap_or(date));
        }
        if let Some(upload) = value("上传量")? {
            s.user.upload = parse_size(&upload);
        }
        if let Some(download) = value("下载量")? {
            s.user.download = parse_size(&download);
        }
        if let Some(ratio) = field("分享率", "/em/text()")? {
            s.user.ratio = Some(parse_float(&ratio));
        }
        Ok(())
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        let Ok(Value::Object(mut reply)) = serde_json::from_str(html) else {
            tracing::error!("解析做种信息失败: 接口响应无效");
            return Ok(None);
        };
        let torrents = match reply.shift_remove("data") {
            None => Vec::new(),
            Some(Value::Array(torrents)) => torrents,
            Some(_) => return Err(ParseError::structure()),
        };
        let mut info = Vec::with_capacity(torrents.len());
        for torrent in &torrents {
            let torrent = torrent.as_object().ok_or_else(ParseError::structure)?;
            let seeders = torrent.get("seeders").map_or(Ok(0), py_int)?;
            info.push([seeders, json_size(torrent.get("size"))]);
        }
        s.user.seeding = i64::try_from(info.len()).unwrap_or(i64::MAX);
        s.user.seeding_size = info.iter().map(|row| row[1]).sum();
        s.user.seeding_info = info;
        Ok(None)
    }
}
