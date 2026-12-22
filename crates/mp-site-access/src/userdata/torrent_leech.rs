//! `TorrentLeech`（Python `torrent_leech.py`）。

use super::SiteParser;
use super::session::{Session, Step, page};
use super::text::{
    capture, first_text, has_class, pair_rows, parse_float, parse_size, prepare, re,
};

/// `TorrentLeech`。
#[derive(Debug)]
pub(crate) struct TorrentLeech;

impl SiteParser for TorrentLeech {
    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let html = prepare(html);
        let mut userid = None;
        if let Some(document) = page(&html)? {
            // 顶栏的资料入口属于当前用户，页面其他资料链接可能是别人的
            userid = document
                .root()
                .strings(&format!(
                    "//span[{}]//*[@onclick]/@onclick",
                    has_class("centerTopBar")
                ))?
                .iter()
                .find_map(|route| re!(r"/profile/([^/]+)/view").captures(route))
                .map(|found| super::text::strip(&found[1]).to_owned())
                .filter(|id| !id.is_empty());
        }
        let Some(userid) = userid.or_else(|| capture(re!(r"/profile/([^/]+)/"), &html)) else {
            s.user.err_msg = Some("未获取到用户ID".to_owned());
            s.pages.detail.url = None;
            s.pages.traffic.url = None;
            s.pages.seeding.url = None;
            return Ok(());
        };
        s.pages.detail.url = Some(format!("profile/{userid}/view"));
        s.pages.traffic.url = None;
        s.pages.seeding.url = Some(format!("profile/{userid}/seeding"));
        s.user.userid = userid.into();
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, _html: &str) -> Step {
        s.user.username = s.user.userid.clone();
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = page(&prepare(html))? else {
            return Ok(());
        };
        let root = document.root();
        let field = |label: &str| {
            first_text(
                root,
                &format!(
                    r#"//table[contains(@class, "profileViewTable")]//tr/td[normalize-space()="{label}"]/following-sibling::td[1]/text()"#
                ),
            )
        };
        let block = |name: &str| {
            first_text(
                root,
                &format!(r#"//div[contains(@class,"{name}")]//span/text()"#),
            )
        };
        let mut name = first_text(
            root,
            &format!("//div[{}]/text()", has_class("profile-username")),
        )?;
        if name.is_none() {
            name = field("Username")?;
        }
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            s.user.username = name.into();
        }
        if let Some(upload) = block("profile-uploaded")? {
            s.user.upload = parse_size(&upload);
        }
        if let Some(download) = block("profile-downloaded")? {
            s.user.download = parse_size(&download);
        }
        if let Some(ratio) = block("profile-ratio")? {
            s.user.ratio = Some(parse_float(&ratio.replace('∞', "0")));
        }
        if let Some(level) = field("Class")? {
            s.user.user_level = level.into();
        }
        if let Some(date) = field("Registration date")? {
            s.user.join_at = s.datetime(&date);
        }
        if let Some(bonus) = first_text(
            root,
            r#"//span[contains(@class, "total-TL-points")]/text()"#,
        )? {
            s.user.bonus = Some(parse_float(&bonus));
        }
        Ok(())
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        if let Some(document) = page(html)? {
            let root = document.root();
            let sizes = root.select("//tbody/tr/td[2]")?;
            let seeders = root.select("//tbody/tr/td[7]/text()")?;
            s.add_seeding(pair_rows(&sizes, &seeders)?);
        }
        Ok(None)
    }
}
