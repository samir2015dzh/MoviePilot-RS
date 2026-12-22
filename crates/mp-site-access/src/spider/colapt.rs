//! 可乐（Python `spider/colapt.py`）：开放 API `view=torrents`，用 API Key 访问，自行申请站点额度。

use std::sync::LazyLock;

use mp_meta::identity::MediaType;
use mp_site::domain::extract_domain;
use mp_torrent::pyurl::{self, Netloc};
use mp_torrent::transport::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::common::{error_text, field, json_or_none, media_label, recipe, torrent};
use super::keyed::{Checked, KeyedSite, integer, integer_or_zero, media_identity, recipe_key};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteResponse;
use crate::module::SiteAccess;
use crate::protocol::{colapt_torrent_id, is_expiring_download_url};
use crate::time::rfc3339_local;
use crate::value::{py_str, text_or_empty, truthy};

pub(crate) const KEY_REQUIRED: &str =
    "请在可乐「账号设置 → API Key」新建勾选「读取」和「下载」范围的 API Key，并填入站点 API Key";
const PAGE_SIZE: i64 = 100;
pub(crate) const INTEGER: &str = "ColaPT API 整数字段无效";
const PROMOTION: &str = "ColaPT API 促销字段无效";
const ENTRY: &str = "ColaPT API 种子条目无效";
const DOWNLOAD: &str = "ColaPT API 未返回有效的本站下载地址";
const CATEGORIES: [&str; 6] = ["movie", "tv", "anime", "variety", "documentary", "other"];

static IMDB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^tt[0-9]{7,10}$").expect("正则合法"));

/// 可乐爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct ColaPt;

/// 校验响应，按错误码给出说明。
pub(crate) fn response_data<'a>(
    status: u16,
    payload: &'a Value,
    apikey: &str,
) -> Checked<&'a Map<String, Value>> {
    let envelope = payload.as_object();
    if let Some(data) = envelope.filter(|e| matches!(status, 200 | 201) && !e.contains_key("error"))
    {
        return Ok(data);
    }
    let error = envelope.and_then(|e| e.get("error"));
    let code = text_or_empty(error.and_then(|e| e.get("code")));
    let detail = text_or_empty(error.and_then(|e| e.get("message")));
    let detail = Some(mp_config::py_strip(&detail))
        .filter(|d| !d.is_empty())
        .map_or(String::new(), |d| format!("：{d}"));
    let message = match (status, code.as_str()) {
        (401, _) | (_, "authentication_required" | "invalid_credentials") => {
            "ColaPT API Key 已失效或无效".to_owned()
        }
        (_, "api_key_scope_denied") => {
            "ColaPT API Key 缺少所需范围：搜索和用户数据需「读取」，下载需「下载」".to_owned()
        }
        (_, "password_change_required") => "ColaPT 账号需先在网页端修改密码".to_owned(),
        (429, _) | (_, "rate_limited") => {
            let wait = error
                .and_then(|e| e.get("retry_after"))
                .and_then(Value::as_i64)
                .filter(|s| *s > 0)
                .map_or("请稍后重试".to_owned(), |s| format!("请 {s} 秒后重试"));
            format!("ColaPT 站点限流：{wait}")
        }
        (403, _) | (_, "permission_denied") => format!("ColaPT 账号无权进行此操作{detail}"),
        (404, _) | (_, "not_found") => "ColaPT 种子不存在或无权查看".to_owned(),
        (200 | 201, _) => "ColaPT API 响应结构无效".to_owned(),
        _ => format!("ColaPT API 请求失败，HTTP {status}{detail}"),
    };
    Err(error_text(&message, apikey))
}

/// 带时区的时间换算成宿主本地时间；没有提供时为 `null`。
pub(crate) fn local_time(access: &SiteAccess, value: Option<&Value>) -> Checked<Value> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(value) => rfc3339_local(&py_str(value), access.tz())
            .map(Value::from)
            .ok_or_else(|| "ColaPT API 时间字段无效".to_owned()),
    }
}

/// 下载、上传倍率与促销结束时间；没有促销即正常计费。
fn promotion(access: &SiteAccess, item: &Map<String, Value>) -> Checked<(f64, f64, Value)> {
    let promotion = match item.get("promotion") {
        None | Some(Value::Null) => return Ok((1.0, 1.0, Value::Null)),
        Some(Value::Object(promotion)) => promotion,
        Some(_) => return Err(PROMOTION.to_owned()),
    };
    let ratio = |name: &str| {
        let ratio = promotion
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| PROMOTION.to_owned())?;
        let num = integer(ratio.get("num"), 0, INTEGER)?;
        let den = integer(ratio.get("den"), 1, INTEGER)?;
        #[allow(clippy::cast_precision_loss)]
        Ok::<_, String>((num as f64 / den as f64, num == den))
    };
    let (download, upload) = (ratio("download")?, ratio("upload")?);
    let ends_at = if download.1 && upload.1 {
        Value::Null
    } else {
        local_time(access, promotion.get("ends_at"))?
    };
    Ok((download.0, upload.0, ends_at))
}

