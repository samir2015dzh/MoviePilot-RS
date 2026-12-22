//! 高清视界（Python `spider/hdarea.py`）：REST API，用 API Key 访问，自行申请站点额度。

use std::sync::LazyLock;

use mp_indexer::pyurl::quote_plus;
use mp_meta::identity::MediaType;
use mp_torrent::pyurl::{self, Netloc, urljoin};
use mp_torrent::transport::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::common::{
    INVALID_STRUCTURE, error_text, field, json_or_none, media_label, recipe, torrent,
};
use super::keyed::{Checked, KeyedSite, integer, media_identity, recipe_key};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteResponse;
use crate::module::SiteAccess;
use crate::time::{normalize_datetime, now};
use crate::value::{py_str, text_or_empty, truthy};

pub(crate) const KEY_REQUIRED: &str =
    "请在高清视界「控制面板 → 安全设定」获取 API Key，并填入站点 API Key";
const PAGE_SIZE: i64 = 100;
pub(crate) const INTEGER: &str = "HDArea API 整数字段无效";

static IMDB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^tt[0-9]+$").expect("正则合法"));

/// 高清视界爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct HdArea;

/// 校验响应信封：HTTP、`success` 与业务码必须同时成功。
pub(crate) fn response_data<'a>(
    status: u16,
    payload: &'a Value,
    apikey: &str,
) -> Checked<&'a Map<String, Value>> {
    let detail = text_or_empty(payload.get("message"));
    let detail = mp_config::py_strip(&detail);
    let code = payload.get("code").map_or("None".to_owned(), py_str);
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!("：{detail}")
    };
    let or = |default: &str| if detail.is_empty() { default } else { detail }.to_owned();
    let message = if status == 401 || code == "401" {
        "HDArea API Key 已过期或无效".to_owned()
    } else if status == 403 || code == "403" {
        format!("HDArea API Key 权限不足或 IP 不在白名单{suffix}")
    } else if status == 429 || code == "429" {
        format!("HDArea 站点限流：{}", or("HTTP 429，请稍后重试"))
    } else if status != 200 {
        format!("HDArea API 请求失败，HTTP {status}{suffix}")
    } else if payload.get("success") != Some(&Value::Bool(true)) || code != "0" {
        format!("HDArea API 请求失败：{}", or("响应结构或业务状态无效"))
    } else if let Some(data) = payload.get("data").and_then(Value::as_object) {
        return Ok(data);
    } else {
        "HDArea API 响应缺少有效 data".to_owned()
    };
    Err(error_text(&message, apikey))
}

/// 促销倍率；缺失为 `None`。
fn factor(value: Option<&Value>) -> Checked<Option<f64>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        value => number(value).map(Some),
    }
}

/// 分享率、魔力与倍率：非负的有限数值或其文本。
pub(crate) fn number(value: Option<&Value>) -> Checked<f64> {
    let number = match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => mp_config::py_strip(s).parse().ok(),
        _ => None,
    };
    number
        .filter(|n: &f64| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| "HDArea API 数值字段无效".to_owned())
}

fn enclosure(site: &KeyedSite, id: i64) -> String {
    if site.apikey.is_empty() {
        return String::new();
    }
    let mut headers = Map::new();
    headers.insert("X-API-Key".into(), site.apikey.clone().into());
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("Content-Type".into(), "application/json".into());
    if !site.context.ua.is_empty() {
        headers.insert("User-Agent".into(), site.context.ua.clone().into());
    }
    let config = json!({
        "method": "post", "cookie": false, "header": headers, "json": {"id": id},
        "allow_redirects": false, "proxy": site.context.use_proxy, "protocol": "HDArea",
        "result": "data.download_url", "result_base_url": site.site_url,
    });
    recipe(&config, &format!("{}/torrents/genDlToken", site.api_url))
}

/// 站点配置里某类媒体的分类 ID。
fn categories(site: &Value, mtype: MediaType) -> Vec<String> {
    let key = if mtype == MediaType::Movie {
        "movie"
    } else {
        "tv"
    };
    site.get("category")
        .and_then(|c| c.get(key))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("id").map(py_str))
        .collect()
}

