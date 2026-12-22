//! 星空的 `FireFly` 页面（Python `starspace.py`）。

use std::collections::{BTreeMap, HashSet};

use mp_indexer::pyurl::quote_plus;
use mp_lxml::Node;
use mp_torrent::pyurl::{SplitUrl, parse_qsl, query_values, urljoin, urlsplit_raw, urlunsplit};
use serde_json::Value;

use super::super::session::{Session, Step, html as parse_html};
use super::super::text::{parse_float, parse_int, parse_size, prepare, re, share_ratio, strip};
use super::Nexus;

/// 等级图片 class1 至 class11 对应的名称。
const LEVELS: [&str; 11] = [
    "User",
    "Power User",
    "Elite User",
    "Crazy User",
    "Insane User",
    "Veteran User",
    "Extreme User",
    "Ultimate User",
    "Master User",
    "Star User",
    "God User",
];

/// 星空。
#[derive(Debug, Default)]
pub(crate) struct StarSpace {
    /// 已请求或已安排的做种页面
    visited: HashSet<String>,
}

impl Nexus for StarSpace {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.allow_fallback = false;
    }

    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        s.user.userid = Value::Null;
        s.pages.detail.url = None;
        s.pages.seeding.url = None;
        s.pages.traffic.url = None;
        // 星空的消息协议不同，不能请求通用消息页
        s.pages.user_mail = None;
        s.pages.system_mail = None;
        let Some(document) = parse_html(&prepare(html))? else {
            return Ok(());
        };
        for link in document
            .root()
            .select(r#"//a[contains(@href, "user_detail.php")]"#)?
        {
            let target =
                urlsplit_raw(&urljoin(&s.site_url, link.get("href").unwrap_or_default())?)?;
            let ids = query_values(target.query.as_deref().unwrap_or_default(), "uid");
            let [id] = ids.as_slice() else { continue };
            let valid = id.bytes().all(|b| b.is_ascii_digit()) && id.bytes().any(|b| b != b'0');
            if !valid || !same_site(s, &target)? || target.path != "/p_user/user_detail.php" {
                continue;
            }
            let name = link.string();
            let name = strip(&name);
            s.user.username = if name.is_empty() {
                Value::Null
            } else {
                name.into()
            };
            s.pages.detail.url = Some(format!("p_user/user_detail.php?uid={id}"));
            s.pages.seeding.url = Some(format!("p_torrent/torrent_user.php?pop=8&uid={id}"));
            s.user.userid = id.as_str().into();
            break;
        }
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        overview(s, &prepare(html))
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        overview(s, html)
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        let Some(document) = parse_html(html)? else {
            return Ok(());
        };
        overview(s, html)?;
        let root = document.root();
        let text = |label: &str| -> Step<Option<String>> {
            Ok(profile(root, label)?
                .map(|cell| strip(&cell.string()).to_owned())
                .filter(|value| !value.is_empty()))
        };
        if let Some(name) = text("用户名称")? {
            s.user.username = name.into();
        }
        if let Some(date) = text("加入日期")? {
            s.user.join_at = s.datetime(date.split(" (").next().unwrap_or_default());
        }
        if let Some(bonus) = text("魔力")? {
            s.user.bonus = Some(parse_float(&bonus));
        }
        if let Some(level) = profile(root, "用户等级")? {
            let markers = level.strings(".//img/@alt | .//img/@src")?.join(" ");
            if let Some(level) = re!(r"class(\d+)")
                .captures(&markers)
                .and_then(|found| found[1].parse::<usize>().ok()?.checked_sub(1))
                .and_then(|index| LEVELS.get(index))
            {
                s.user.user_level = (*level).into();
            }
        }
        if let Some(transfer) = profile(root, "传输")? {
            let cells = transfer.select(r#".//tr[@id="tr_item_min"]/td"#)?;
            if cells.len() >= 4 {
                if let Some(size) = size(&cells[0].string()) {
                    s.user.upload = size;
                }
                if let Some(size) = size(&cells[2].string()) {
                    s.user.download = size;
                }
                let ratio = cells[3].string();
                let ratio = strip(&ratio);
                s.user.ratio = Some(if re!(r"^[\d,]+(?:\.\d+)?$").is_match(ratio) {
                    parse_float(ratio)
                } else {
                    share_ratio(s.user.upload, s.user.download)
                });
            }
        }
        Ok(())
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        multi_page: bool,
    ) -> Step<Option<String>> {
        let Some(document) = parse_html(html)? else {
            return Ok(None);
        };
        let root = document.root();
        if !multi_page {
            let first = s.url(s.pages.seeding.url.as_deref().unwrap_or_default())?;
            self.visited = HashSet::from([first]);
        }
        let rows = root.select(
            r#"//table[@id="table_tm"]//tr[@id="tr_list" or starts-with(@class, "tm_tr")]"#,
        )?;
        for row in &rows {
            let cells = row.select("./td")?;
            if cells.len() < 4 {
                continue;
            }
            let Some(size) = size(&cells[3].string()) else {
                tracing::warn!("{} 做种列表存在无法解析的体积，统计可能不完整", s.name);
                continue;
            };
            s.user.seeding += 1;
            s.user.seeding_size += size;
            // 页面没有做种人数时不伪造人数分布
            let seeders = cells.get(4).map(|cell| cell.string()).unwrap_or_default();
            if re!(r"^[\d,]+$").is_match(strip(&seeders)) {
                s.user.seeding_info.push([parse_int(&seeders), size]);
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        self.next_page(s, root)
    }
}

impl StarSpace {
    /// 下一页；跨站、跨账号、其他列表或已安排过的链接不要。
    fn next_page(&mut self, s: &Session<'_>, root: Node<'_>) -> Step<Option<String>> {
        let base = s.url(s.pages.seeding.url.as_deref().unwrap_or_default())?;
        let userid = s.userid();
        for link in root.strings(
            r#"//a[@rel="next" or contains(., "下一页") or contains(., "下一頁")]/@href"#,
        )? {
            let target = urlsplit_raw(&urljoin(&base, &link)?)?;
            let mut query: BTreeMap<String, String> =
                parse_qsl(target.query.as_deref().unwrap_or_default())
                    .into_iter()
                    .collect();
            let expected = |name: &str, value: &str| query.get(name).is_none_or(|v| v == value);
            if !same_site(s, &target)?
                || target.path != "/p_torrent/torrent_user.php"
                || !expected("pop", "8")
                || !expected("uid", &userid)
            {
                continue;
            }
            query.insert("pop".to_owned(), "8".to_owned());
            query.insert("uid".to_owned(), userid.clone());
            let query = query
                .iter()
                .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
                .collect::<Vec<_>>()
                .join("&");
            let next = urlunsplit(
                target.scheme.as_deref(),
                target.netloc.as_deref(),
                &target.path,
                Some(&query),
                None,
            );
            if self.visited.insert(next.clone()) {
                return Ok(Some(next));
            }
        }
        Ok(None)
    }
}

/// 与站点首页同协议、同主机。
fn same_site(s: &Session<'_>, target: &SplitUrl) -> Step<bool> {
    let base = urlsplit_raw(&s.base_url)?;
    Ok(target.scheme == base.scheme && target.netloc == base.netloc)
}

/// 单位省略 B 后缀的容量；格式无效时为 `None`。
fn size(value: &str) -> Option<i64> {
    let found = re!(r"(?i)^\s*([\d,]+(?:\.\d+)?)\s*([KMGTPI](?:i?B)?|B)?\s*$").captures(value)?;
    let unit = found
        .get(2)
        .map_or("B".to_owned(), |m| m.as_str().to_uppercase());
    let suffix = if unit.ends_with('B') { "" } else { "B" };
    Some(parse_size(&format!("{} {unit}{suffix}", &found[1])))
}

/// 资料表中某个字段的值单元格。
fn profile<'a>(root: Node<'a>, label: &str) -> Step<Option<Node<'a>>> {
    Ok(root
        .select(&format!(
            r#"//tr/td[normalize-space(.)="{label}"]/following-sibling::td[1]"#
        ))?
        .first()
        .copied())
}