fn enclosure(site: &KeyedSite, id: i64) -> String {
    if site.apikey.is_empty() {
        return String::new();
    }
    let mut headers = Map::new();
    headers.insert("X-API-Key".into(), site.apikey.clone().into());
    headers.insert("Accept".into(), "application/json".into());
    if !site.context.ua.is_empty() {
        headers.insert("User-Agent".into(), site.context.ua.clone().into());
    }
    let config = json!({
        "method": "post", "cookie": false, "header": headers, "allow_redirects": false,
        "proxy": site.context.use_proxy, "protocol": "ColaPT", "result": "download_url",
        "result_base_url": site.site_url, "torrent_id": id,
    });
    recipe(
        &config,
        &format!("{}/torrents/{id}/download-links", site.api_url),
    )
}

/// 单版本分组转成种子；没有版本的作品为 `None`。
fn parse_group(
    access: &SiteAccess,
    site: &KeyedSite,
    group: &Value,
) -> Checked<Option<Map<String, Value>>> {
    let entry = || ENTRY.to_owned();
    let versions = group
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(entry)?;
    let Some(item) = versions.first() else {
        return Ok(None);
    };
    let item = item.as_object().ok_or_else(entry)?;
    let empty = Map::new();
    let media = match group.get("media") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(media)) => media,
        Some(_) => return Err(entry()),
    };
    let id = integer(item.get("id"), 1, INTEGER)?;
    let title = item
        .get("release_name")
        .and_then(Value::as_str)
        .filter(|t| !mp_config::py_strip(t).is_empty())
        .ok_or("ColaPT API 种子标题无效")?;
    let (download, upload, freedate) = promotion(access, item)?;
    let hit_and_run = match item.get("hit_and_run") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("ColaPT API H&R 字段无效".to_owned()),
    };
    let description = Some(field(item, "subtitle"))
        .filter(|v| truthy(Some(v)))
        .unwrap_or_else(|| field(media, "title"));
    let mtype = match text_or_empty(media.get("category")).as_str() {
        "movie" => Some(MediaType::Movie),
        "tv" | "variety" => Some(MediaType::Tv),
        _ => None,
    };
    let labels: Vec<Value> = item
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tag| tag.is_string())
        .cloned()
        .collect();
    let mut result = torrent([
        ("title", title.into()),
        ("description", description),
        ("enclosure", enclosure(site, id).into()),
        (
            "page_url",
            format!("{}/torrents/{id}", site.site_url).into(),
        ),
        ("pubdate", local_time(access, item.get("published_at"))?),
        ("size", integer(item.get("size_bytes"), 0, INTEGER)?.into()),
        (
            "seeders",
            integer_or_zero(item.get("seeders"), INTEGER)?.into(),
        ),
        (
            "peers",
            integer_or_zero(item.get("leechers"), INTEGER)?.into(),
        ),
        (
            "grabs",
            integer_or_zero(item.get("completions"), INTEGER)?.into(),
        ),
        ("downloadvolumefactor", download.into()),
        ("uploadvolumefactor", upload.into()),
        ("freedate", freedate),
        ("category", media_label(mtype).into()),
        ("hit_and_run", hit_and_run.into()),
        ("labels", labels.into()),
    ]);
    if let Some((source, id)) = media_identity(media, &IMDB) {
        result.insert("media_source".into(), source.into());
        result.insert("media_id".into(), id.into());
    }
    Ok(Some(result))
}

fn body(response: Option<&SiteResponse>) -> Checked<(u16, Value)> {
    let response = response.ok_or("无法连接 ColaPT API")?;
    Ok((
        response.status,
        json_or_none(response).unwrap_or(Value::Null),
    ))
}

fn parse_page(
    access: &SiteAccess,
    site: &KeyedSite,
    response: Option<&SiteResponse>,
    page: i64,
) -> Checked<AdapterSearch> {
    let (status, payload) = body(response)?;
    let data = response_data(status, &payload, &site.apikey)?;
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .ok_or("ColaPT API 种子分页结构无效")?;
    if integer(data.get("page"), 1, INTEGER)? != page {
        return Err("ColaPT API 返回了错误页码".to_owned());
    }
    let total = integer(data.get("total_pages"), 0, INTEGER)?;
    let mut torrents = Vec::new();
    for group in items {
        torrents.extend(parse_group(access, site, group)?);
    }
    Ok(AdapterSearch {
        torrents,
        raw_count: Some(items.len()),
        has_more: Some(page < total),
        ..AdapterSearch::default()
    })
}