fn parse_item(
    access: &SiteAccess,
    config: &Value,
    site: &KeyedSite,
    item: &Map<String, Value>,
) -> Checked<Map<String, Value>> {
    let id = integer(item.get("id"), 1, INTEGER)?;
    let title = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|t| !mp_config::py_strip(t).is_empty())
        .ok_or("HDArea API 种子标题无效")?;
    let download = factor(item.get("download_volume_factor"))?;
    let upload = factor(item.get("upload_volume_factor"))?;
    #[allow(clippy::float_cmp)]
    let promoted = [download, upload].iter().flatten().any(|f| *f != 1.0);
    let category = item.get("category_id").map_or("None".to_owned(), py_str);
    let belongs = |mtype| categories(config, mtype).contains(&category);
    let mtype = match (belongs(MediaType::Movie), belongs(MediaType::Tv)) {
        (true, false) => Some(MediaType::Movie),
        (false, true) => Some(MediaType::Tv),
        _ => None,
    };
    let detail = match item.get("detail_url").filter(|v| truthy(Some(v))) {
        None => format!("details.php?id={id}"),
        Some(Value::String(url)) => url.clone(),
        Some(_) => return Err(INVALID_STRUCTURE.to_owned()),
    };
    let page_url = urljoin(&format!("{}/", site.site_url), &detail).map_err(|e| e.to_string())?;
    let (now, tz) = (now(access.tz()), access.tz());
    let count = |name: &str| match item.get(name) {
        None => Ok(0),
        value => integer(value, 0, INTEGER),
    };
    let factor = |f: Option<f64>| f.map_or(Value::Null, Value::from);
    let mut result = torrent([
        ("title", title.into()),
        ("description", field(item, "small_descr")),
        ("enclosure", enclosure(site, id).into()),
        ("page_url", page_url.into()),
        ("pubdate", normalize_datetime(item.get("added"), now, tz)),
        ("size", integer(item.get("size"), 0, INTEGER)?.into()),
        ("seeders", count("seeders")?.into()),
        ("peers", count("leechers")?.into()),
        ("grabs", count("times_completed")?.into()),
        ("downloadvolumefactor", factor(download)),
        ("uploadvolumefactor", factor(upload)),
        (
            "freedate",
            if promoted {
                normalize_datetime(item.get("promotion_until"), now, tz)
            } else {
                Value::Null
            },
        ),
        ("category", media_label(mtype).into()),
        (
            "labels",
            Some(field(item, "tags"))
                .filter(|v| truthy(Some(v)))
                .unwrap_or_else(|| json!([])),
        ),
    ]);
    if let Some((source, id)) = media_identity(item, &IMDB) {
        result.insert("media_source".into(), source.into());
        result.insert("media_id".into(), id.into());
    }
    Ok(result)
}

fn body(response: Option<&SiteResponse>) -> Checked<(u16, Value)> {
    let response = response.ok_or("无法连接 HDArea API")?;
    Ok((
        response.status,
        json_or_none(response).unwrap_or(Value::Null),
    ))
}

fn parse_page(
    access: &SiteAccess,
    config: &Value,
    site: &KeyedSite,
    response: Option<&SiteResponse>,
    page: i64,
) -> Checked<AdapterSearch> {
    let (status, payload) = body(response)?;
    let data = response_data(status, &payload, &site.apikey)?;
    let (Some(items), Some(pagination)) = (
        data.get("items").and_then(Value::as_array),
        data.get("pagination").and_then(Value::as_object),
    ) else {
        return Err("HDArea API 种子分页结构无效".to_owned());
    };
    if integer(pagination.get("page"), 0, INTEGER)? != page {
        return Err("HDArea API 返回了错误页码".to_owned());
    }
    let items = items
        .iter()
        .map(Value::as_object)
        .collect::<Option<Vec<_>>>()
        .ok_or("HDArea API 种子条目无效")?;
    let torrents = items
        .iter()
        .map(|item| parse_item(access, config, site, item))
        .collect::<Checked<Vec<_>>>()?;
    Ok(AdapterSearch {
        torrents,
        raw_count: Some(items.len()),
        has_more: pagination.get("has_more").and_then(Value::as_bool),
        ..AdapterSearch::default()
    })
}

