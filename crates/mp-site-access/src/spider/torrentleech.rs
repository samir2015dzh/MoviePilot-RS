//! `TorrentLeech`（Python `spider/torrentleech.py`）：用 Cookie 访问 JSON 列表接口。

use mp_indexer::pyurl::quote;
use mp_media::text::contains_chinese;
use mp_meta::identity::MediaType;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};

use super::common::{
    self, ApiContext, failed, field, found, invalid_structure, media_label, torrent,
};
use super::fields::{factor, items};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteRequest;
use crate::module::SiteAccess;
use crate::time::format_timestamp;
use crate::value::{py_str, site_name, text};

const TIMEOUT: u64 = 15;

/// `TorrentLeech` 爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct TorrentLeech;

/// 站点配置中与媒体类型对应的分类 ID。
fn category_ids(site: &Value, mtype: Option<MediaType>) -> Vec<String> {
    let key = match mtype {
        Some(MediaType::Movie) => "movie",
        Some(MediaType::Tv) => "tv",
        _ => return Vec::new(),
    };
    site.get("category")
        .and_then(|category| category.get(key))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("id").filter(|id| !id.is_null()).map(py_str))
        .collect()
}

fn search_url(domain: &str, arguments: &SearchArguments, categories: &[String]) -> String {
    let keyword = arguments.keyword.as_deref().unwrap_or("");
    if keyword.is_empty() {
        return format!("{domain}torrents/browse/list/page/{}", arguments.page + 1);
    }
    let keyword = quote(keyword);
    if categories.is_empty() {
        return format!("{domain}torrents/browse/list/query/{keyword}");
    }
    format!(
        "{domain}torrents/browse/list/categories/{}/exact/1/query/{keyword}",
        categories.join(",")
    )
}

fn parse_item(
    access: &SiteAccess,
    domain: &str,
    item: &Map<String, Value>,
    requested: Option<(MediaType, &[String])>,
) -> Map<String, Value> {
    let id = py_str(&field(item, "fid"));
    let filename = py_str(&field(item, "filename"));
    let mut record = torrent([
        ("title", field(item, "name")),
        (
            "enclosure",
            format!("{domain}download/{id}/{filename}").into(),
        ),
        (
            "pubdate",
            format_timestamp(item.get("addedTimestamp"), access.tz()),
        ),
        ("size", field(item, "size")),
        ("seeders", field(item, "seeders")),
        ("peers", field(item, "leechers")),
        ("grabs", field(item, "completed")),
        ("downloadvolumefactor", factor(item, "download_multiplier")),
        ("uploadvolumefactor", 1.0.into()),
        ("page_url", format!("{domain}torrent/{id}").into()),
        ("imdbid", field(item, "imdbID")),
    ]);
    if let Some((mtype, categories)) = requested {
        let matched = categories.contains(&py_str(&field(item, "categoryID")));
        record.insert(
            "category".into(),
            media_label(matched.then_some(mtype)).into(),
        );
    }
    record
}

impl SiteAdapter for TorrentLeech {
    /// 关键词搜索没有可靠的页码入口。
    fn search_page_size(&self, keyword: Option<&str>) -> Option<i64> {
        keyword.is_none_or(str::is_empty).then_some(100)
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            // 站点不支持中文。
            if arguments.keyword.as_deref().is_some_and(contains_chinese) {
                return Ok(failed());
            }
            let name = site_name(site);
            let domain = site.get("domain").map(py_str).unwrap_or_default();
            let context = ApiContext::new(access, site, TIMEOUT);
            let categories = category_ids(site, arguments.mtype);
            let request = SiteRequest {
                cookie: text(site, "cookie"),
                // 站点的超时配置只在启用代理时生效（同 Python）。
                timeout: Some(if context.use_proxy {
                    context.timeout
                } else {
                    TIMEOUT
                }),
                follow_redirects: true,
                ..context.request(
                    search_url(&domain, arguments, &categories),
                    &[
                        ("Content-Type", "application/json; charset=utf-8"),
                        ("User-Agent", &context.ua),
                    ],
                )
            };
            let Some(response) = common::send(access, request).await else {
                tracing::warn!("{name} 搜索失败，无法连接 {domain}");
                return Ok(failed());
            };
            if response.status != 200 {
                tracing::warn!("{name} 搜索失败，错误码：{}", response.status);
                return Ok(failed());
            }
            let payload = common::json_object(&response)?;
            let requested = arguments
                .mtype
                .filter(|_| !categories.is_empty())
                .map(|mtype| (mtype, categories.as_slice()));
            items(payload.get("torrentList"))?
                .iter()
                .map(|item| {
                    let item = item.as_object().ok_or_else(invalid_structure)?;
                    Ok(parse_item(access, &domain, item, requested))
                })
                .collect::<Result<_, _>>()
                .map(found)
        })
    }
}