/// 站点分类或媒体类型对应的服务端多选分类。
fn categories(mtype: Option<MediaType>, cat: Option<&str>) -> String {
    let mut selected: Vec<&str> = Vec::new();
    for part in cat.unwrap_or("").split(',').map(mp_config::py_strip) {
        if CATEGORIES.contains(&part) && !selected.contains(&part) {
            selected.push(part);
        }
    }
    if selected.is_empty() {
        selected = match mtype {
            Some(MediaType::Movie) => vec!["movie", "anime", "documentary", "other"],
            Some(MediaType::Tv) => vec!["tv", "anime", "variety", "documentary", "other"],
            _ => Vec::new(),
        };
    }
    selected.join(",")
}

fn params(arguments: &SearchArguments, page: i64) -> Vec<(String, String)> {
    let mut params: Vec<(String, String)> = [
        ("view", "torrents"),
        ("sort", "latest"),
        ("direction", "desc"),
        ("official_first", "false"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into();
    params.push(("page".into(), page.to_string()));
    params.push(("page_size".into(), PAGE_SIZE.to_string()));
    let keyword = mp_config::py_strip(arguments.keyword.as_deref().unwrap_or(""));
    if IMDB.is_match(keyword) {
        params.push(("imdb_id".into(), keyword.to_owned()));
    } else if !keyword.is_empty() {
        params.push(("q".into(), keyword.chars().take(255).collect()));
    }
    let category = categories(arguments.mtype, arguments.cat.as_deref());
    if !category.is_empty() {
        params.push(("category".into(), category));
    }
    params
}

impl ColaPt {
    fn site(access: &SiteAccess, site: &Value) -> KeyedSite {
        KeyedSite::new(access, site, "可乐", "https://www.colapt.com/")
    }
}

impl SiteAdapter for ColaPt {
    fn manages_request_throttle(&self) -> bool {
        true
    }

    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        Some(PAGE_SIZE)
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let site = Self::site(access, site);
            if site.apikey.is_empty() {
                return Ok(site.missing_key(KEY_REQUIRED));
            }
            let page = arguments.page + 1;
            let response = site
                .get(access, "/media", params(arguments, page))
                .await
                .map_err(SearchFailure::rate_limited)?;
            site.settle(access, parse_page(access, &site, response.as_ref(), page))
        })
    }

    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let site = Self::site(access, site);
            if site.apikey.is_empty() {
                return Ok((false, KEY_REQUIRED.to_owned()));
            }
            let response = site.get(access, "/me/stats", Vec::new()).await;
            let checked = response.and_then(|response| {
                let (status, payload) = body(response.as_ref())?;
                let data = response_data(status, &payload, &site.apikey)?;
                integer(data.get("user").and_then(|u| u.get("id")), 1, INTEGER)?;
                Ok((true, "连接成功".to_owned()))
            });
            Ok(site.verdict(access, checked))
        }))
    }

    fn download_url(&self, access: &SiteAccess, site: &Value, torrent_id: &str) -> Option<String> {
        let id = integer(Some(&torrent_id.into()), 1, INTEGER).ok()?;
        Some(enclosure(&Self::site(access, site), id))
    }

    fn parse_download_response(
        &self,
        status: Option<u16>,
        payload: &Value,
        params: &Map<String, Value>,
    ) -> Option<Result<String, String>> {
        Some(download_link(status, payload, params))
    }
}

/// 只接受本站、所选种子且带签名的 HTTPS 地址。
fn download_link(
    status: Option<u16>,
    payload: &Value,
    params: &Map<String, Value>,
) -> Checked<String> {
    let status = status.ok_or("无法连接 ColaPT API")?;
    let data = response_data(status, payload, &recipe_key(params))?;
    let invalid = || DOWNLOAD.to_owned();
    let url = data
        .get("download_url")
        .and_then(Value::as_str)
        .and_then(pyurl::normalize_http_url)
        .filter(|url| url.chars().count() <= 2048 && url.starts_with("https://"))
        .ok_or_else(invalid)?;
    let base = text_or_empty(params.get("result_base_url"));
    let parts = pyurl::urlsplit_raw(&url).map_err(|e| e.to_string())?;
    let netloc = Netloc(parts.netloc.as_deref().unwrap_or(""));
    if netloc.username().is_some()
        || netloc.password().is_some()
        || extract_domain(Some(&url)).ok() != extract_domain(Some(&base)).ok()
        || !is_expiring_download_url(Some(&url))
    {
        return Err(invalid());
    }
    if colapt_torrent_id(&url).unwrap_or_default() != text_or_empty(params.get("torrent_id")) {
        return Err("ColaPT API 返回的下载地址与所选种子不符".to_owned());
    }
    tracing::info!("已获取到站点临时下载地址");
    Ok(url)
}
