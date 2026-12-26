//! `TNode`（Python `spider/tnode.py`）：先从首页取 CSRF 令牌，再访问种子搜索接口。

use std::sync::LazyLock;
use std::time::Duration;

use mp_media::cache::{TlruCache, is_fresh};
use mp_torrent::transport::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::common::{self, ApiContext, failed, field, found, invalid_structure, torrent};
use super::fields::{factor, items};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::{SiteBody, SiteRequest, SiteResponse};
use crate::module::SiteAccess;
use crate::time::format_timestamp;
use crate::value::{py_str, site_name, text, text_or_empty, truthy};

const SIZE: i64 = 100;
/// 令牌缓存的份数与存活时间。
const TOKEN_CACHE: (usize, Duration) = (64, Duration::from_hours(24));

/// `TNode` 爬虫。搜索令牌按站点、Cookie 与 User-Agent 隔离缓存。
#[derive(Debug)]
pub struct TNode {
    tokens: TlruCache<String>,
}

impl Default for TNode {
    fn default() -> Self {
        Self {
            tokens: TlruCache::new(TOKEN_CACHE.0),
        }
    }
}

/// 首页里的 CSRF 令牌。
fn csrf_token(response: &SiteResponse) -> Option<String> {
    static META: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<meta name="x-csrf-token" content="(.+?)">"#).expect("正则合法")
    });
    META.captures(&response.text).map(|c| c[1].to_owned())
}

/// 首页请求。
fn home_request(site: &Value, context: &ApiContext, follow_redirects: bool) -> SiteRequest {
    SiteRequest {
        cookie: text(site, "cookie"),
        ua: Some(context.ua.clone()),
        follow_redirects,
        ..context.request(site.get("domain").map(py_str).unwrap_or_default(), &[])
    }
}

/// 带令牌的接口请求。
fn api_request(site: &Value, context: &ApiContext, url: String, token: &str) -> SiteRequest {
    SiteRequest {
        cookie: text(site, "cookie"),
        ..context.request(
            url,
            &[
                ("X-CSRF-TOKEN", token),
                ("Content-Type", "application/json; charset=utf-8"),
                ("User-Agent", &context.ua),
            ],
        )
    }
}

impl TNode {
    /// 搜索令牌：缓存一天，没有取到时不缓存。
    async fn token(
        &self,
        access: &SiteAccess,
        site: &Value,
        context: &ApiContext,
    ) -> Option<String> {
        if !truthy(site.get("domain")) {
            return None;
        }
        let key = json!([site.get("domain"), site.get("cookie"), context.ua]).to_string();
        if !is_fresh()
            && let Some(token) = self.tokens.get(&key)
        {
            return Some(token);
        }
        let response = common::send(access, home_request(site, context, true)).await?;
        let token = (response.status == 200)
            .then(|| csrf_token(&response))
            .flatten()?;
        self.tokens.set(&key, token.clone(), TOKEN_CACHE.1);
        Some(token)
    }
}

fn parse_item(access: &SiteAccess, domain: &str, item: &Map<String, Value>) -> Map<String, Value> {
    let id = py_str(&field(item, "id"));
    torrent([
        ("title", field(item, "title")),
        ("description", field(item, "subtitle")),
        (
            "enclosure",
            format!("{domain}api/torrent/download/{id}").into(),
        ),
        (
            "pubdate",
            format_timestamp(item.get("upload_time"), access.tz()),
        ),
        ("size", field(item, "size")),
        ("seeders", field(item, "seeding")),
        ("peers", field(item, "leeching")),
        ("grabs", field(item, "complete")),
        ("downloadvolumefactor", factor(item, "downloadRate")),
        ("uploadvolumefactor", factor(item, "uploadRate")),
        ("page_url", format!("{domain}torrent/info/{id}").into()),
        ("imdbid", field(item, "imdb")),
    ])
}

impl SiteAdapter for TNode {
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
            let context = ApiContext::new(access, site, 15);
            let Some(token) = self.token(access, site, &context).await else {
                tracing::warn!("{name} 未获取到token，无法搜索");
                return Ok(failed());
            };
            let domain = site.get("domain").map(py_str).unwrap_or_default();
            let keyword = arguments.keyword.as_deref().unwrap_or("");
            let body = json!({
                "page": arguments.page + 1,
                "size": SIZE,
                "type": if keyword.starts_with("tt") { "imdbid" } else { "title" },
                "keyword": keyword,
                "sorter": "id",
                "order": "desc",
                "tags": [],
                "category": [501, 502, 503, 504],
                "medium": [],
                "videoCoding": [],
                "audioCoding": [],
                "resolution": [],
                "group": [],
            });
            let url = format!("{domain}api/torrent/advancedSearch");
            let request = SiteRequest {
                post: true,
                body: SiteBody::Json(body),
                follow_redirects: true,
                ..api_request(site, &context, url, &token)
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
            let data = match payload.get("data") {
                None => return Ok(found(Vec::new())),
                Some(data) => data.as_object().ok_or_else(invalid_structure)?,
            };
            items(data.get("torrents"))?
                .iter()
                .map(|item| {
                    Ok(parse_item(
                        access,
                        &domain,
                        item.as_object().ok_or_else(invalid_structure)?,
                    ))
                })
                .collect::<Result<_, _>>()
                .map(found)
        })
    }

    fn verifies_cookie(&self, _access: &SiteAccess, _site: &Value) -> bool {
        true
    }

    /// 重新提取当前 Cookie 的令牌再验证用户接口，不复用搜索令牌缓存。
    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let fail = |message: &str| Ok((false, message.to_owned()));
            let status = |r: &SiteResponse| Ok((false, format!("错误：{} {}", r.status, r.reason)));
            let context = ApiContext::new(access, site, 15);
            let Some(home) = common::send(access, home_request(site, &context, false)).await else {
                return fail("无法打开网站！");
            };
            if home.status != 200 {
                return status(&home);
            }
            let Some(token) = csrf_token(&home) else {
                return fail("无法获取Token");
            };
            let domain = text_or_empty(site.get("domain"));
            let url = format!("{}/api/user/getInfo", domain.trim_end_matches('/'));
            let request = api_request(site, &context, url, &token);
            let Some(response) = common::send(access, request).await else {
                return fail("无法打开网站！");
            };
            if response.status != 200 {
                return status(&response);
            }
            let payload = common::json(&response).map_err(|e| e.message)?;
            if truthy(payload.get("data")) {
                Ok((true, "连接成功".to_owned()))
            } else {
                fail("Cookie已失效")
            }
        }))
    }
}
