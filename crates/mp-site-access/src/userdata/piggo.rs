//! 猪猪（Python `piggo.py`）：资料与做种、下载列表全部读取成功后才写入结果，失败时不改用网页解析。

use std::collections::HashSet;

use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use super::SiteParser;
use super::hdarea::username;
use super::session::{Account, Session, Step};
use super::text::{parse_size, re, strip};
use crate::spider::fields::py_float;
use crate::spider::piggo::{Api, TOKEN_REQUIRED, integer};
use crate::value::{py_str, truthy};

/// 列表接口单页最多条数。
const SIZE: i64 = 100;

type Checked<T> = Result<T, String>;

/// 猪猪。
#[derive(Debug)]
pub(crate) struct Piggo;

/// 流量文本换算成字节；缺失或格式无效时报错。
fn traffic(stats: &Map<String, Value>, name: &str) -> Checked<i64> {
    let text = stats.get(name).map_or("None".to_owned(), py_str);
    let text = strip(&text);
    if !re!(r"(?i)^\d+(?:,\d{3})*(?:\.\d+)?\s*(?:[KMGTP]I?B|B)?$").is_match(text) {
        return Err("猪猪用户资料缺少有效上传或下载流量".to_owned());
    }
    Ok(parse_size(text))
}

/// 用户资料；站点不提供注册时间。
fn profile(data: &Map<String, Value>) -> Checked<Account> {
    let user = data
        .get("user")
        .and_then(Value::as_object)
        .filter(|user| truthy(user.get("id")) && truthy(user.get("username")))
        .ok_or("猪猪 API 未返回有效用户资料")?;
    if user.get("enabled") == Some(&Value::Bool(false)) {
        return Err("猪猪账号已被禁用".to_owned());
    }
    let (Some(stats), Some(level)) = (
        user.get("stats").and_then(Value::as_object),
        user.get("class").and_then(Value::as_object),
    ) else {
        return Err("猪猪用户资料缺少流量或等级信息".to_owned());
    };
    let username = username(user, "猪猪 API 未返回有效用户名")?;
    let userid = integer(user.get("id"), 1).ok_or("猪猪 API 整数字段无效")?;
    let (upload, download) = (traffic(stats, "uploaded")?, traffic(stats, "downloaded")?);
    let bonus = match stats.get("bonus") {
        None => 0.0,
        Some(bonus) => py_float(bonus).map_err(|_| "猪猪用户魔力值无效")?,
    };
    let name = level.get("name").filter(|name| name.is_string());
    let (true, Some(name)) = (bonus.is_finite() && bonus >= 0.0, name) else {
        return Err("猪猪用户魔力值或等级信息无效".to_owned());
    };
    Ok(Account {
        username,
        userid: userid.into(),
        user_level: name.clone(),
        upload,
        download,
        ratio: Some(ratio(upload, download)),
        bonus: Some(bonus),
        ..Account::default()
    })
}

/// 分享率按流量计算，四舍五入到三位小数。
fn ratio(upload: i64, download: i64) -> f64 {
    let (Ok(upload), Ok(download)) = (u128::try_from(upload), u128::try_from(download)) else {
        return 0.0;
    };
    if download == 0 {
        return 0.0;
    }
    let rounded = (upload * 2000 + download) / (download * 2);
    format!("{}.{:03}", rounded / 1000, rounded % 1000)
        .parse()
        .unwrap_or(0.0)
}

/// 一页种子列表：每条的 ID、做种人数与大小，以及总页数、总条数和单页条数。
struct TorrentPage {
    items: Vec<(i64, [i64; 2])>,
    shape: (i64, i64, i64),
}

/// 校验一页种子列表；类型、页码、条数或条目无效时为 `None`。
fn torrent_page(data: &Map<String, Value>, kind: &str, page: i64) -> Option<TorrentPage> {
    let count = |name: &str, minimum: i64| integer(data.get(name), minimum);
    if data.get("kind")? != kind {
        return None;
    }
    let (pages, total, size) = (
        count("pages", 0)?,
        count("total", 0)?,
        count("per_page", 1)?,
    );
    if size > SIZE || count("page", 1)? != page {
        return None;
    }
    let expected = (total.checked_add(size - 1)? / size).max(1);
    if pages != expected && (total, pages) != (0, 0) {
        return None;
    }
    let rows = data.get("items")?.as_array()?;
    let remaining = total - (page - 1) * size;
    if i64::try_from(rows.len()).ok()? != remaining.clamp(0, size) {
        return None;
    }
    let items = rows
        .iter()
        .map(|item| {
            let item = item.as_object()?;
            let seeders = item
                .get("seeders")
                .map_or(Some(0), |v| integer(Some(v), 0))?;
            Some((
                integer(item.get("id"), 1)?,
                [seeders, integer(item.get("size"), 0)?],
            ))
        })
        .collect::<Option<_>>()?;
    Some(TorrentPage {
        items,
        shape: (pages, total, size),
    })
}

/// 读取一类种子的全部分页；任一页无效、条目重复或总数中途变化都算失败。
async fn torrents(s: &Session<'_>, api: &Api, kind: &str) -> Checked<Vec<[i64; 2]>> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut shape = None;
    let mut number = 1;
    loop {
        let body = json!({"kind": kind, "page": number, "per_page": SIZE});
        let data = post(s, api, "me/torrents", body).await?;
        let page = torrent_page(&data, kind, number)
            .filter(|page| *shape.get_or_insert(page.shape) == page.shape)
            .filter(|page| page.items.iter().all(|(id, _)| seen.insert(*id)))
            .ok_or("猪猪用户种子分页不完整或发生变化，请稍后重试")?;
        rows.extend(page.items.iter().map(|(_, row)| *row));
        if number >= page.shape.0 {
            return Ok(rows);
        }
        number += 1;
    }
}

async fn post(s: &Session<'_>, api: &Api, path: &str, body: Value) -> Checked<Map<String, Value>> {
    api.post(s.access, path, body)
        .await
        .flatten()
        .map_err(|failure| failure.message)
}

async fn account(s: &Session<'_>) -> Checked<Account> {
    let mut api = Api::new(s.access, s.site);
    api.context.timeout = 60;
    if api.token.is_empty() {
        return Err(TOKEN_REQUIRED.to_owned());
    }
    let mut user = profile(&post(s, &api, "me", json!({})).await?)?;
    let count = |rows: &[[i64; 2]]| i64::try_from(rows.len()).unwrap_or(i64::MAX);
    let size = |rows: &[[i64; 2]]| rows.iter().map(|row| row[1]).sum();
    let seeding = torrents(s, &api, "seeding").await?;
    let leeching = torrents(s, &api, "leeching").await?;
    user.leeching = count(&leeching);
    user.leeching_size = size(&leeching);
    user.seeding = count(&seeding);
    user.seeding_size = size(&seeding);
    user.seeding_info = seeding;
    Ok(user)
}

impl SiteParser for Piggo {
    fn configure(&mut self, s: &mut Session<'_>) {
        s.allow_fallback = false;
    }

    fn site_page(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn base_info(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    fn parse<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(async move {
            match account(s).await {
                Ok(user) => s.user = user,
                Err(message) => {
                    tracing::warn!("{} 用户数据刷新失败：{message}", s.name);
                    s.user.err_msg = Some(message);
                }
            }
            Ok(())
        })
    }
}
