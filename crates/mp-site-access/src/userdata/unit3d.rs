//! 基于 `Unit3D` 框架的站点（Python `unit3d.py`）。

use mp_torrent::pyurl::urlsplit_raw;

use super::SiteParser;
use super::session::{Session, Step, page, required};
use super::small_horse::numbered_next_page;
use super::text::{
    capture, download_pattern, first_text, pair_rows, parse_float, parse_size, prepare,
    ratio_pattern, re, upload_pattern,
};

/// `Unit3D` 站点；以用户名作为用户标识。
#[derive(Debug)]
pub(crate) struct Unit3d;

impl SiteParser for Unit3d {
    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let document = required(&prepare(html))?;
        let root = document.root();
        let name = root
            .select(r#"//a[contains(@href, "/users/") and contains(@href, "settings")]/@href"#)?
            .first()
            .and_then(|href| {
                re!(r"/users/(.+)/settings")
                    .captures(&href.string())
                    .map(|found| found[1].to_owned())
            });
        if let Some(name) = &name {
            s.user.username = name.as_str().into();
            s.user.userid = name.as_str().into();
            s.pages.seeding.url = Some(format!(
                "/users/{name}/active?perPage=100&client=&seeding=include"
            ));
            s.pages.detail.url = Some(format!("/users/{name}"));
        }
        let mut links = root.select(r#"//a[contains(@href, "bonus/earnings")]"#)?;
        if links.is_empty()
            && let Some(name) = &name
        {
            // 只认当前用户的魔力值入口
            let prefix = format!("/users/{name}/bonus/");
            for link in
                root.select(r#"//a[contains(@href, "/users/") and contains(@href, "/bonus/")]"#)?
            {
                if urlsplit_raw(link.get("href").unwrap_or_default())?
                    .path
                    .starts_with(&prefix)
                {
                    links.push(link);
                }
            }
        }
        if let Some(bonus) = links
            .first()
            .and_then(|link| capture(re!(r"([\d,.]+)"), &link.string()))
        {
            s.user.bonus = Some(parse_float(&bonus));
        }
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = page(html)? else {
            return Ok(());
        };
        let root = document.root();
        if let Some(level) = first_text(
            root,
            r#"//div[contains(@class, "content")]//span[contains(@class, "badge-user")]/text()"#,
        )? {
            s.user.user_level = level.into();
        }
        if let Some(date) = root
            .select(
                r#"//div[contains(@class, "content")]//h4[contains(text(), "注册日期") or contains(text(), "註冊日期") or contains(text(), "Registration date")]/text()"#,
            )?
            .first()
        {
            let date = date
                .string()
                .replace("注册日期", "")
                .replace("註冊日期", "")
                .replace("Registration date", "");
            s.user.join_at = s.datetime(&date);
        }
        Ok(())
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let html = prepare(html);
        s.user.upload = capture(upload_pattern(), &html).map_or(0, |v| parse_size(&v));
        s.user.download = capture(download_pattern(), &html).map_or(0, |v| parse_size(&v));
        s.user.ratio = Some(capture(ratio_pattern(), &html).map_or(0.0, |v| parse_float(&v)));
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
        let column = |name: &str, pick: &str, default: usize| -> Step<usize> {
            let head = format!(r#"//thead//th[contains(@class,"{name}")]"#);
            if root.select(&head)?.is_empty() {
                return Ok(default);
            }
            Ok(root
                .select(&format!("{head}{pick}/preceding-sibling::th"))?
                .len()
                + 1)
        };
        let cells = |column: usize| root.select(&format!("//tr[position()]/td[{column}]"));
        let sizes = cells(column("size", "[1]", 9)?)?;
        let seeders = cells(column("seeders", "", 2)?)?;
        s.add_seeding(pair_rows(&sizes, &seeders)?);
        numbered_next_page(s, root)
    }
}
