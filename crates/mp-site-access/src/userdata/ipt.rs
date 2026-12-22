//! `IPTorrents`（Python `ipt.py`）。

use super::SiteParser;
use super::session::{ParseError, Session, Step, page, required};
use super::text::{
    capture, first_text, need_text, nth_text, parse_float, parse_int, parse_size, prepare, re,
};

/// `IPTorrents`。
#[derive(Debug)]
pub(crate) struct Ipt;

impl SiteParser for Ipt {
    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        let root = document.root();
        if let Some(name) = root
            .select(r#"//a[contains(@href, "/u/")]//text()"#)?
            .last()
        {
            s.user.username = name.string().into();
        }
        if let Some(id) = first_text(root, r#"//a[contains(@href, "/u/")]/@href"#)?
            .and_then(|href| capture(re!(r"/u/(\d+)"), &href))
        {
            s.pages.detail.url = Some(format!("user.php?u={id}"));
            s.pages.seeding.url = Some(format!("peers?u={id}"));
            s.user.userid = id.into();
        }
        if let Some(stats) = root
            .select(r#"//div[@class = "stats"]/div/div"#)?
            .first()
            .copied()
        {
            let links = stats.select("a")?;
            let link = |index: usize| links.get(index).copied().ok_or_else(ParseError::structure);
            s.user.upload = parse_size(nth_text(stats, "span/text()", 1)?.trim());
            s.user.download = parse_size(nth_text(stats, "span/text()", 2)?.trim());
            s.user.seeding = parse_int(&nth_text(link(2)?, "text()", 0)?);
            s.user.leeching = parse_int(&nth_text(link(2)?, "text()", 1)?);
            let ratio = need_text(stats, "span/text()")?;
            s.user.ratio = Some(parse_float(&ratio.replace('-', "0")));
            s.user.bonus = Some(parse_float(&nth_text(link(3)?, "text()", 0)?));
        }
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = page(html)? else {
            return Ok(());
        };
        let root = document.root();
        let field = |label: &str| {
            first_text(
                root,
                &format!(r#"//tr/th[text()="{label}"]/following-sibling::td[1]/text()"#),
            )
        };
        if let Some(level) = field("Class")? {
            s.user.user_level = level.into();
        }
        if let Some(date) = field("Join date")? {
            s.user.join_at = s.datetime(date.split(" (").next().unwrap_or_default());
        }
        Ok(())
    }

    /// 做种与下载在同一张表里，以 `Leechers` 标题行分界。
    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        let Some(document) = page(html)? else {
            return Ok(None);
        };
        let root = document.root();
        let leechers = r#"//tr/td[text() = "Leechers"]"#;
        let end = if root.select(leechers)?.is_empty() {
            3
        } else {
            let before = root.select(&format!("{leechers}/../preceding-sibling::tr"))?;
            i64::try_from(before.len()).unwrap_or(i64::MAX) - 2
        };
        let sizes = root.strings(
            r#"//tr/td[text() = "Seeders"]/../following-sibling::tr/td[position()=6]/text()"#,
        )?;
        s.user.seeding = if sizes.is_empty() { 0 } else { end };
        // 分界在表格开头时按倒数计（Python 切片）
        let taken = usize::try_from(end).unwrap_or_else(|_| {
            sizes
                .len()
                .saturating_sub(usize::try_from(end.unsigned_abs()).unwrap_or(usize::MAX))
        });
        s.user.seeding_size = sizes
            .iter()
            .take(taken)
            .map(|text| {
                let inner = if text.contains('(') && text.contains(')') {
                    text.rsplit('(')
                        .next()
                        .and_then(|part| part.split(')').next())
                        .unwrap_or_default()
                } else {
                    text
                };
                parse_size(inner)
            })
            .sum();
        Ok(None)
    }
}
