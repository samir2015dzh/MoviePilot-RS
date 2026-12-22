//! 馒头（Python `spider/mtorrent.py`）：用 API Key 访问接口主机，下载前再用配方换票。

use std::sync::LazyLock;

use mp_meta::identity::MediaType;
use mp_site::domain::extract_domain;
use mp_torrent::pyurl::urlsplit_raw;
use mp_torrent::transport::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::common::{
    self, ApiContext, failed, field, invalid_structure, media_label, recipe, torrent,
};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::{SiteBody, SiteRequest};
use crate::module::SiteAccess;
use crate::time::format_timestamp;
use crate::value::{int_or_zero, py_str, site_name, text_or_empty, truthy};

const MOVIE: [&str; 7] = ["401", "419", "420", "421", "439", "405", "404"];
const TV: [&str; 6] = ["403", "402", "435", "438", "404", "405"];
const PAGE_SIZE: i64 = 100;
const EXPIRED: &str = "鉴权已过期或无效";

/// 馒头爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct MTorrent;

struct Team {
    /// 站点网页地址
    url: String,
    api_host: String,
    apikey: Value,
    context: ApiContext,
}

/// 地址中的主机部分；没有协议时按网络位置解析。
fn host_of(value: &str) -> String {
    let url = if value.contains("://") {
        value.to_owned()
    } else {
        format!("//{value}")
    };
    let Ok(parts) = urlsplit_raw(&url) else {
        return String::new();
    };
    parts
        .netloc
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| parts.path.split('/').next().unwrap_or("").to_owned())
}

/// 接口主机：资源里的 `api_domain`、`api_host` 优先，否则为 `api.<注册域名>`。
fn api_host(site: &Value) -> String {
    let configured = ["api_domain", "api_host"]
        .iter()
        .map(|key| text_or_empty(site.get(*key)))
        .find(|value| !value.is_empty());
    if let Some(host) = configured
        .map(|value| host_of(mp_config::py_strip(&value)))
        .filter(|host| !host.is_empty())
    {
        return host;
    }
    let domain = text_or_empty(site.get("domain"));
    let domain = mp_config::py_strip(&domain);
    let host = host_of(domain);
    if host.starts_with("api.") {
        return host;
    }
    match extract_domain(Some(domain)) {
        Ok(registered) if !registered.is_empty() => format!("api.{registered}"),
        _ => host,
    }
}

fn download_factor(discount: Option<&str>) -> f64 {
    match discount {
        Some("FREE" | "_2X_FREE") => 0.0,
        Some("PERCENT_50" | "_2X_PERCENT_50") => 0.5,
        Some("PERCENT_70") => 0.3,
        _ => 1.0,
    }
}

impl Team {
    fn new(access: &SiteAccess, site: &Value) -> Self {
        Self {
            url: site.get("domain").map_or("None".to_owned(), py_str),
            api_host: api_host(site),
            apikey: site.get("apikey").cloned().unwrap_or(Value::Null),
            context: ApiContext::new(access, site, 15),
        }
    }

    fn enclosure(&self, id: &Value) -> String {
        let config = json!({
            "method": "post", "cookie": false, "params": {"id": id},
            "header": {
                "User-Agent": self.context.ua,
                "Accept": "application/json, text/plain, */*",
                "x-api-key": self.apikey,
            },
            "proxy": self.context.proxy.is_some(), "result": "data",
        });
        recipe(
            &config,
            &format!("https://{}/api/torrent/genDlToken", self.api_host),
        )
    }

