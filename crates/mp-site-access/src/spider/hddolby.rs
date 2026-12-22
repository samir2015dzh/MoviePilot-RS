//! 高清杜比（Python `spider/hddolby.py`）：API Key 与 Cookie 一起提交，下载地址直接带 `downhash`。

use mp_meta::identity::MediaType;
use mp_site::domain::extract_domain;
use mp_torrent::pyurl::{Netloc, urlsplit_raw};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use super::common::{self, ApiContext, failed, field, found, media_label, torrent};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::{SiteBody, SiteRequest};
use crate::module::SiteAccess;
use crate::value::{py_int, py_str, site_name, text, truthy};

const MOVIE: [i64; 2] = [401, 405];
const TV: [i64; 4] = [402, 403, 404, 405];
const ALL: [i64; 5] = [401, 402, 403, 404, 405];
const PAGE_SIZE: i64 = 100;

/// 高清杜比爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct HdDolby;

fn label(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "gf" => "官方",
        "gy" => "国语",
        "yy" => "粤语",
        "ja" => "日语",
        "ko" => "韩语",
        "zz" => "中文字幕",
        "jz" => "禁转",
        "xz" => "限转",
        "diy" => "DIY",
        "sf" => "首发",
        "yq" => "应求",
        "m0" => "零魔",
        "yc" => "原创",
        "gz" => "官字",
        "db" => "Dolby Vision",
        "hdr10" => "HDR10",
        "hdrm" => "HDR10+",
        "tx" => "特效",
        "lz" => "连载",
        "wj" => "完结",
        "hdrv" => "HDR Vivid",
        "hlg" => "HLG",
        "hq" => "高码率",
        "hfr" => "高帧率",
        _ => return None,
    })
}

struct Dolby {
    domain: String,
    api_url: String,
    /// 接口主机名，失败提示只展示它
    api_host: String,
    context: ApiContext,
    headers: Vec<(String, String)>,
}

impl Dolby {
    fn new(access: &SiteAccess, site: &Value) -> Self {
        let domain = site.get("domain").map_or("None".to_owned(), py_str);
        let host = extract_domain(text(site, "domain").as_deref()).unwrap_or_default();
        let api_url = common::base_url(site, "api_url", &format!("https://api.{host}/api/v1"));
        let api_host = urlsplit_raw(&api_url)
            .ok()
            .and_then(|parts| Netloc(parts.netloc.as_deref().unwrap_or("")).hostname())
            .unwrap_or_else(|| "None".to_owned());
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            (
                "Accept".to_owned(),
                "application/json, text/plain, */*".to_owned(),
            ),
        ];
        if let Some(key) = site.get("apikey").filter(|k| truthy(Some(k))) {
            headers.push(("x-api-key".to_owned(), py_str(key)));
        }
        Self {
            domain,
            api_url,
            api_host,
            context: ApiContext::new(access, site, 15),
            headers,
        }
    }

    fn request(&self, path: &str) -> SiteRequest {
        SiteRequest {
            headers: self.headers.clone(),
            ..self.context.request(format!("{}{path}", self.api_url), &[])
        }
    }

    fn unreachable(&self) -> String {
        format!(
            "HDDolby API 主机 {} 无法连接，请检查 API 地址及网络代理",
            self.api_host
        )
    }

    fn parse_item(&self, item: &Value) -> Option<Map<String, Value>> {
        let item = item.as_object()?;
        let category = item.get("category").and_then(Value::as_f64);
        #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
        let within = |ids: &[i64]| category.is_some_and(|c| ids.iter().any(|id| *id as f64 == c));
        let mtype = if within(&TV) {
            Some(MediaType::Tv)
        } else if within(&MOVIE) {
            Some(MediaType::Movie)
        } else {
            None
        };
        let labels: Vec<Value> = match item.get("tags") {
            None => Vec::new(),
            Some(tags) => tags
                .as_str()?
                .split(';')
                .filter_map(label)
                .map(Value::from)
                .collect(),
        };
        let (download, upload) = match item.get("promotion_time_type").and_then(Value::as_i64) {
            Some(2) => (0.0, 1.0),
            Some(3 | 4 | 6) => (1.0, 2.0),
            Some(5) => (0.5, 1.0),
            Some(7) => (0.3, 1.0),
            _ => (1.0, 1.0),
        };
        let id = py_str(&field(item, "id"));
        let hash = py_str(&field(item, "downhash"));
        let domain = &self.domain;
        Some(torrent([
            ("title", field(item, "name")),
            ("description", field(item, "small_descr")),
            (
                "enclosure",
                format!("{domain}download.php?id={id}&downhash={hash}").into(),
            ),
            ("pubdate", field(item, "added")),
            ("size", field(item, "size")),
            ("seeders", field(item, "seeders")),
            ("peers", field(item, "leechers")),
            ("grabs", field(item, "times_completed")),
            ("downloadvolumefactor", download.into()),
            ("uploadvolumefactor", upload.into()),
            ("freedate", field(item, "promotion_until")),
            (
                "page_url",
                format!("{domain}details.php?id={id}&hit=1").into(),
            ),
            ("labels", labels.into()),
            ("hit_and_run", parse_bool(item.get("hr")).into()),
            ("category", media_label(mtype).into()),
        ]))
    }
}

