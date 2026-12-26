//! 通用 `NexusPHP` 页面（Python `nexus_php.py`），含猫站、朋友与葡萄的专用入口。

use std::collections::HashSet;

use mp_indexer::pyurl::{quote_plus, unquote_plus};
use mp_lxml::Node;
use mp_torrent::pyurl::{urlsplit_raw, urlunsplit};
use regex::Regex;
use serde_json::Value;

use super::super::session::{Page, ParseError, Session, Step, UnreadMessage, page};
use super::super::text::{
    capture, download_pattern, first_text, pair_rows, parse_float, parse_int, parse_size, prepare,
    ratio_pattern, re, share_ratio, squeeze, strip, upload_pattern,
};
use super::Nexus;
use crate::value::truthy;

/// 通用 `NexusPHP` 站点。
#[derive(Debug, Default)]
pub(crate) struct NexusPhp;

impl Nexus for NexusPhp {}

/// 脚本翻页的做种列表最多读多少页，防止异常页面不断给出新页号。
const MAX_AJAX_PAGES: u32 = 100;

/// 猫站的完整做种列表要求浏览器导航请求头。
const NAVIGATION_HEADERS: [(&str, &str); 5] = [
    (
        "Accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    ),
    ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8"),
    ("Sec-Fetch-Dest", "document"),
    ("Sec-Fetch-Mode", "navigate"),
    ("Sec-Fetch-Site", "same-origin"),
];

/// 有专用规则的站点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Special {
    /// 猫站
    PterClub,
    /// 朋友
    KeepFriends,
    /// 葡萄
    Putao,
    /// 北洋园
    Tjupt,
}

fn special(s: &Session<'_>) -> Option<Special> {
    let host = s.host.to_lowercase();
    match host.strip_prefix("www.").unwrap_or(&host) {
        "pterclub.net" | "pterclub.com" => Some(Special::PterClub),
        "keepfrds.com" => Some(Special::KeepFriends),
        "pt.sjtu.edu.cn" => Some(Special::Putao),
        "tjupt.org" => Some(Special::Tjupt),
        _ => None,
    }
}

/// 使用 UUID 的站点把做种接口的参数改名为 `useruuid`。
fn userid_param(userid: &str) -> &'static str {
    let uuid = re!(r"^[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$");
    if uuid.is_match(strip(userid)) {
        "useruuid"
    } else {
        "userid"
    }
}

/// 识别用户详情入口，并设置做种列表地址。
pub(super) fn site_page(s: &mut Session<'_>, html: &str) {
    let html = prepare(html);
    if let Some(found) = re!(r"userdetails\.php\?(?:id|uuid)=([0-9A-Za-z_-]+)").captures(&html) {
        s.pages.detail.url = Some(found[0].to_owned());
        s.user.userid = found[1].into();
        s.pages.seeding.url = Some(seeding_page(s));
    } else if html.contains("userdetails") {
        s.pages.detail.url = Some("userdetails".to_owned());
        s.user.userid = Value::Null;
        s.pages.seeding.url = None;
    }
}

/// 做种列表地址；没有有效用户标识时为空。
fn seeding_page(s: &mut Session<'_>) -> String {
    if !s.has_userid() {
        return String::new();
    }
    let userid = s.userid();
    match special(s) {
        Some(Special::PterClub) => {
            let headers: Vec<_> = NAVIGATION_HEADERS
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            s.pages.seeding.headers.clone_from(&headers);
            s.pages.detail.headers = headers;
            format!("getusertorrentlist.php?userid={userid}&type=seeding")
        }
        Some(Special::KeepFriends) => format!("torrents.php?option-torrents=3&userid={userid}"),
        Some(Special::Putao) => format!("viewtorrentsdetail.php?id={userid}"),
        Some(Special::Tjupt) | None => format!(
            "getusertorrentlistajax.php?{}={userid}&type=seeding",
            userid_param(&userid)
        ),
    }
}

