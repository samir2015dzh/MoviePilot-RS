//! `SunnyPT`（Python `spider/sunnypt.py`）：API Key 接口，下载时换取短时地址。

use std::sync::Arc;
use std::time::Duration;

use mp_media::cache::TlruCache;
use mp_meta::identity::MediaType;
use mp_site::domain::extract_domain;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use super::common::{
    self, ApiContext, base_url, failed, field, found, invalid_structure, media_label, recipe,
    torrent,
};
use super::fields::promotion;
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::{SiteRequest, SiteResponse};
use crate::module::SiteAccess;
use crate::time::{normalize_datetime, now};
use crate::value::{int_or_zero, py_str, text_or_empty, truthy};

const SIZE: i64 = 100;
/// 分类缓存的份数与存活时间。
const CATEGORY_CACHE: (usize, Duration) = (64, Duration::from_hours(1));

/// 电影与电视剧的站点分类 ID。
#[derive(Debug, Clone, Default)]
struct Categories {
    movie: Vec<String>,
    tv: Vec<String>,
}

impl Categories {
    fn of(&self, mtype: &str) -> &[String] {
        if mtype == "movie" {
            &self.movie
        } else {
            &self.tv
        }
    }

    /// 站点配置中的分类，分类接口不可用时使用。
    fn configured(site: &Value) -> Self {
        let ids = |key: &str| {
            site.get("category")
                .and_then(|category| category.get(key))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|item| match item {
                    Value::Object(item) => item.get("id").unwrap_or(&Value::Null),
                    item => item,
                })
                .filter(|id| !id.is_null())
                .map(py_str)
                .collect()
        };
        Self {
            movie: ids("movie"),
            tv: ids("tv"),
        }
    }

    /// 分类接口的 `data` 数组。
    fn parse(items: &[Value]) -> Self {
        let mut categories = Self::default();
        for item in items {
            let Some(id) = item.get("id").filter(|id| !id.is_null()).map(py_str) else {
                continue;
            };
            for mtype in item
                .get("media_types")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let ids = match mtype.as_str() {
                    Some("movie") => &mut categories.movie,
                    Some("tv") => &mut categories.tv,
                    _ => continue,
                };
                if !ids.contains(&id) {
                    ids.push(id.clone());
                }
            }
        }
        categories
    }
}

/// `SunnyPT` 爬虫。分类映射按接口地址缓存一小时。
#[derive(Debug)]
pub struct SunnyPt {
    categories: TlruCache<Arc<Categories>>,
}

impl Default for SunnyPt {
    fn default() -> Self {
        Self {
            categories: TlruCache::new(CATEGORY_CACHE.0),
        }
    }
}

/// 一次访问用到的站点配置。
struct Api {
    context: ApiContext,
    name: String,
    url: String,
    key: String,
}

impl Api {
    fn new(access: &SiteAccess, site: &Value) -> Self {
        let or = |key: &str, default: &str| {
            let value = text_or_empty(site.get(key));
            if value.is_empty() {
                default.to_owned()
            } else {
                value
            }
        };
        let domain =
            extract_domain(Some(&or("domain", "https://sunnypt.top/"))).unwrap_or_default();
        Self {
            context: ApiContext::new(access, site, 15),
            name: or("name", "SunnyPT"),
            url: base_url(site, "api_url", &format!("https://api.{domain}/api/v1/mp")),
            key: text_or_empty(site.get("apikey")),
        }
    }

    fn request(&self, path: &str) -> SiteRequest {
        let mut request = self.context.request(
            format!("{}/{path}", self.url),
            &[
                ("Accept", "application/json"),
                ("User-Agent", &self.context.ua),
            ],
        );
        if !self.key.is_empty() {
            request
                .headers
                .push(("X-API-Key".to_owned(), self.key.clone()));
        }
        request
    }

    /// 校验通用响应并返回 `data`；失败只记日志。
    fn data(&self, response: Option<&SiteResponse>, operation: &str) -> Option<Value> {
        let name = &self.name;
        let Some(response) = response else {
            tracing::warn!("{name} {operation}失败，无法连接 API 服务");
            return None;
        };
        if response.status != 200 {
            tracing::warn!("{name} {operation}失败，HTTP 错误码：{}", response.status);
            return None;
        }
        let Some(payload) = common::json_or_none(response) else {
            tracing::warn!("{name} {operation}响应不是有效 JSON");
            return None;
        };
        if !is_success(&payload) {
            let message = text_or_empty(payload.get("msg"));
            tracing::warn!("{name} {operation}失败：{message}");
            return None;
        }
        payload.get("data").cloned()
    }

    fn recipe(&self, id: &str) -> String {
        let config = json!({
            "method": "post",
            "cookie": false,
            "header": {"X-API-Key": self.key, "Accept": "application/json"},
            "proxy": self.context.use_proxy,
            "result": "data.download_url",
            "result_base_url": self.url,
        });
        recipe(
            &config,
            &format!("{}/torrents/{id}/download-token", self.url),
        )
    }
}

/// `str(payload.get("code")) == "0"`。
pub(crate) fn is_success(payload: &Value) -> bool {
    payload.get("code").is_some_and(|code| py_str(code) == "0")
}