    fn parse_item(
        &self,
        access: &SiteAccess,
        item: &Value,
    ) -> Result<Map<String, Value>, SearchFailure> {
        static IMDB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"tt\d+").expect("正则合法"));
        let item = item.as_object().ok_or_else(invalid_structure)?;
        // 促销等可选对象：空值跳过，其他类型按结构无效处理。
        let object = |parent: &Map<String, Value>, key: &str| match parent.get(key) {
            Some(Value::Object(map)) => Ok(Some(map.clone())),
            value if truthy(value) => Err(invalid_structure()),
            _ => Ok(None),
        };
        let status = match item.get("status") {
            None => Map::new(),
            Some(Value::Object(status)) => status.clone(),
            Some(_) => return Err(invalid_structure()),
        };
        let category = item.get("category").and_then(Value::as_str).unwrap_or("");
        let mtype = if MOVIE.contains(&category) {
            Some(MediaType::Movie)
        } else if TV.contains(&category) {
            Some(MediaType::Tv)
        } else {
            None
        };
        let labels = match item.get("labelsNew") {
            Some(labels) if truthy(Some(labels)) => labels.clone(),
            _ => match item.get("labels").and_then(Value::as_str) {
                Some("1") => json!(["DIY"]),
                Some("2") => json!(["国配"]),
                Some("3") => json!(["DIY", "国配"]),
                Some("4") => json!(["中字"]),
                Some("5") => json!(["DIY", "中字"]),
                Some("6") => json!(["国配", "中字"]),
                Some("7") => json!(["DIY", "国配", "中字"]),
                _ => json!([]),
            },
        };
        let imdb = match item.get("imdb") {
            Some(Value::String(url)) => IMDB.find(url).map_or("", |m| m.as_str()),
            value if truthy(value) => return Err(invalid_structure()),
            _ => "",
        };
        let id = field(item, "id");
        let discount = status.get("discount").and_then(Value::as_str);
        let upload = match discount {
            Some("_2X" | "_2X_FREE" | "_2X_PERCENT_50") => 2.0,
            _ => 1.0,
        };
        let time = |value: Option<&Value>| format_timestamp(value, access.tz());
        let mut result = torrent([
            ("title", field(item, "name")),
            ("description", field(item, "smallDescr")),
            ("enclosure", self.enclosure(&id).into()),
            ("pubdate", time(item.get("createdDate"))),
            ("size", int_or_zero(item.get("size"))?.into()),
            ("seeders", int_or_zero(status.get("seeders"))?.into()),
            ("peers", int_or_zero(status.get("leechers"))?.into()),
            ("grabs", int_or_zero(status.get("timesCompleted"))?.into()),
            ("downloadvolumefactor", download_factor(discount).into()),
            ("uploadvolumefactor", upload.into()),
            (
                "page_url",
                format!("{}detail/{}", self.url, py_str(&id)).into(),
            ),
            ("imdbid", imdb.into()),
            ("labels", labels),
            ("category", media_label(mtype).into()),
        ]);
        let mut set = |name: &str, value: Value| result.insert(name.to_owned(), value);
        let end = |map: &Map<String, Value>, key: &str| {
            map.get(key)
                .filter(|v| truthy(Some(v)))
                .map(|v| time(Some(v)))
        };
        if let Some(end) = end(&status, "discountEndTime") {
            set("freedate", end);
        }
        // 全站促销只影响下载倍率。
        if let Some(rule) = object(&status, "promotionRule")?.filter(|r| !r.is_empty()) {
            let factor = download_factor(rule.get("discount").and_then(Value::as_str));
            set("downloadvolumefactor", factor.into());
            if let Some(end) = end(&rule, "endTime") {
                set("freedate", end);
            }
        }
        if let Some(mall) = object(&status, "mallSingleFree")?
            && mall.get("status").and_then(Value::as_str) == Some("ONGOING")
        {
            set("downloadvolumefactor", 0.0.into());
            if let Some(end) = end(&mall, "endDate") {
                set("freedate", end);
            }
        }
        Ok(result)
    }

    /// 返回数据的错误前缀已由调用方处理；这里只看业务码与分页事实。
    fn parse_page(
        &self,
        access: &SiteAccess,
        name: &str,
        payload: &Map<String, Value>,
    ) -> Result<AdapterSearch, SearchFailure> {
        let success = payload.get("code").map(py_str).as_deref() == Some("0");
        let Some(data) = payload
            .get("data")
            .and_then(Value::as_object)
            .filter(|_| success)
        else {
            tracing::warn!("{name} 搜索失败，站点返回业务错误");
            return Ok(failed());
        };
        let items = match data.get("data") {
            Some(Value::Array(items)) => items.as_slice(),
            items if truthy(items) => return Err(invalid_structure()),
            _ => &[],
        };
        let number = |key: &str| data.get(key).and_then(Value::as_i64);
        // 分页事实在解析条目之前就已上报，条目无效时仍然有效。
        let raw_count = Some(items.len());
        let has_more = number("pageNumber")
            .zip(number("totalPages"))
            .map(|(page, total)| page < total);
        let torrents = items
            .iter()
            .map(|item| self.parse_item(access, item))
            .collect::<Result<_, _>>()
            .map_err(|failure| SearchFailure {
                raw_count,
                has_more,
                ..failure
            })?;
        Ok(AdapterSearch {
            torrents,
            raw_count,
            has_more,
            ..AdapterSearch::default()
        })
    }
}