/// 首页的未读消息数。
pub(super) fn message_unread(s: &mut Session<'_>, html: &str) -> Step {
    let Some(document) = page(html)? else {
        return Ok(());
    };
    let root = document.root();
    let mut labels = root.select(r#"//a[@href="messages.php"]/.."#)?;
    if labels.is_empty() {
        labels = root.select(r#"//a[contains(@href, "messages.php")]/.."#)?;
    }
    let Some(label) = labels.first() else {
        return Ok(());
    };
    let text = label.string();
    tracing::debug!("{} 消息原始信息 {text}", s.name);
    if let Some(count) = last_unread(&text) {
        s.user.message_unread = parse_int(count);
    } else if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
        s.user.message_unread = parse_int(&text);
    }
    Ok(())
}

/// 最后一处 `信息箱 N`、`(N` 或 `你有 N` 中的数字；括号内带冒号的（如日期）不算。
fn last_unread(text: &str) -> Option<&str> {
    let pattern = re!(r"[^Date](信息箱\s*|\(|你有\u{a0})(\d+)");
    let mut at = 0;
    let mut last = None;
    while let Some(found) = pattern.captures_at(text, at) {
        let (whole, label) = (found.get(0)?, found.get(1)?);
        let inside = text[label.end()..].split(')').next().unwrap_or_default();
        if label.as_str() == "(" && inside.contains(':') {
            at = whole.start() + text[whole.start()..].chars().next()?.len_utf8();
        } else {
            last = found.get(2).map(|m| m.as_str());
            at = whole.end();
        }
    }
    last
}

/// 首页的流量、未读消息、用户名与等级。
pub(super) fn base_info<P: Nexus + ?Sized>(p: &mut P, s: &mut Session<'_>, html: &str) -> Step {
    // 流量就在首页上，不再单独请求。
    if special(s) == Some(Special::Tjupt) {
        tjupt_traffic(s, html)?;
    } else {
        p.traffic_info(s, html)?;
    }
    s.pages.traffic.url = None;
    p.message_unread(s, html)?;
    let Some(document) = page(html)? else {
        return Ok(());
    };
    let root = document.root();
    if let Some(level) = level_marker(&root.string(), &s.user.userid)? {
        s.user.user_level = level.into();
    }
    let link = format!(
        r#"//a[contains(@href, "userdetails") and contains(@href, "{}")]"#,
        s.userid()
    );
    let first = |xpath: &str| -> Step<Option<String>> {
        Ok(root.select(xpath)?.first().map(|n| n.string()))
    };
    if let Some(name) = first(&format!("{link}//b//text()"))? {
        s.user.username = name.into();
        return Ok(());
    }
    if let Some(name) = first(&format!("{link}//text()"))? {
        s.user.username = name.into();
    }
    if let Some(name) = first(r#"//a[contains(@href, "userdetails")]//strong//text()"#)? {
        s.user.username = name.into();
    }
    Ok(())
}

/// 北洋园账号栏里的上传量、魔力值、等级与活动数；这个站不统计下载量与分享率。
fn tjupt_traffic(s: &mut Session<'_>, html: &str) -> Step {
    let Some(document) = page(html)? else {
        return Ok(());
    };
    let blocks = document.root().select(r#"//*[@id="info_block"]"#)?;
    let Some(block) = blocks.first() else {
        return Ok(());
    };
    let text = block.strings(".//text()")?.join(" ");
    if let Some(size) = capture(re!(r"(?i)上传量\s*[:：]\s*([\d,.]+\s*[KMGTPI]?i?B)"), &text) {
        s.user.upload = parse_size(&size);
    }
    s.user.download = 0;
    s.user.ratio = Some(0.0);
    let links = block.strings(r#".//a[contains(@href,"bonus.php?show=log")]/text()"#)?;
    if let Some(bonus) = links.first() {
        s.user.bonus = Some(parse_float(strip(bonus)));
    }
    if let Some(level) = block
        .select(r#".//a[contains(@href,"classes.php")]"#)?
        .first()
    {
        s.user.user_level = strip(&level.string()).into();
    }
    let count = |class: &str| -> Step<Option<i64>> {
        let xpath = format!(r#".//img[@class="{class}"]/following-sibling::text()[1]"#);
        Ok(block
            .strings(&xpath)?
            .first()
            .and_then(|text| capture(re!(r"^\s*([\d,]+)"), text))
            .map(|count| parse_int(&count)))
    };
    if let Some(seeding) = count("arrowup")? {
        s.user.seeding = seeding;
    }
    if let Some(leeching) = count("arrowdown")? {
        s.user.leeching = leeching;
    }
    Ok(())
}

/// 流量、分享率、下载数与魔力值。
pub(super) fn traffic_info(s: &mut Session<'_>, html: &str) -> Step {
    let html = prepare(html);
    let document = super::super::session::html(&html)?;
    let root = document.as_ref().map(mp_lxml::Document::root);
    let metrics = match root {
        Some(root) => traffic_metrics(root)?,
        None => Vec::new(),
    };
    let pick = |label: &str, pattern: &Regex| {
        metrics
            .iter()
            .rfind(|(name, value)| name == label && !value.is_empty())
            .map(|(_, value)| value.clone())
            .or_else(|| capture(pattern, &html))
            .unwrap_or_default()
    };
    s.user.upload = parse_size(&pick("上传量", upload_pattern()));
    s.user.download = parse_size(&pick("下载量", download_pattern()));
    let ratio = pick("分享率", ratio_pattern());
    s.user.ratio = Some(if ratio.is_empty() {
        share_ratio(s.user.upload, s.user.download)
    } else {
        parse_float(&ratio)
    });
    s.user.leeching = re!(r"(Torrents leeching|下载中)\D+(\d+)[\s\S]+<")
        .captures(&html)
        .map_or(0, |c| parse_int(&c[2]));
    s.user.bonus = Some(match root {
        Some(root) => bonus(root, &html)?,
        None => bonus_text(&html),
    });
    Ok(())
}

/// 修道院概览中的流量指标；字段名下的中文副标题不影响识别。
fn traffic_metrics(root: Node<'_>) -> Step<Vec<(String, String)>> {
    let mut metrics = Vec::new();
    if root.child_count() == 0 {
        return Ok(metrics);
    }
    for metric in root.select(
        r#"//dl[contains(concat(" ", normalize-space(@class), " "), " cultivation-metrics ")]/div[dt and dd]"#,
    )? {
        let label = metric
            .select("dt/text()[1]")?
            .first()
            .map(|n| squeeze(&n.string()))
            .unwrap_or_default();
        let value = metric
            .select("dd")?
            .first()
            .map(|n| squeeze(&n.string()))
            .unwrap_or_default();
        metrics.push((label, value));
    }
    Ok(metrics)
}

/// 金币、银币和铜币统一换算为铜币；没有非零值时为 `None`。
fn ucoin(root: Node<'_>) -> Step<Option<f64>> {
    if root.child_count() == 0 {
        return Ok(None);
    }
    let mut total = 0.0;
    let mut found = false;
    for (kind, weight) in [("gold", 10_000.0), ("silver", 100.0), ("copper", 1.0)] {
        let amount = root
            .select(&format!(
                r#"//span[@class = "ucoin-symbol ucoin-{kind}"]//text()"#
            ))?
            .last()
            .map_or(0.0, |n| parse_float(&n.string()));
        found |= amount != 0.0;
        total += amount * weight;
    }
    Ok(found.then_some(total))
}

/// 魔力值。
fn bonus(root: Node<'_>, html: &str) -> Step<f64> {
    if let Some(coins) = ucoin(root)? {
        return Ok(coins);
    }
    let links = root.select(r#"//a[contains(@href,"mybonus")]"#)?;
    for link in &links {
        // 数值直接写在链接文本中
        for text in link.select("text()")? {
            if let Some(value) = capture(re!(r"([\d,.]+)"), &text.string()) {
                return Ok(parse_float(&value));
            }
        }
        // 数值嵌在链接内部的元素中（憨憨）
        let inner = link.string();
        if let Some(value) = capture(
            re!(r"^[\s\[(（【]*([\d][\d,.]*)[\s\])）】]*$"),
            strip(&inner),
        ) {
            return Ok(parse_float(&value));
        }
        // 链接文本只有「使用&说明」，数值紧跟在链接之后
        if let Some(value) = link
            .tail()
            .and_then(|tail| capture(re!(r"[：:]\s*([\d,.]+)"), tail))
        {
            return Ok(parse_float(&value));
        }
    }
    // 链接附近的紧凑容器；大段文本里的数字不可信
    for link in &links {
        for container in link.select(r#"ancestor::*[position() <= 4][contains(., "魔力值")]"#)? {
            let text = container.string();
            if text.chars().count() > 200 {
                continue;
            }
            if let Some(value) = capture(re!(r"(?s)魔力值.*?[：:]\s*([\d,.]+)"), &text) {
                return Ok(parse_float(&value));
            }
        }
    }
    Ok(bonus_text(html))
}

/// 从网页源码里匹配魔力值。
fn bonus_text(html: &str) -> f64 {
    capture(
        re!(r#"mybonus.[\[\]:：<>/a-zA-Z_\-="'\s#;.(使用魔力值豆]+\s*([\d,.]+)[<()&\s]"#),
        html,
    )
    .or_else(|| {
        capture(
            re!(r#"(?s)(?:魔力值|\])[\[\]:：<>/a-zA-Z_\-="'\s#;]+\s*([\d,.]+|"[\d,.]+")[<>()&\s]"#),
            html,
        )
    })
    .map_or(0.0, |value| parse_float(value.trim_matches('"')))
}

/// 读取做种列表。优先使用完整列表，列表为空或不完整时用详情页的统计；站点给出的汇总值优先于两者。
pub(super) async fn seeding_pages<P: Nexus>(p: &mut P, s: &mut Session<'_>) -> Step {
    let seeding = std::mem::take(&mut s.user.seeding);
    let size = std::mem::take(&mut s.user.seeding_size);
    let info = std::mem::take(&mut s.user.seeding_info);
    super::super::read_seeding(p, s).await?;
    if (s.user.seeding == 0 || s.user.seeding_size == 0) && (seeding != 0 || size != 0) {
        s.user.seeding = seeding;
        s.user.seeding_size = size;
        if !info.is_empty() {
            s.user.seeding_info = info;
        }
    }
    if let Some(seeding) = s.summary_seeding {
        s.user.seeding = seeding;
    }
    if let Some(size) = s.summary_seeding_size {
        s.user.seeding_size = size;
    }
    Ok(())
}

/// 已知定制站点的明确汇总。
fn seeding_summary(s: &mut Session<'_>, root: Node<'_>) -> Step {
    let Some(special) = special(s).filter(|site| *site != Special::Tjupt) else {
        return Ok(());
    };
    let text = root
        .strings("//text()[not(ancestor::script) and not(ancestor::style)]")?
        .join(" ");
    let mut count = capture(re!(r"当前做种\s*[:：]?\s*([\d,]+)"), &text);
    if count.is_none() && special == Special::PterClub {
        count = capture(re!(r"正在做种的种子\s*[（(]\s*共\s*([\d,]+)\s*个"), &text);
    }
    if let Some(count) = count {
        s.user.seeding = parse_int(&count);
        s.summary_seeding = Some(s.user.seeding);
    }
    if let Some(size) = capture(
        re!(r"(?i)做种大小\s*[:：]?\s*([\d,.]+\s*[KMGTPI]i?B)"),
        &text,
    ) {
        s.user.seeding_size = parse_size(&size);
        s.summary_seeding_size = Some(s.user.seeding_size);
    }
    Ok(())
}

/// 一页做种列表。
pub(super) fn seeding_info(
    s: &mut Session<'_>,
    html: &str,
    multi_page: bool,
) -> Step<Option<String>> {
    if html.is_empty() {
        tracing::warn!("{} 做种接口未返回内容，请检查站点接口和访问权限", s.name);
        return Ok(None);
    }
    let Some(document) = page(&html.replace(r"\/", "/"))? else {
        return Ok(None);
    };
    let root = document.root();
    seeding_summary(s, root)?;
    let site = special(s);
    if site == Some(Special::Putao) {
        if s.summary_seeding.is_none() {
            tracing::warn!(
                "{} 做种汇总为空或无法解析，请检查站点接口和访问权限",
                s.name
            );
        }
        return Ok(None);
    }
    let ajax_next = ajax_next_page(s, root, multi_page)?;
    if ajax_next.is_some() || s.ajax_page != 0 {
        return ajax_rows(s, root, site, ajax_next);
    }
    // 列表另有完整页面时改用完整页面
    if !multi_page
        && let Some(link) = first_text(
            root,
            r#"//a[contains(@href,"torrents.php") and contains(@href,"seeding")]/@href"#,
        )?
        .filter(|link| !link.is_empty() && is_page_link(link))
    {
        s.pages.seeding.url = Some(link.clone());
        return Ok(Some(link));
    }
    let rows = if site == Some(Special::PterClub) {
        let mut rows = Vec::new();
        for row in root.select(concat!(
            r#"//*[@id="outer"]/table/tbody/tr | //*[@id="outer"]/table/tr"#,
            r#"|//table[contains(concat(" ", normalize-space(@class), " "), " torrents ")]/tbody/tr"#,
            r#"|//table[contains(concat(" ", normalize-space(@class), " "), " torrents ")]/tr"#,
        ))? {
            let columns = row.select("./td | ./th")?;
            if columns.len() >= 5 && !columns[1].select(".//a")?.is_empty() {
                rows.extend(seeding_row(&columns));
            }
        }
        rows
    } else {
        table_rows(root, site)?
    };
    if rows.is_empty() && !multi_page && s.summary_seeding.is_none() {
        tracing::warn!(
            "{} 做种列表为空或无法解析，请检查站点接口和访问权限",
            s.name
        );
    }
    s.add_seeding(rows);
    next_page(s, root)
}

/// 第 4、5 列为体积与做种人数的数据行；体积无效的是表头。
fn seeding_row(columns: &[Node<'_>]) -> Option<[i64; 2]> {
    let size = parse_size(strip(&columns[3].string()));
    (size != 0).then(|| [parse_int(&columns[4].string()), size])
}

/// 通用做种表格。
fn table_rows(root: Node<'_>, site: Option<Special>) -> Step<Vec<[i64; 2]>> {
    let (size_column, seeders_column) = seeding_columns(root, site)?;
    let table = seeding_table(root)?;
    let cell = |index: usize| format!("{table}//tr[position()>1]/td[{index}]");
    let sizes = root.select(&cell(size_column))?;
    let mut seeders = root.select(&format!("{}/b/a/text()", cell(seeders_column)))?;
    if seeders.is_empty() {
        seeders = root.select(&format!("{}//text()", cell(seeders_column)))?;
    }
    pair_rows(&sizes, &seeders)
}

/// 体积与做种人数所在的列。
fn seeding_columns(root: Node<'_>, site: Option<Special>) -> Step<(usize, usize)> {
    if site == Some(Special::KeepFriends) {
        // 朋友没有列标记，第四列为做种时长
        return Ok((5, 6));
    }
    Ok((
        column(root, "size", "大小")?.unwrap_or(3),
        column(root, "seeders", "在做种")?.unwrap_or(4),
    ))
}

/// 有种子表时只看种子表，避免解析页面其他表格。
fn seeding_table(root: Node<'_>) -> Step<&'static str> {
    let table = r#"//table[@class="torrents"]"#;
    Ok(if root.select(table)?.is_empty() {
        ""
    } else {
        table
    })
}

/// 能直接请求的链接；`javascript:` 等脚本不是地址。
fn is_page_link(link: &str) -> bool {
    urlsplit_raw(strip(link)).is_ok_and(|split| {
        matches!(
            split.scheme.as_deref().unwrap_or_default(),
            "" | "http" | "https"
        )
    })
}

/// 用脚本翻页的做种列表的下一页。只认当前账号的连续页号，地址由固定接口拼出，不运行脚本，也不看按钮文字。
fn ajax_next_page(s: &mut Session<'_>, root: Node<'_>, multi_page: bool) -> Step<Option<String>> {
    if !multi_page {
        s.ajax_page = 0;
        s.ajax_torrents.clear();
    } else if s.ajax_page == 0 {
        return Ok(None);
    }
    let userid = s.userid();
    let endpoint = format!("getusertorrentlistajax.php?userid={userid}&type=seeding");
    if s.pages.seeding.url.as_deref() != Some(endpoint.as_str())
        || !s.pages.seeding.params.is_empty()
    {
        return Ok(None);
    }
    let action = re!(concat!(
        r#"^(?i:javascript):\s*(?:document\.getElementById\(\s*(?:'ka1'|"ka1")\s*\)\.innerHTML\s*=\s*(?:''|"")\s*;\s*)?"#,
        r#"getusertorrentlistajax\(\s*([0-9]+)\s*,\s*(?:'seeding'|"seeding")\s*,\s*"#,
        r#"(?:'ka1'|"ka1")\s*,\s*([0-9]+)\s*\)\s*;?$"#,
    ));
    let page = s.ajax_page + 1;
    let found = root
        .strings(r#"//a[contains(@href,"getusertorrentlistajax(")]/@href"#)?
        .iter()
        .filter_map(|link| action.captures(strip(link)))
        .any(|c| c[1] == userid && c[2] == page.to_string());
    if !found {
        return Ok(None);
    }
    if page > MAX_AJAX_PAGES {
        tracing::warn!("{} 做种列表达到翻页上限，统计可能不完整", s.name);
        return Ok(None);
    }
    Ok(Some(format!("{endpoint}&page={page}")))
}

/// 统计脚本翻页列表的一页：同一种子只算一次，没有详情链接的各算各的。没有新内容时停止翻页。
fn ajax_rows(
    s: &mut Session<'_>,
    root: Node<'_>,
    special: Option<Special>,
    next: Option<String>,
) -> Step<Option<String>> {
    let (size_column, seeders_column) = seeding_columns(root, special)?;
    let details = re!(r"^/?details\.php\?id=([1-9][0-9]*)(?:[&#]|$)");
    let mut valid = false;
    let mut rows = Vec::new();
    for row in root.select(&format!("{}//tr[position()>1]", seeding_table(root)?))? {
        let cell = |index: usize| -> Step<String> {
            Ok(row
                .select(&format!("./td[{index}]"))?
                .first()
                .map(|cell| cell.string())
                .unwrap_or_default())
        };
        let size = parse_size(strip(&cell(size_column)?));
        if size == 0 {
            continue;
        }
        valid = true;
        let links = row.strings(".//a/@href")?;
        let ids: HashSet<&str> = links
            .iter()
            .filter_map(|link| details.captures(link))
            .filter_map(|c| c.get(1).map(|id| id.as_str()))
            .collect();
        if let (1, Some(id)) = (ids.len(), ids.iter().next())
            && !s.ajax_torrents.insert((*id).to_owned())
        {
            continue;
        }
        rows.push([parse_int(strip(&cell(seeders_column)?)), size]);
    }
    // 有些站点不带页号时与第一页相同，但第一页才给出第二页的入口
    let repeated = s.ajax_page > 1 && rows.is_empty();
    s.add_seeding(rows);
    if !valid || repeated {
        tracing::warn!("{} 做种列表为空或重复，停止翻页，统计可能不完整", s.name);
        return Ok(None);
    }
    if next.is_some() {
        s.ajax_page += 1;
    }
    Ok(next)
}

/// 表头中某一列的序号；没有标记时为 `None`。
fn column(root: Node<'_>, icon: &str, title: &str) -> Step<Option<usize>> {
    let head = format!(
        r#"//tr[position()=1]/td[(img[@class="{icon}"] and img[@alt="{icon}"]) or (text() = "{title}") or (a/img[@class="{icon}" and @alt="{icon}"])]"#
    );
    if root.select(&head)?.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        root.select(&format!("{head}/preceding-sibling::td"))?.len() + 1,
    ))
}

/// 下一页地址，补齐用户标识；无法补齐时停止翻页。
fn next_page(s: &Session<'_>, root: Node<'_>) -> Step<Option<String>> {
    let links = root.strings(
        r#"//a[contains(.//text(), "下一页") or contains(.//text(), "下一頁") or contains(.//text(), ">")]/@href"#,
    )?;
    // 种子详情链接的文字里也可能有大于号
    let Some(link) = links
        .iter()
        .rev()
        .map(|link| strip(link))
        .find(|link| !link.starts_with("details.php") && is_page_link(link))
        .filter(|link| !link.is_empty())
    else {
        return Ok(None);
    };
    let split = urlsplit_raw(link)?;
    let mut query: Vec<(String, String)> = Vec::new();
    for pair in split.query.as_deref().unwrap_or_default().split('&') {
        let Some((name, value)) = pair.split_once('=').or(Some((pair, ""))) else {
            continue;
        };
        if pair.is_empty() {
            continue;
        }
        let (name, value) = (unquote_plus(name), unquote_plus(value));
        match query.iter_mut().find(|(k, _)| *k == name) {
            Some((_, old)) => *old = value,
            None => query.push((name, value)),
        }
    }
    let has_user = query
        .iter()
        .any(|(k, v)| matches!(k.as_str(), "userid" | "useruuid") && !v.is_empty());
    if has_user {
        return Ok(Some(link.to_owned()));
    }
    if !truthy(Some(&s.user.userid)) {
        return Ok(None);
    }
    let userid = s.userid();
    let param = userid_param(&userid);
    match query.iter_mut().find(|(k, _)| k == param) {
        Some((_, old)) => *old = userid,
        None => query.push((param.to_owned(), userid)),
    }
    if !query.iter().any(|(k, _)| k == "type") {
        query.push(("type".to_owned(), "seeding".to_owned()));
    }
    let query = query
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&");
    Ok(Some(urlunsplit(
        split.scheme.as_deref(),
        split.netloc.as_deref().filter(|v| !v.is_empty()),
        &split.path,
        Some(&query),
        split.fragment.as_deref().filter(|v| !v.is_empty()),
    )))
}

/// 用户详情：等级、加入日期、流量补读与做种统计。
pub(super) fn detail_info<P: Nexus + ?Sized>(p: &mut P, s: &mut Session<'_>, html: &str) -> Step {
    let Some(document) = page(html)? else {
        return Ok(());
    };
    let root = document.root();
    seeding_summary(s, root)?;
    p.user_level(s, root)?;
    fill_traffic(s, root)?;
    if let Some(text) = root
        .select(concat!(
            r#"//tr/td[text()="加入日期" or text()="注册日期" or *[text()="加入日期"]]/following-sibling::td[1]//text()"#,
            r#"|//div/b[text()="加入日期"]/../text()"#,
            r#"|//*[@id="outer"]/table/tr/td/div/div[1]/div[2]/div[3]/span[1]/span/@title"#,
        ))?
        .first()
    {
        let text = text.string();
        s.user.join_at = s.datetime(strip(text.split(" (").next().unwrap_or_default()));
    }
    detail_seeding(s, root)?;
    seeding_entry(s, root)
}

/// 详情页的做种表格与统计文字，只补齐还没有的数据。
fn detail_seeding(s: &mut Session<'_>, root: Node<'_>) -> Step {
    let mut rows = Vec::new();
    for table in root.select(
        r#"//tr/td[normalize-space(.)="当前上传" or normalize-space(.)="当前做种"]/following-sibling::td[1]//table"#,
    )? {
        for row in table.select("./tr | ./tbody/tr")? {
            let columns = row.select("./td | ./th")?;
            if columns.len() >= 5 {
                rows.extend(seeding_row(&columns));
            }
        }
    }
    let mut count = i64::try_from(rows.len()).unwrap_or(i64::MAX);
    let mut size = rows.iter().map(|row| row[1]).sum::<i64>();
    let fill = |s: &mut Session<'_>, count: i64, size: i64| {
        if s.user.seeding_size == 0 {
            s.user.seeding_size = size;
        }
        if s.user.seeding == 0 {
            s.user.seeding = count;
        }
    };
    fill(s, count, size);
    if s.user.seeding_info.is_empty() {
        s.user.seeding_info = rows;
    }
    if let Some(text) = root
        .select(r#"//tr/td[text()="做种统计"]/following-sibling::td[1]//text()"#)?
        .first()
    {
        let text = text.string();
        count = capture(re!(r"总做种数:\s+(\d+)"), &text).map_or(0, |v| parse_int(&v));
        size = capture(re!(r"(?i)总做种体积:\s+([\d,.\s]+[KMGTPI]*B)"), &text)
            .map_or(0, |v| parse_size(&v));
    }
    fill(s, count, size);
    Ok(())
}

/// 从页面入口或脚本参数补齐做种列表地址与用户标识。
fn seeding_entry(s: &mut Session<'_>, root: Node<'_>) -> Step {
    if let Some(link) = first_text(
        root,
        r#"//a[contains(@href,"getusertorrentlist.php") and contains(@href,"seeding")]/@href"#,
    )? {
        s.pages.seeding.url = Some(link);
    }
    let Some(script) = first_text(
        root,
        r#"//a[contains(@href, "javascript: getusertorrentlistajax") and contains(@href,"seeding")]/@href"#,
    )?
    else {
        return Ok(());
    };
    let csrf = first_text(root, r#"//meta[@name="x-csrf"]/@content"#)?;
    if s.pages.seeding.target().is_none() {
        if let Some(userid) = capture(
            re!(r"javascript:\s*getusertorrentlistajax\(\s*'([^']+)'"),
            &script,
        ) {
            s.user.userid = userid.into();
            s.pages.seeding.url = Some(seeding_page(s));
        }
    } else if let Some(csrf) = csrf.filter(|csrf| !csrf.is_empty()) {
        s.pages.seeding = Page {
            url: Some("ajax_getusertorrentlist.php".to_owned()),
            params: vec![
                ("userid".to_owned(), s.user.userid.clone()),
                ("type".to_owned(), "seeding".into()),
                ("csrf".to_owned(), csrf.into()),
            ],
            headers: std::mem::take(&mut s.pages.seeding.headers),
            post: false,
        };
    }
    Ok(())
}

/// `[UID=1][(组名)等级]` 形式的等级（PTT-NP）。
fn level_marker(text: &str, userid: &Value) -> Step<Option<String>> {
    let userid = if truthy(Some(userid)) {
        regex::escape(&crate::value::py_str(userid))
    } else {
        r"\d+".to_owned()
    };
    let pattern = Regex::new(&format!(
        r"(?i)\[\s*UID\s*=\s*{userid}\s*\]\s*\[\s*\([^)\]]+\)\s*([^\]]+?)\s*\]"
    ))
    .map_err(|_| ParseError::structure())?;
    Ok(pattern.captures(text).map(|c| strip(&c[1]).to_owned()))
}

/// 去掉括号组名后的等级；只有组名时保留原文，`keep` 时保留之前的等级。
pub(super) fn set_level(s: &mut Session<'_>, text: &str, keep: bool) {
    let text = strip(text);
    let level = re!(r"^\([^)]*\)\s*").replace(text, "");
    if !level.is_empty() {
        s.user.user_level = level.into_owned().into();
    } else if !keep {
        s.user.user_level = text.into();
    }
}

/// 详情页的用户等级。
pub(super) fn user_level(s: &mut Session<'_>, root: Node<'_>) -> Step {
    for xpath in [
        // 图片等级取标题
        r#"//tr/td[text()="等級" or text()="等级" or *[text()="等级"]]/following-sibling::td[1]/img[1]/@title"#,
        concat!(
            r#"//tr/td[text()="等級" or text()="等级"]/following-sibling::td[1 and not(img)]"#,
            r#"|//tr/td[text()="等級" or text()="等级"]/following-sibling::td[1 and img[not(@title)]]"#,
        ),
        r#"//tr/td[text()="等級" or text()="等级"]/following-sibling::td[1]"#,
    ] {
        if let Some(level) = root.select(xpath)?.first() {
            set_level(s, &level.string(), false);
            return Ok(());
        }
    }
    if !truthy(Some(&s.user.user_level)) {
        for text in root.strings(r#"//a[contains(@href, "userdetails")]/text()"#)? {
            if let Some(level) = capture(re!(r"\[(.*)\]"), &text) {
                set_level(s, &level, false);
                break;
            }
        }
    }
    if let Some(level) = level_marker(&root.string(), &s.user.userid)? {
        s.user.user_level = level.into();
    }
    Ok(())
}

/// 未读消息地址与下一页。
pub(super) fn unread_links(html: &str, links: &mut Vec<String>) -> Step<Option<String>> {
    let Some(document) = page(html)? else {
        return Ok(None);
    };
    let root = document.root();
    links.extend(root.strings(
        r#"//tr[not(./td/img[@alt="Read"])]/td/a[contains(@href, "viewmessage")]/@href"#,
    )?);
    Ok(root
        .select(r#"//a[contains(.//text(), "下一页") or contains(.//text(), "下一頁")]/@href"#)?
        .last()
        .map(|n| strip(&n.string()).to_owned()))
}

/// 单条消息。
pub(super) fn message_content(html: &str) -> Step<UnreadMessage> {
    let Some(document) = page(html)? else {
        return Ok(UnreadMessage::default());
    };
    let root = document.root();
    Ok(UnreadMessage {
        head: root
            .select(r#"//h1/text()|//div[@class="layui-card-header"]/span[1]/text()"#)?
            .last()
            .map(|n| strip(&n.string()).to_owned()),
        date: first_text(
            root,
            r#"//h1/following-sibling::table[.//tr/td[@class="colhead"]]//tr[2]/td[2]|//div[@class="layui-card-header"]/span[2]/span[2]"#,
        )?,
        content: first_text(
            root,
            r#"//h1/following-sibling::table[.//tr/td[@class="colhead"]]//tr[3]/td|//div[contains(@class,"layui-card-body")]"#,
        )?,
        source: None,
    })
}

/// 用详情表格补齐为零的流量、分享率与魔力值。
fn fill_traffic(s: &mut Session<'_>, root: Node<'_>) -> Step {
    let cells: Vec<(String, Node<'_>)> = root
        .select("//tr/td[not(.//td)]")?
        .into_iter()
        .map(|cell| (squeeze(&cell.string()), cell))
        .collect();
    if s.user.upload == 0
        && let Some(value) = table_value(&cells, re!(r"^上[传傳]量?\s*[:：]?\s*(.*)$"))?
    {
        s.user.upload = parse_size(&value);
    }
    if s.user.download == 0
        && let Some(value) = table_value(&cells, re!(r"^下[载載]量?\s*[:：]?\s*(.*)$"))?
    {
        s.user.download = parse_size(&value);
    }
    if s.user.ratio.is_none_or(|ratio| ratio == 0.0) {
        let value = table_value(&cells, re!(r"^分享率\s*[:：]?\s*(.*)$"))?;
        s.user.ratio = Some(value.map_or_else(
            || share_ratio(s.user.upload, s.user.download),
            |value| parse_float(&value),
        ));
    }
    if s.user.bonus.is_none_or(|bonus| bonus == 0.0)
        && let Some(value) = first_text(
            root,
            r#"//tr/td[text()="魔力值" or text()="猫粮"]/following-sibling::td[1]/text()"#,
        )?
    {
        s.user.bonus = Some(parse_float(&value));
    }
    Ok(())
}

/// 按字段名读取表格数值，支持同格与相邻列两种布局。
fn table_value(cells: &[(String, Node<'_>)], field: &Regex) -> Step<Option<String>> {
    for (text, cell) in cells {
        let Some(found) = field.captures(text) else {
            continue;
        };
        let mut value = strip(&found[1]).to_owned();
        if value.is_empty() {
            value = cell
                .select("following-sibling::td[1]")?
                .first()
                .map(|n| squeeze(&n.string()))
                .unwrap_or_default();
        }
        if let Some(found) =
            re!(r"(?i)^([\d,.]+(?:\s*[KMGTPI]i?B)?)(?:\s*[（(].*)?$").captures(&value)
        {
            return Ok(Some(found[1].to_owned()));
        }
    }
    Ok(None)
}