/// 账号概览：流量、做种数、下载数与魔力。
fn overview(s: &mut Session<'_>, html: &str) -> Step {
    let Some(document) = parse_html(html)? else {
        return Ok(());
    };
    let root = document.root();
    let text = root
        .strings(r#"//span[@id="user_info" or @id="user_info_no_hover"]//text()"#)?
        .join(" ");
    let upload = re!(r"(?i)上传\s*[：:]\s*([\d,.]+\s*(?:[KMGTPI](?:i?B)?|B)?)");
    let download = re!(r"(?i)下载\s*[：:]\s*([\d,.]+\s*(?:[KMGTPI](?:i?B)?|B)?)");
    if let Some(size) = upload.captures(&text).and_then(|found| size(&found[1])) {
        s.user.upload = size;
    }
    if let Some(size) = download.captures(&text).and_then(|found| size(&found[1])) {
        s.user.download = size;
    }
    s.user.ratio = Some(share_ratio(s.user.upload, s.user.download));
    let userid = s.userid();
    for link in root.select(r#"//a[contains(@href, "torrent_user.php")]"#)? {
        let target = urlsplit_raw(link.get("href").unwrap_or_default())?;
        let query = target.query.unwrap_or_default();
        let ids = query_values(&query, "uid");
        if !ids.is_empty() && ids != [userid.as_str()] {
            continue;
        }
        let label = link.string();
        let Some(count) = re!(r"[\d,]+").find(&label) else {
            continue;
        };
        let count = parse_int(count.as_str());
        match query_values(&query, "pop").as_slice() {
            [pop] if pop == "8" => {
                s.user.seeding = count;
                s.summary_seeding = Some(count);
            }
            [pop] if pop == "9" => s.user.leeching = count,
            _ => {}
        }
    }
    if let Some(link) = root
        .select(r#"//a[contains(@href, "p_bonus/bonus_hour.php")]"#)?
        .first()
        && let Some(found) = re!(r"[\d,]+(?:\.\d+)?").find(&link.string())
    {
        s.user.bonus = Some(parse_float(found.as_str()));
    }
    Ok(())
}
