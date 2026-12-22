//! 基于 Discuz! X 论坛页面的站点（Python `discuz.py`）。

use super::SiteParser;
use super::session::{ParseError, Session, Step, page, required};
use super::text::{first_text, pair_rows, parse_float, parse_size, prepare, re, strip};

/// Discuz! X 站点。
#[derive(Debug)]
pub(crate) struct Discuz;

impl SiteParser for Discuz {
    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        let links = document.root().select(r#"//a[contains(@href, "&uid=")]"#)?;
        if let Some(link) = links.first()
            && let Some(href) = link.get("href")
            && let Some(found) = re!(r"&uid=(\d+)").captures(href)
        {
            s.user.userid = found[1].into();
            s.pages.seeding.url = Some("forum.php?&mod=torrents&cat_5up=on".to_owned());
            s.pages.detail.url = Some(href.to_owned());
            s.user.username = strip(link.text().ok_or_else(ParseError::structure)?).into();
        }
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = page(html)? else {
            return Ok(());
        };
        let root = document.root();
        if let Some(level) = root
            .select(r#"//a[contains(@href, "usergroup")]/text()"#)?
            .last()
        {
            s.user.user_level = strip(&level.string()).into();
        }
        if let Some(date) = first_text(root, r#"//li[em[text()="注册时间"]]/text()"#)? {
            s.user.join_at = s.datetime(&date);
        }
        // 分享率可能与其他指标在同一行，合并子标签文本后按标签取值
        for item in root.select(r#"//li[contains(., "分享率")]"#)? {
            if let Some(found) =
                re!(r"分享率\s*[:：]?\s*[（(]?\s*([\d,.]+)").captures(&item.string())
            {
                s.user.ratio = Some(parse_float(&found[1]));
                break;
            }
        }
        if let Some(bonus) = first_text(root, r#"//li[em[text()="积分"]]/text()"#)? {
            s.user.bonus = Some(parse_float(&bonus));
        }
        let size = |label: &str| -> Step<Option<i64>> {
            Ok(first_text(
                root,
                &format!(r#"//li[em[contains(text(),"{label}")]]/text()"#),
            )?
            .map(|text| parse_size(text.rsplit('/').next().unwrap_or_default())))
        };
        if let Some(upload) = size("上传量")? {
            s.user.upload = upload;
        }
        if let Some(download) = size("下载量")? {
            s.user.download = download;
        }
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
        let column = |icon: &str, default: usize| -> Step<usize> {
            let head = format!(
                r#"//tr[position()=1]/td[.//img[@class="{icon}"] and .//img[@alt="{icon}"]]"#
            );
            if root.select(&head)?.is_empty() {
                return Ok(default);
            }
            Ok(root.select(&format!("{head}/preceding-sibling::td"))?.len() + 1)
        };
        let sizes = root.select(&format!("//tr[position()>1]/td[{}]", column("size", 3)?))?;
        let seeders = root.select(&format!(
            "//tr[position()>1]/td[{}]//text()",
            column("seeders", 4)?
        ))?;
        s.add_seeding(pair_rows(&sizes, &seeders)?);
        Ok(root
            .select(r#"//a[contains(.//text(), "下一页") or contains(.//text(), "下一頁")]/@href"#)?
            .last()
            .map(|n| strip(&n.string()).to_owned()))
    }
}
