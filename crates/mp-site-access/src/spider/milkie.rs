//! Milkie（Python `spider/milkie.py`）：JSON API，下载地址直接带 API Key。

use mp_indexer::pyurl::quote;
use mp_meta::identity::MediaType;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};

use super::common::{self, ApiContext, failed, field, found, torrent};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteRequest;
use crate::module::SiteAccess;
use crate::time::{ParsedTime, parse_absolute};
use crate::value::{py_str, site_name, text_or_empty, truthy};

const PAGE_SIZE: i64 = 100;

/// Milkie 爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct Milkie;

fn parse_item(domain: &str, key: &str, item: &Value) -> Option<Map<String, Value>> {
    let item = item.as_object()?;
    let id = py_str(&field(item, "id"));
    let created = text_or_empty(item.get("createdAt"));
    let category = match item.get("category").and_then(Value::as_i64) {
        Some(1) => MediaType::Movie.as_str().into(),
        Some(2) => MediaType::Tv.as_str().into(),
        _ => Value::Null,
    };
    let mut result = torrent([
        ("title", field(item, "releaseName")),
        ("description", field(item, "id")),
        (
            "enclosure",
            format!("{domain}api/v1/torrents/{id}/torrent?key={key}").into(),
        ),
        (
            "pubdate",
            parse_absolute(&created)
                .map_or(created, ParsedTime::text)
                .into(),
        ),
        ("size", field(item, "size")),
        ("seeders", field(item, "seeders")),
        ("peers", field(item, "leechers")),
        ("grabs", field(item, "downloaded")),
        ("downloadvolumefactor", 0.0.into()),
        ("uploadvolumefactor", 1.0.into()),
        ("page_url", format!("{domain}browse/{id}").into()),
        ("category", category),
    ]);
    match item.get("externals") {
        Some(Value::Object(externals)) => {
            if let Some(imdb) = externals.get("imdb").filter(|v| truthy(Some(v))) {
                result.insert("imdbid".into(), imdb.clone());
            }
        }
        externals if truthy(externals) => return None,
        _ => {}
    }
    Some(result)
}

fn params(arguments: &SearchArguments) -> Vec<(String, String)> {
    let mut params: Vec<(String, String)> = [
        ("pi", arguments.page.to_string()),
        ("ps", PAGE_SIZE.to_string()),
        ("oby", "created_at".to_owned()),
        ("odir", "desc".to_owned()),
    ]
    .map(|(k, v)| (k.to_owned(), v))
    .into();
    // 分类只在有关键词时提交。
    if let Some(keyword) = arguments.keyword.as_ref().filter(|k| !k.is_empty()) {
        params.push(("query".to_owned(), keyword.clone()));
        let category = match arguments.mtype {
            Some(MediaType::Movie) => "1",
            Some(MediaType::Tv) => "2",
            _ => return params,
        };
        params.push(("categories".to_owned(), category.to_owned()));
    }
    params
}

impl SiteAdapter for Milkie {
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
            let name = site_name(site);
            let domain = site.get("domain").map_or("None".to_owned(), py_str);
            let apikey = text_or_empty(site.get("apikey"));
            if apikey.is_empty() {
                tracing::warn!("{name} 未配置 API Key，无法搜索");
                return Ok(failed());
            }
            let context = ApiContext::new(access, site, 15);
            let request = SiteRequest {
                params: params(arguments),
                follow_redirects: true,
                ..context.request(
                    format!("{domain}api/v1/torrents"),
                    &[("x-milkie-auth", &apikey), ("User-Agent", &context.ua)],
                )
            };
            let Some(response) = common::send(access, request).await else {
                tracing::warn!("{name} 搜索失败，无法连接 {domain}");
                return Ok(failed());
            };
            match response.status {
                200 => {}
                401 | 403 => {
                    tracing::warn!("{name} 搜索失败，API Key 无效或已过期");
                    return Ok(failed());
                }
                status => {
                    tracing::warn!("{name} 搜索失败，错误码：{status}");
                    return Ok(failed());
                }
            }
            let payload = common::json_object(&response)?;
            // `quote(apikey, safe="")`
            let key = quote(&apikey).replace('/', "%2F");
            match payload.get("torrents") {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| parse_item(&domain, &key, item))
                    .collect::<Option<_>>()
                    .map(found)
                    .ok_or_else(common::invalid_structure),
                items if truthy(items) => Err(common::invalid_structure()),
                _ => Ok(found(Vec::new())),
            }
        })
    }

    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let context = ApiContext::new(access, site, 15);
            let domain = site.get("domain").map_or("None".to_owned(), py_str);
            let apikey = text_or_empty(site.get("apikey"));
            let mut headers = vec![
                ("Accept", "application/json"),
                ("User-Agent", context.ua.as_str()),
            ];
            if !apikey.is_empty() {
                headers.push(("x-milkie-auth", &apikey));
            }
            let url = format!("{}/api/v1/torrents?ps=1", domain.trim_end_matches('/'));
            let fail = |message: String| Ok((false, message));
            let Some(response) = common::send(access, context.request(url, &headers)).await else {
                return fail("无法打开网站！".to_owned());
            };
            match response.status {
                200 => {}
                401 | 403 => return fail("API Key 无效或已过期".to_owned()),
                status => return fail(format!("错误：{status} {}", response.reason)),
            }
            let payload = common::json(&response).map_err(|e| e.message)?;
            if payload.get("torrents").is_some_and(Value::is_array) {
                return Ok((true, "连接成功".to_owned()));
            }
            fail("站点返回了无效的种子数据".to_owned())
        }))
    }
}
