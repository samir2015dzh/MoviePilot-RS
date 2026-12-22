//! `FileList`（Python `file_list.py`）。

use super::SiteParser;
use super::session::{Session, Step, page, required};
use super::text::{
    first_text, nth_text, pair_rows, parse_float, parse_int, parse_size, prepare, re, strip,
};

/// `FileList`。
#[derive(Debug)]
pub(crate) struct FileList;

impl SiteParser for FileList {
    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if let Some(found) = re!(r"userdetails.php\?id=(\d+)").captures(&prepare(html)) {
            s.pages.detail.url = Some(found[0].to_owned());
            s.user.userid = found[1].into();
        }
        s.pages.seeding.url = Some(format!(
            "snatchlist.php?id={}&action=torrents&type=seeding",
            s.userid()
        ));
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        if let Some(name) = document
            .root()
            .select(&format!(
                r#"//a[contains(@href, "userdetails") and contains(@href, "{}")]//text()"#,
                s.userid()
            ))?
            .first()
        {
            s.user.username = name.string().into();
        }
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        let root = document.root();
        let path = |label: &str| {
            format!(r#"//table//tr/td[text()="{label}"]/following-sibling::td//text()"#)
        };
        let field = |label: &str| first_text(root, &path(label));
        if let Some(upload) = field("Uploaded")? {
            s.user.upload = parse_size(&upload);
        }
        if let Some(download) = field("Downloaded")? {
            s.user.download = parse_size(&download);
        }
        let ratio = field("Share ratio")?.map_or(0.0, |v| parse_float(&v));
        s.user.ratio = Some(if s.user.download == 0 { 0.0 } else { ratio });
        let seeds = path("Seed bonus");
        if !root.select(&seeds)?.is_empty() {
            s.user.seeding = parse_int(&nth_text(root, &seeds, 1)?);
            s.user.seeding_size = parse_size(&nth_text(root, &seeds, 3)?);
        }
        if let Some(level) = field("Class")? {
            s.user.user_level = level.into();
        }
        if let Some(date) = first_text(
            root,
            r#"//table//tr/td[contains(text(), "Join")]/following-sibling::td//text()"#,
        )? {
            s.user.join_at = s.datetime(strip(date.split('(').next().unwrap_or_default()));
        }
        if let Some(bonus) = first_text(root, r#"//a[contains(@href, "shop.php")]"#)? {
            s.user.bonus = Some(parse_float(&bonus));
        }
        Ok(())
    }

    /// 做种数量与体积来自详情页，列表只提供做种人数分布。
    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        if let Some(document) = page(html)? {
            let cells = |column: usize| {
                document
                    .root()
                    .select(&format!("//table/tr[position()>1]/td[{column}]"))
            };
            let rows = pair_rows(&cells(6)?, &cells(7)?)?;
            s.user.seeding_info.extend(rows);
        }
        Ok(None)
    }
}