fn body(arguments: &SearchArguments) -> Value {
    let categories = match (arguments.cat.as_deref(), arguments.mtype) {
        (Some(cat), _) if !cat.is_empty() => {
            json!(cat.split(',').map(mp_config::py_strip).collect::<Vec<_>>())
        }
        (_, None) => json!([]),
        (_, Some(MediaType::Tv)) => json!(TV),
        (_, Some(_)) => json!(MOVIE),
    };
    // 按 IMDb 搜索要提交完整链接。
    let keyword = arguments.keyword.as_deref().map(|keyword| {
        if keyword.starts_with("tt") {
            format!("https://www.imdb.com/title/{keyword}")
        } else {
            keyword.to_owned()
        }
    });
    json!({
        "keyword": keyword, "categories": categories, "pageNumber": arguments.page + 1,
        "pageSize": PAGE_SIZE, "visible": 1,
    })
}

impl SiteAdapter for MTorrent {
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
            let team = Team::new(access, site);
            let apikey = text_or_empty(Some(&team.apikey));
            if apikey.is_empty() {
                return Ok(failed());
            }
            let request = SiteRequest {
                post: true,
                body: SiteBody::Json(body(arguments)),
                follow_redirects: true,
                ..team.context.request(
                    format!("https://{}/api/torrent/search", team.api_host),
                    &[
                        ("Content-Type", "application/json"),
                        ("User-Agent", &team.context.ua),
                        ("x-api-key", &apikey),
                    ],
                )
            };
            let Some(response) = common::send(access, request).await else {
                tracing::warn!("{name} 搜索失败，无法连接站点接口");
                return Ok(failed());
            };
            if response.status != 200 {
                tracing::warn!("{name} 搜索失败，错误码：{}", response.status);
                return Ok(failed());
            }
            team.parse_page(access, &name, &common::json_object(&response)?)
        })
    }

    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let team = Team::new(access, site);
            let apikey = text_or_empty(Some(&team.apikey));
            let mut headers = vec![
                ("User-Agent", team.context.ua.as_str()),
                ("Accept", "application/json, text/plain, */*"),
            ];
            if !apikey.is_empty() {
                headers.push(("x-api-key", &apikey));
            }
            let request = SiteRequest {
                post: true,
                ..team.context.request(
                    format!("https://{}/api/member/profile", team.api_host),
                    &headers,
                )
            };
            let Some(response) = common::send(access, request).await else {
                return Ok((false, "无法打开网站！".to_owned()));
            };
            if response.status != 200 {
                let message = format!("错误：{} {}", response.status, response.reason);
                return Ok((false, message));
            }
            let payload = common::json(&response).map_err(|e| e.message)?;
            if payload.get("code").map(py_str).as_deref() == Some("0")
                && truthy(payload.get("data"))
            {
                return Ok((true, "连接成功".to_owned()));
            }
            Ok((
                false,
                payload.get("message").map_or(EXPIRED.to_owned(), py_str),
            ))
        }))
    }

    fn download_url(&self, access: &SiteAccess, site: &Value, torrent_id: &str) -> Option<String> {
        Some(Team::new(access, site).enclosure(&torrent_id.into()))
    }
}
