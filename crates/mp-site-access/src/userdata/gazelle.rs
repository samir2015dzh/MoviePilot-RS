//! 基于 Gazelle 框架的站点（Python `gazelle.py`）。

use mp_lxml::Node;

use super::SiteParser;
use super::session::{ParseError, Session, Step, page, required};
use super::text::{
    after, capture, first_text, has_class, pair_rows, parse_float, parse_int, parse_size, prepare,
    re, share_ratio, strip,
};

/// Gazelle 站点。
#[derive(Debug)]
pub(crate) struct Gazelle;

impl SiteParser for Gazelle {
    fn logged_in(&mut self, s: &mut Session<'_>, html: &str) -> Step<bool> {
        // 部分站点首页没有退出入口
        if let Some(document) = page(html)?
            && !document
                .root()
                .select(r#"//a[contains(@href, "user.php?id=")]"#)?
                .is_empty()
        {
            return Ok(true);
        }
        Ok(s.check_login(html))
    }

    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        let root = document.root();
        if let Some(link) = root
            .select(r#"//a[contains(@href, "user.php?id=") or contains(@href, "user?id=")]"#)?
            .first()
            && let Some(id) = link
                .get("href")
                .and_then(|href| capture(re!(r"user(?:\.php)?\?id=(\d+)"), href))
        {
            s.pages.seeding.url = Some(format!("torrents.php?type=seeding&userid={id}"));
            s.pages.detail.url = Some(format!("user.php?id={id}"));
            s.user.userid = id.into();
            s.user.username = strip(link.text().ok_or_else(ParseError::structure)?).into();
        }
        let size = |value: &str, stats: &str| -> Step<Option<i64>> {
            let mut text = first_text(root, &format!(r#"//*[@id="{value}"]/@data-value"#))?;
            if text.is_none() {
                text = first_text(root, &format!(r#"//li[@id="{stats}"]/span/text()"#))?;
            }
            Ok(text.map(|text| parse_size(&text)))
        };
        if let Some(upload) = size("header-uploaded-value", "stats_seeding")? {
            s.user.upload = upload;
        }
        if let Some(download) = size("header-downloaded-value", "stats_leeching")? {
            s.user.download = download;
        }
        s.user.ratio = Some(share_ratio(s.user.upload, s.user.download));
        let mut bonus = first_text(root, r#"//a[contains(@href, "bonus")]/@data-tooltip"#)?;
        if bonus.is_none() {
            bonus = first_text(root, r#"//a[contains(@href, "bonus")]"#)?;
        }
        if let Some(bonus) = bonus.and_then(|text| capture(re!(r"([\d,.]+)"), &text)) {
            s.user.bonus = Some(parse_float(&bonus));
        }
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = page(html)? else {
            return Ok(());
        };
        let root = document.root();
        if let Some(level) = first_text(root, r#"//*[@id="class-value"]/@data-value"#)? {
            s.user.user_level = level.into();
        } else if let Some(level) =
            first_text(root, r#"//li[contains(text(), "用户等级")]/text()"#)?
        {
            s.user.user_level = strip(after(&level, ':')?).into();
        }
        let mut date = first_text(root, r#"//*[@id="join-date-value"]/@data-value"#)?;
        if date.is_none() {
            date = first_text(
                root,
                r#"//div[contains(@class, "box_userinfo_stats")]//li[contains(text(), "加入时间")]/span/text()"#,
            )?;
        }
        if let Some(date) = date {
            s.user.join_at = s.datetime(&date);
        }
        // JPopsuki 等站点以文字列出流量
        let size = |label: &str| -> Step<Option<i64>> {
            Ok(first_text(
                root,
                &format!(r#"//li[starts-with(normalize-space(text()), "{label}:")]"#),
            )?
            .and_then(|text| capture(re!(r"(?i)([\d.,]+\s*[GMKT]?i?B)"), &text))
            .map(|text| parse_size(&text)))
        };
        if s.user.upload == 0
            && let Some(upload) = size("Uploaded")?
        {
            s.user.upload = upload;
        }
        if s.user.download == 0
            && let Some(download) = size("Downloaded")?
        {
            s.user.download = download;
        }
        if s.user.ratio.is_none_or(|ratio| ratio == 0.0)
            && s.user.upload != 0
            && s.user.download != 0
        {
            s.user.ratio = Some(share_ratio(s.user.upload, s.user.download));
        }
        Ok(())
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        multi_page: bool,
    ) -> Step<Option<String>> {
        let Some(document) = page(html)? else {
            return Ok(None);
        };
        let root = document.root();
        let rows = torrents(root)?;
        if multi_page {
            s.add_seeding(rows);
        } else {
            if s.user.seeding == 0 {
                s.user.seeding = i64::try_from(rows.len()).unwrap_or(i64::MAX);
            }
            if s.user.seeding_size == 0 {
                s.user.seeding_size = rows.iter().map(|row| row[1]).sum();
            }
            if s.user.seeding_info.is_empty() {
                s.user.seeding_info = rows;
            }
        }
        Ok(root
            .select(
                r#"//a[contains(.//text(), "Next") or contains(.//text(), "下一页") or contains(@title, "下一页") or contains(@title, "Next")]/@href"#,
            )?
            .last()
            .map(|n| strip(&n.string()).to_owned()))
    }
}

/// 种子表中每一行的做种人数与体积。
fn torrents(root: Node<'_>) -> Step<Vec<[i64; 2]>> {
    let table = r#"//table[contains(@id, "torrent")]"#;
    // GPW 等现代页面用语义 class 标记列，标题单元格带 colspan，固定列号对不上，需逐行按 class 读取
    let titled = root.select(&format!(
        "{table}//tr[{}]",
        has_class("TableTorrent-rowTitle")
    ))?;
    if !titled.is_empty() {
        let mut rows = Vec::new();
        for row in titled {
            let cell = |name: &str| first_text(row, &format!("./td[{}]", has_class(name)));
            if let (Some(size), Some(seeders)) = (
                cell("TableTorrent-cellStatSize")?,
                cell("TableTorrent-cellStatSeeders")?,
            ) {
                rows.push([parse_int(&seeders), parse_size(&size)]);
            }
        }
        return Ok(rows);
    }
    let columns = root.select(&format!("{table}//tr[1]/td"))?.len();
    let size_column = match i64::try_from(columns).unwrap_or(i64::MAX) {
        0 => 3,
        columns => columns - 3,
    };
    let sizes = root.select(&format!("{table}//tr[position()>1]/td[{size_column}]"))?;
    let seeders = root.select(&format!(
        "{table}//tr[position()>1]/td[{}]/text()",
        size_column + 2
    ))?;
    pair_rows(&sizes, &seeders)
}