/// `text_tools.parse_bool`。
fn parse_bool(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n > 0.0),
        Some(Value::String(s)) => {
            matches!(s.to_lowercase().as_str(), "y" | "true" | "1" | "yes" | "on")
        }
        _ => false,
    }
}

fn categories(arguments: &SearchArguments) -> Result<Value, SearchFailure> {
    if let Some(cat) = arguments.cat.as_deref().filter(|c| !c.is_empty()) {
        return cat
            .split(',')
            .map(|part| py_int(&part.into()).map(Value::from))
            .collect();
    }
    Ok(match arguments.mtype {
        Some(MediaType::Tv) => json!(TV),
        Some(MediaType::Movie) => json!(MOVIE),
        _ => json!(ALL),
    })
}

impl SiteAdapter for HdDolby {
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
            let dolby = Dolby::new(access, site);
            let request = SiteRequest {
                post: true,
                cookie: text(site, "cookie"),
                body: SiteBody::Json(json!({
                    "keyword": arguments.keyword, "page_number": arguments.page,
                    "page_size": PAGE_SIZE, "categories": categories(arguments)?, "visible": 1,
                })),
                follow_redirects: true,
                ..dolby.request("/torrent/search")
            };
            let Some(response) = common::send(access, request).await else {
                tracing::warn!("{name} 搜索失败，{}", dolby.unreachable());
                return Ok(failed());
            };
            if response.status != 200 {
                tracing::warn!("{name} 搜索失败，错误码：{}", response.status);
                return Ok(failed());
            }
            let payload = common::json_object(&response)?;
            if let Some(error) = payload.get("error").filter(|e| truthy(Some(e))) {
                let error = error.as_object().ok_or_else(common::invalid_structure)?;
                tracing::warn!(
                    "{name} 搜索失败，错误信息：{}",
                    py_str(&field(error, "message"))
                );
                return Ok(failed());
            }
            match payload.get("data") {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| dolby.parse_item(item))
                    .collect::<Option<_>>()
                    .map(found)
                    .ok_or_else(common::invalid_structure),
                data if truthy(data) => Err(common::invalid_structure()),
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
            let dolby = Dolby::new(access, site);
            let Some(response) = common::send(access, dolby.request("/user/data")).await else {
                return Ok((false, dolby.unreachable()));
            };
            if response.status != 200 {
                return Ok((
                    false,
                    format!(
                        "HDDolby API 主机 {} 返回 HTTP {} {}",
                        dolby.api_host, response.status, response.reason
                    ),
                ));
            }
            let payload = common::json(&response).map_err(|e| e.message)?;
            let valid = payload.get("status").and_then(Value::as_f64) == Some(0.0);
            Ok(if valid {
                (true, "连接成功".to_owned())
            } else {
                (false, "APIKEY已过期".to_owned())
            })
        }))
    }
}
