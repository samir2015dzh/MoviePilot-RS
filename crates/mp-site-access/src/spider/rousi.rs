//! Rousi.pro（Python `spider/rousi.py`）：`PeerGo` 个人 API Key 接口，下载时经详情接口换取短时地址。

use mp_meta::identity::MediaType;
use mp_site::domain::extract_domain;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use super::common::{
    self, ApiContext, failed, field, found, invalid_structure, media_label, recipe, torrent,
};
use super::fields::{items, promotion};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteRequest;
use crate::module::SiteAccess;
use crate::time::{normalize_datetime, now};
use crate::value::{int_or_zero, py_str, site_name, text_or_empty, truthy};

const SIZE: i64 = 100;
const INVALID_KEY: &str = "个人 API Key 已失效或权限不足";

/// Rousi.pro 爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct Rousi;

/// 接口域名。
fn api_domain(site: &Value) -> String {
    extract_domain(site.get("domain").and_then(Value::as_str)).unwrap_or_default()
}

/// 用户选择的第一个有效分类；接口一次只接受一个分类名称。
fn category_name(cat: &str) -> Option<&'static str> {
    cat.split(',').find_map(|id| match id.trim() {
        "1" => Some("movie"),
        "2" => Some("tv"),
        "3" => Some("documentary"),
        "4" => Some("animation"),
        "5" => Some("music"),
        "6" => Some("variety"),
        _ => None,
    })
}

fn params(arguments: &SearchArguments) -> Vec<(String, String)> {
    let mut params = vec![
        ("page".to_owned(), (arguments.page + 1).to_string()),
        ("page_size".to_owned(), SIZE.to_string()),
    ];
    if let Some(keyword) = arguments.keyword.as_ref().filter(|k| !k.is_empty()) {
        params.push(("keyword".to_owned(), keyword.clone()));
    }
    let category = match arguments.cat.as_deref().filter(|c| !c.is_empty()) {
        Some(cat) => category_name(cat),
        None => match arguments.mtype {
            Some(MediaType::Movie) => Some("movie"),
            Some(MediaType::Tv) => Some("tv"),
            _ => None,
        },
    };
    if let Some(category) = category {
        params.push(("category".to_owned(), category.to_owned()));
    }
    params
}

fn media_type(category: Option<&Value>) -> Option<MediaType> {
    let name = match category? {
        Value::Object(map) => {
            let slug = text_or_empty(map.get("slug"));
            if slug.is_empty() {
                text_or_empty(map.get("name"))
            } else {
                slug
            }
        }
        Value::String(name) => name.clone(),
        _ => return None,
    };
    match name.to_lowercase().as_str() {
        "movie" => Some(MediaType::Movie),
        "tv" => Some(MediaType::Tv),
        _ => None,
    }
}

fn parse_item(
    access: &SiteAccess,
    domain: &str,
    config: &Value,
    item: &Map<String, Value>,
) -> Result<Map<String, Value>, SearchFailure> {
    let (download, upload, freedate) = promotion(access, item)?;
    let id = py_str(&field(item, "id"));
    Ok(torrent([
        ("title", field(item, "title")),
        ("description", field(item, "subtitle")),
        (
            "enclosure",
            recipe(config, &format!("https://{domain}/api/v1/torrents/{id}")).into(),
        ),
        (
            "pubdate",
            normalize_datetime(item.get("created_at"), now(access.tz()), access.tz()),
        ),
        ("size", int_or_zero(item.get("size"))?.into()),
        ("seeders", int_or_zero(item.get("seeders"))?.into()),
        ("peers", int_or_zero(item.get("leechers"))?.into()),
        ("grabs", int_or_zero(item.get("downloads"))?.into()),
        ("downloadvolumefactor", download.into()),
        ("uploadvolumefactor", upload.into()),
        ("freedate", freedate),
        ("page_url", format!("https://{domain}/torrents/{id}").into()),
        ("labels", Value::Array(Vec::new())),
        (
            "category",
            media_label(media_type(item.get("category"))).into(),
        ),
    ]))
}

/// Python `value == 0`。
fn is_zero(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => !b,
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        _ => false,
    }
}

impl SiteAdapter for Rousi {
    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        Some(SIZE)
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let name = site_name(site);
            let apikey = text_or_empty(site.get("apikey"));
            if apikey.is_empty() {
                tracing::warn!("{name} 未配置个人 API Key");
                return Ok(failed());
            }
            let domain = api_domain(site);
            let context = ApiContext::new(access, site, 15);
            let authorization = format!("Bearer {apikey}");
            let request = SiteRequest {
                params: params(arguments),
                follow_redirects: true,
                ..context.request(
                    format!("https://{domain}/api/v1/torrents"),
                    &[
                        ("Authorization", &authorization),
                        ("Accept", "application/json"),
                    ],
                )
            };
            let Some(response) = common::send(access, request).await else {
                tracing::warn!("{name} 搜索失败，无法连接 {domain}");
                return Ok(failed());
            };
            if response.status != 200 {
                tracing::warn!("{name} 搜索失败，HTTP 错误码：{}", response.status);
                return Ok(failed());
            }
            let Some(Value::Object(payload)) = common::json_or_none(&response) else {
                tracing::warn!("{name} 搜索响应结构无效");
                return Ok(failed());
            };
            if !is_zero(payload.get("code")) {
                let message = py_str(&field(&payload, "message"));
                tracing::warn!("{name} 搜索失败，错误信息：{message}");
                return Ok(failed());
            }
            let list = match payload.get("data") {
                None => None,
                Some(data) => data
                    .as_object()
                    .ok_or_else(invalid_structure)?
                    .get("torrents"),
            };
            let config = json!({
                "method": "get",
                "cookie": false,
                "header": {"Authorization": authorization, "Accept": "application/json"},
                "proxy": context.use_proxy,
                "result": "data.download_url",
            });
            items(list)?
                .iter()
                .map(|item| {
                    let item = item.as_object().ok_or_else(invalid_structure)?;
                    parse_item(access, &domain, &config, item)
                })
                .collect::<Result<_, _>>()
                .map(found)
        })
    }

    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let fail = |message: &str| Ok((false, message.to_owned()));
            let apikey = text_or_empty(site.get("apikey"));
            if apikey.is_empty() {
                return fail("未配置个人 API Key");
            }
            let request = ApiContext::new(access, site, 15).request(
                format!("https://{}/api/v1/profile", api_domain(site)),
                &[
                    ("Content-Type", "application/json"),
                    ("Accept", "application/json"),
                    ("Authorization", &format!("Bearer {apikey}")),
                ],
            );
            let Some(response) = common::send(access, request).await else {
                return fail("无法打开网站！");
            };
            match response.status {
                200 => match common::json_or_none(&response) {
                    None => fail("站点返回了无效的用户数据"),
                    Some(payload) if is_zero(payload.get("code")) => {
                        Ok((true, "连接成功".to_owned()))
                    }
                    Some(_) => fail(INVALID_KEY),
                },
                401 | 403 => fail(INVALID_KEY),
                status => Ok((false, format!("错误：{status} {}", response.reason))),
            }
        }))
    }
}
