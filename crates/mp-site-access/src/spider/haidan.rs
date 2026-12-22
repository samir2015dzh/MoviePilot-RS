//! 海胆（Python `spider/haidan.py`）：用 Cookie 访问 `torrents.php?isapi=1`。

use mp_indexer::pyurl::quote_plus;
use mp_meta::identity::MediaType;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};

use super::common::{self, ApiContext, failed, field, found, media_label, torrent};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteRequest;
use crate::module::SiteAccess;
use crate::time::format_timestamp;
use crate::value::{int_or_zero, py_str, site_name, text, text_or_empty};

const MOVIE: [&str; 3] = ["401", "404", "405"];
const TV: [&str; 4] = ["402", "403", "404", "405"];

/// 海胆爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct Haidan;

/// 促销状态的下载、上传系数；只认文本取值。
fn factors(state: Option<&Value>) -> (f64, f64) {
    match state.and_then(Value::as_str) {
        Some("2") => (0.0, 1.0),
        Some("3") => (1.0, 2.0),
        Some("4") => (0.0, 2.0),
        Some("5") => (0.5, 1.0),
        Some("6") => (0.5, 2.0),
        Some("7") => (0.3, 1.0),
        _ => (1.0, 1.0),
    }
}

fn parse_item(
    access: &SiteAccess,
    domain: &str,
    id: &str,
    item: &Map<String, Value>,
) -> Result<Map<String, Value>, SearchFailure> {
    let category = text_or_empty(item.get("category"));
    let mtype = if MOVIE.contains(&category.as_str()) {
        Some(MediaType::Movie)
    } else if TV.contains(&category.as_str()) {
        Some(MediaType::Tv)
    } else {
        None
    };
    let (download, upload) = factors(item.get("sp_state"));
    let group = py_str(&field(item, "group_id"));
    Ok(torrent([
        ("title", field(item, "name")),
        ("description", field(item, "small_descr")),
        ("enclosure", field(item, "url")),
        ("pubdate", format_timestamp(item.get("added"), access.tz())),
        ("size", int_or_zero(item.get("size"))?.into()),
        ("seeders", int_or_zero(item.get("seeders"))?.into()),
        ("peers", int_or_zero(item.get("leechers"))?.into()),
        ("grabs", int_or_zero(item.get("times_completed"))?.into()),
        ("downloadvolumefactor", download.into()),
        ("uploadvolumefactor", upload.into()),
        (
            "page_url",
            format!("{domain}details.php?group_id={group}&torrent_id={id}").into(),
        ),
        ("labels", Value::Array(Vec::new())),
        ("category", media_label(mtype).into()),
    ]))
}

impl SiteAdapter for Haidan {
    /// 搜索入口没有页码参数，不参与自动翻页。
    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        None
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let Some(cookie) = text(site, "cookie") else {
                return Ok(failed());
            };
            let name = site_name(site);
            let domain = site.get("domain").map(py_str).unwrap_or_default();
            let context = ApiContext::new(access, site, 15);
            let keyword = arguments.keyword.as_deref().unwrap_or("");
            let categories = match arguments.mtype {
                None => String::new(),
                Some(MediaType::Tv) => TV.join(","),
                Some(_) => MOVIE.join(","),
            };
            let url = format!(
                "{domain}torrents.php?isapi=1&search_area={}&search={}&search_mode=0&cat={}",
                if keyword.starts_with("tt") { "4" } else { "0" },
                quote_plus(keyword),
                quote_plus(&categories),
            );
            let response = common::send(
                access,
                SiteRequest {
                    url,
                    cookie: Some(cookie),
                    ua: Some(context.ua),
                    proxy: context.proxy,
                    timeout: Some(context.timeout),
                    follow_redirects: true,
                    ..SiteRequest::default()
                },
            )
            .await;
            let Some(response) = response else {
                tracing::warn!("{name} 搜索失败，无法连接站点");
                return Ok(failed());
            };
            if response.status != 200 {
                tracing::warn!("{name} 搜索失败，错误码：{}", response.status);
                return Ok(failed());
            }
            let result = common::json_object(&response)?;
            if result.get("code").and_then(Value::as_f64) != Some(0.0) {
                tracing::warn!("{name} 搜索失败：{}", py_str(&field(&result, "msg")));
                return Ok(failed());
            }
            let items = match result.get("data") {
                Some(Value::Object(items)) => items,
                data if !crate::value::truthy(data) => return Ok(found(Vec::new())),
                _ => return Err(common::invalid_structure()),
            };
            items
                .iter()
                .map(|(id, item)| {
                    let item = item.as_object().ok_or_else(common::invalid_structure)?;
                    parse_item(access, &domain, id, item)
                })
                .collect::<Result<_, _>>()
                .map(found)
        })
    }
}