impl SunnyPt {
    async fn load_categories(
        &self,
        access: &SiteAccess,
        api: &Api,
        site: &Value,
    ) -> Arc<Categories> {
        if let Some(categories) = self.categories.get(&api.url) {
            return categories;
        }
        let request = SiteRequest {
            follow_redirects: true,
            ..api.request("categories")
        };
        let response = common::send(access, request).await;
        let categories = match api.data(response.as_ref(), "获取分类") {
            Some(Value::Array(items)) => Categories::parse(&items),
            _ => Categories::default(),
        };
        if categories.movie.is_empty() && categories.tv.is_empty() {
            return Arc::new(Categories::configured(site));
        }
        let categories = Arc::new(categories);
        self.categories
            .set(&api.url, Arc::clone(&categories), CATEGORY_CACHE.1);
        categories
    }
}

fn parse_item(
    access: &SiteAccess,
    api: &Api,
    item: &Map<String, Value>,
) -> Result<Map<String, Value>, SearchFailure> {
    let mtype = match item.get("media_type").and_then(Value::as_str) {
        Some("movie") => Some(MediaType::Movie),
        Some("tv") => Some(MediaType::Tv),
        _ => None,
    };
    let (download, upload, freedate) = promotion(access, item)?;
    let labels = Some(field(item, "tags"))
        .filter(|tags| truthy(Some(tags)))
        .unwrap_or_else(|| Value::Array(Vec::new()));
    Ok(torrent([
        ("title", field(item, "title")),
        ("description", field(item, "subtitle")),
        ("enclosure", api.recipe(&py_str(&field(item, "id"))).into()),
        (
            "pubdate",
            normalize_datetime(item.get("created_at"), now(access.tz()), access.tz()),
        ),
        ("size", int_or_zero(item.get("size"))?.into()),
        ("seeders", int_or_zero(item.get("seeders"))?.into()),
        ("peers", int_or_zero(item.get("leechers"))?.into()),
        ("grabs", int_or_zero(item.get("completed"))?.into()),
        ("downloadvolumefactor", download.into()),
        ("uploadvolumefactor", upload.into()),
        ("freedate", freedate),
        ("page_url", field(item, "details_url")),
        ("imdbid", field(item, "imdb_id")),
        ("labels", labels),
        ("hit_and_run", truthy(item.get("hit_and_run")).into()),
        ("category", media_label(mtype).into()),
    ]))
}

impl SiteAdapter for SunnyPt {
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
            let api = Api::new(access, site);
            if api.key.is_empty() {
                tracing::warn!("{} 未配置 API Key", api.name);
                return Ok(failed());
            }
            let mut params = vec![
                ("page", (arguments.page + 1).to_string()),
                ("page_size", SIZE.to_string()),
                ("sort", "created_at".to_owned()),
                ("order", "desc".to_owned()),
            ];
            if let Some(keyword) = arguments.keyword.clone().filter(|k| !k.is_empty()) {
                params.push(("keyword", keyword));
            }
            let mtype = match arguments.mtype {
                Some(MediaType::Movie) => Some("movie"),
                Some(MediaType::Tv) => Some("tv"),
                _ => None,
            };
            if let Some(mtype) = mtype {
                params.push(("media_type", mtype.to_owned()));
            }
            let mut categories = arguments.cat.clone().unwrap_or_default();
            if categories.is_empty() && arguments.mtype.is_some() {
                let loaded = self.load_categories(access, &api, site).await;
                categories = mtype.map_or(String::new(), |mtype| loaded.of(mtype).join(","));
            }
            if !categories.is_empty() {
                params.push(("categories", categories));
            }
            let request = SiteRequest {
                params: params.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
                follow_redirects: true,
                ..api.request("torrents")
            };
            let response = common::send(access, request).await;
            let Some(Value::Object(data)) = api.data(response.as_ref(), "搜索") else {
                return Ok(failed());
            };
            match data.get("items") {
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|item| parse_item(access, &api, item))
                    .collect::<Result<_, _>>()
                    .map(found),
                items @ Some(Value::Number(_) | Value::Bool(_)) if truthy(items) => {
                    Err(invalid_structure())
                }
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
            let fail = |message: &str| Ok((false, message.to_owned()));
            let api = Api::new(access, site);
            let Some(response) = common::send(access, api.request("profile")).await else {
                return fail("无法连接 SunnyPT API 服务");
            };
            if response.status != 200 {
                return Ok((
                    false,
                    format!("错误：{} {}", response.status, response.reason),
                ));
            }
            let payload = match common::json_or_none(&response) {
                Some(payload) if payload.is_object() || !truthy(Some(&payload)) => payload,
                _ => return fail("SunnyPT API 响应不是有效 JSON"),
            };
            let data = payload.get("data").filter(|data| data.is_object());
            let (true, Some(data)) = (is_success(&payload), data) else {
                let message = text_or_empty(payload.get("msg"));
                return fail(if message.is_empty() {
                    "API Key 已过期或无效"
                } else {
                    &message
                });
            };
            if data.get("download_allowed") == Some(&Value::Bool(false)) {
                return fail("当前账号没有下载权限");
            }
            Ok((true, "连接成功".to_owned()))
        }))
    }
}
