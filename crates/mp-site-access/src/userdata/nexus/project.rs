//! `NexusProject` 站点（Python `nexus_project.py`），兼容 `user_detail.php?uid=` 形式的变种。

use super::super::session::{Session, Step, html as parse_html};
use super::super::text::{parse_size, prepare, re, share_ratio};
use super::{Nexus, php};

/// `NexusProject` 站点。
#[derive(Debug, Default)]
pub(crate) struct NexusProject;

impl Nexus for NexusProject {
    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let html = prepare(html);
        if let Some(found) = re!(r"userdetails\.php\?id=(\d+)").captures(&html) {
            s.pages.detail.url = Some(found[0].to_owned());
            s.user.userid = found[1].into();
        } else if let Some(found) = re!(r"user_detail\.php\?uid=(\d+)").captures(&html) {
            s.pages.detail.url = Some(found[0].to_owned());
            s.user.userid = found[1].into();
            if let Some(name) =
                re!(r"user_detail\.php\?uid=\d+[^>]*?>\s*<[^>]*>([^<]+)<").captures(&html)
            {
                s.user.username = super::super::text::strip(&name[1]).into();
            }
        }
        s.pages.seeding.url = Some(format!(
            "viewusertorrents.php?id={}&show=seeding",
            s.userid()
        ));
        Ok(())
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if overview(s, html).unwrap_or(false) {
            return Ok(());
        }
        php::traffic_info(s, html)
    }
}

/// 变种站点以 `span#user_info` 显示流量，单位没有 B 后缀。
fn overview(s: &mut Session<'_>, html: &str) -> Step<bool> {
    let Some(document) = parse_html(html)? else {
        return Ok(false);
    };
    let text = document
        .root()
        .strings(r#"//span[@id="user_info"]//text() | //span[@id="user_info_no_hover"]//text()"#)?
        .join(" ");
    let size = |found: regex::Captures<'_>| {
        parse_size(&format!("{} {}B", &found[1], found[2].to_uppercase()))
    };
    if let Some(found) = re!(r"(?i)上传[：:]\s*([\d.,]+)\s*([GMKT]?i?B?)").captures(&text) {
        s.user.upload = size(found);
    }
    if let Some(found) = re!(r"(?i)下载[：:]\s*([\d.,]+)\s*([GMKT]?i?B?)").captures(&text) {
        s.user.download = size(found);
    }
    if s.user.upload != 0 && s.user.download != 0 {
        s.user.ratio = Some(share_ratio(s.user.upload, s.user.download));
    }
    Ok(s.user.upload != 0 || s.user.download != 0)
}