fn params(site: &Value, arguments: &SearchArguments) -> Vec<(String, String)> {
    let mut params = vec![
        ("page".to_owned(), arguments.page.to_string()),
        ("per_page".to_owned(), PAGE_SIZE.to_string()),
        ("sort".to_owned(), "added".to_owned()),
        ("order".to_owned(), "desc".to_owned()),
    ];
    let keyword = mp_config::py_strip(arguments.keyword.as_deref().unwrap_or(""));
    if !keyword.is_empty() {
        let name = if IMDB.is_match(keyword) {
            "imdb"
        } else {
            "keyword"
        };
        params.push((name.to_owned(), keyword.to_owned()));
    }
    let category = match (arguments.cat.as_deref(), arguments.mtype) {
        (Some(cat), _) if !cat.is_empty() => cat.to_owned(),
        (_, Some(mtype @ (MediaType::Movie | MediaType::Tv))) => categories(site, mtype).join(","),
        _ => String::new(),
    };
    if !category.is_empty() {
        params.push(("cat".to_owned(), category));
    }
    params
}

impl HdArea {
    fn site(access: &SiteAccess, site: &Value) -> KeyedSite {
        KeyedSite::new(access, site, "高清视界", "https://hdarea.club/")
    }
}

impl SiteAdapter for HdArea {
    fn manages_request_throttle(&self) -> bool {
        true
    }

    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        Some(PAGE_SIZE)
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        config: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let site = Self::site(access, config);
            if site.apikey.is_empty() {
                return Ok(site.missing_key(KEY_REQUIRED));
            }
            let response = site
                .get(access, "/torrents", params(config, arguments))
                .await
                .map_err(SearchFailure::rate_limited)?;
            let page = parse_page(access, config, &site, response.as_ref(), arguments.page);
            site.settle(access, page)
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
            let response = site.get(access, "/user/profile", Vec::new()).await;
            let checked = response.and_then(|response| {
                let (status, payload) = body(response.as_ref())?;
                let data = response_data(status, &payload, &site.apikey)?;
                integer(data.get("id"), 1, INTEGER)?;
                if data.get("enabled") == Some(&Value::Bool(false)) {
                    return Ok((false, "HDArea 账号已被禁用".to_owned()));
                }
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

/// 兼容完整 `download_url` 或 `dl_token`；地址必须同来源且匹配所选种子。
fn download_link(
    status: Option<u16>,
    payload: &Value,
    params: &Map<String, Value>,
) -> Checked<String> {
    let status = status.ok_or("无法连接 HDArea API")?;
    let data = response_data(status, payload, &recipe_key(params))?;
    let base = text_or_empty(params.get("result_base_url"));
    let root = format!("{}/", base.trim_end_matches('/'));
    let id = text_or_empty(params.get("json").and_then(|j| j.get("id")));
    let join = |url: &str| urljoin(&root, url).map_err(|e| e.to_string());
    let token = data.get("dl_token").and_then(Value::as_str).unwrap_or("");
    let url = match data.get("download_url") {
        url if !truthy(url) && !token.is_empty() => Some(format!(
            "{}?id={}&dl_token={}",
            join("download.php")?,
            quote_plus(&id),
            quote_plus(token)
        )),
        url => url.and_then(Value::as_str).map(str::to_owned),
    };
    let url = url
        .map(|url| join(&url))
        .transpose()?
        .and_then(|url| pyurl::normalize_http_url(&url))
        .filter(|url| url.chars().count() <= 2048 && pyurl::same_origin(&base, url))
        .ok_or("HDArea API 未返回有效的本站下载地址")?;
    let parts = pyurl::urlsplit_raw(&url).map_err(|e| e.to_string())?;
    let netloc = Netloc(parts.netloc.as_deref().unwrap_or(""));
    if netloc.username().is_some()
        || netloc.password().is_some()
        || pyurl::query_values(parts.query.as_deref().unwrap_or(""), "id") != [id]
    {
        return Err("HDArea API 返回的下载地址与所选种子不符".to_owned());
    }
    tracing::info!("已获取到站点临时下载地址");
    Ok(url)
}
