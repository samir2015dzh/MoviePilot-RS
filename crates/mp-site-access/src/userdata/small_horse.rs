//! `SmallHorse` 框架的站点（Python `small_horse.py`）。

use super::SiteParser;
use super::session::{ParseError, Session, Step, page, required};
use super::text::{
    after, first_text, need_text, pair_rows, parse_float, parse_int, parse_size, prepare, re, strip,
};

/// `SmallHorse` 站点。
#[derive(Debug)]
pub(crate) struct SmallHorse;

impl SiteParser for SmallHorse {
    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        if let Some(found) = re!(r"user.php\?id=(\d+)").captures(&prepare(html)) {
            s.pages.detail.url = Some(found[0].to_owned());
            s.pages.seeding.url = Some(format!("torrents.php?type=seeding&userid={}", &found[1]));
            s.user.userid = found[1].into();
        }
        s.pages.traffic.url = Some(format!("user.php?id={}", s.userid()));
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        if let Some(name) = document
            .root()
            .select(r#"//a[contains(@href, "user.php")]//text()"#)?
            .first()
        {
            s.user.username = name.string().into();
        }
        Ok(())
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        let lists = document
            .root()
            .select(r#"//ul[@class = "stats nobullet"]"#)?;
        if lists.is_empty() {
            return Ok(());
        }
        let item = |list: usize, index: usize| {
            lists
                .get(list)
                .ok_or_else(ParseError::structure)?
                .select("li")?
                .get(index)
                .copied()
                .ok_or_else(ParseError::structure)
        };
        // 「名称: 值」形式的条目
        let value = |list: usize, index: usize| -> Step<String> {
            let text = need_text(item(list, index)?, "text()")?;
            Ok(strip(after(&text, ':')?).to_owned())
        };
        let first = lists.get(1).ok_or_else(ParseError::structure)?;
        if let Some(date) = first
            .select("li")?
            .first()
            .map(|li| li.strings("span//text()"))
            .transpose()?
            .and_then(|texts| texts.into_iter().next())
        {
            s.user.join_at = s.datetime(&date);
        }
        s.user.upload = parse_size(&value(1, 2)?);
        s.user.download = parse_size(&value(1, 3)?);
        s.user.ratio = Some(match first_text(item(1, 4)?, "span//text()")? {
            Some(ratio) => parse_float(&ratio.replace('∞', "0")),
            None => parse_float(&value(1, 5)?),
        });
        s.user.bonus = Some(parse_float(&value(1, 5)?));
        s.user.user_level = value(3, 0)?.into();
        s.user.leeching = parse_int(&value(4, 6)?.replace('[', ""));
        Ok(())
    }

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
        let cells = |column: usize| {
            root.select(&format!(
                r#"//table[@id="torrent_table"]//tr[position()>1]/td[{column}]"#
            ))
        };
        s.add_seeding(pair_rows(&cells(6)?, &cells(8)?)?);
        numbered_next_page(s, root)
    }
}

/// 页码条中当前页之后的一页（`SmallHorse` 与 `Unit3D` 相同）；只剩「下一页」箭头时没有后续页。
pub(super) fn numbered_next_page(s: &Session<'_>, root: mp_lxml::Node<'_>) -> Step<Option<String>> {
    let pages = root.select(
        r#"//ul[@class="pagination"]/li[contains(@class,"active")]/following-sibling::li"#,
    )?;
    if pages.len() < 2 {
        return Ok(None);
    }
    let number = pages[0].string();
    let number = strip(&number);
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let listing = s.pages.seeding.url.as_deref().unwrap_or_default();
    Ok(Some(format!("{listing}&page={number}")))
}
