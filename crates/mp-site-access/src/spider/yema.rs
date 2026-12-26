//! `YemaPT`（Python `spider/yema.py`）：开放 API，分类参数不支持多选，逐分类查询后合并。

use std::collections::HashSet;

use mp_meta::identity::MediaType;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use super::common::{
    self, ApiContext, base_url, failed, field, found, invalid_structure, media_label, recipe,
    torrent,
};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::{SiteBody, SiteRequest, SiteResponse};
use crate::module::SiteAccess;
use crate::time::{normalize_datetime, now};
use crate::value::{py_int, py_str, text, text_or_empty, truthy};

/// 开放 API 用更大的分页容量时会返回空结果。
const SIZE: i64 = 40;
const MOVIE: [i64; 1] = [4];
const TV: [i64; 6] = [5, 6, 13, 14, 15, 17];
const LABELS: [&str; 12] = [
    "禁转",
    "首发",
    "官方",
    "自制",
    "国语",
    "中字",
    "粤语",
    "英字",
    "HDR10",
    "杜比视界",
    "分集",
    "完结",
];
const ACCEPT: &str = "application/json, text/plain, */*";
const INVALID_KEY: &str = "AuthKey 已过期或无效";

/// `YemaPT` 爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct Yema;

/// 标签 ID（只认文本 `"1"`–`"12"`）对应的名称。
fn label(id: &str) -> Option<&'static str> {
    let index: usize = id.parse().ok()?;
    (index.to_string() == id)
        .then(|| LABELS.get(index.checked_sub(1)?).copied())
        .flatten()
}

fn labels(value: Option<&Value>) -> Result<Value, SearchFailure> {
    Ok(match value {
        // Python 用元素查字典，列表与对象不可哈希，为异常。
        Some(Value::Array(ids)) if ids.iter().any(|id| id.is_array() || id.is_object()) => {
            return Err(invalid_structure());
        }
        Some(Value::Array(ids)) => ids.iter().filter_map(|id| label(id.as_str()?)).collect(),
        // Python 遍历对象的键与文本的字符。
        Some(Value::Object(ids)) => ids.keys().filter_map(|id| label(id)).collect(),
        Some(Value::String(ids)) => ids.chars().filter_map(|c| label(&c.to_string())).collect(),
        value if truthy(value) => return Err(invalid_structure()),
        _ => Value::Array(Vec::new()),
    })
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
        let name = text_or_empty(site.get("name"));
        Self {
            context: ApiContext::new(access, site, 15),
            name: if name.is_empty() {
                "YemaPT".to_owned()
            } else {
                name
            },
            url: base_url(site, "domain", "https://www.yemapt.org/"),
            key: text_or_empty(site.get("apikey")),
        }
    }

    fn post(&self, path: &str, body: Value) -> SiteRequest {
        SiteRequest {
            post: true,
            body: SiteBody::Json(body),
            ..self.context.request(
                format!("{}/openApi/{path}", self.url),
                &[
                    ("Authorization", &self.key),
                    ("Content-Type", "application/json"),
                    ("Accept", ACCEPT),
                    ("User-Agent", &self.context.ua),
                ],
            )
        }
    }

    fn recipe(&self, id: &Value) -> String {
        let config = json!({
            "method": "post",
            "cookie": false,
            "header": {"Authorization": self.key, "Accept": "application/json"},
            "params": {"id": id},
            "proxy": self.context.use_proxy,
            "success": "success",
            "result": "data",
            "result_base_url": self.url,
            "result_path": "api/torrent/download1",
            "result_query_param": "token",
        });
        recipe(
            &config,
            &format!("{}/openApi/torrent/generateDownloadKey.json", self.url),
        )
    }

    fn parse_item(
        &self,
        access: &SiteAccess,
        item: &Map<String, Value>,
    ) -> Result<Option<Map<String, Value>>, SearchFailure> {
        let is = |ids: &[i64]| {
            let value = item.get("categoryId").and_then(Value::as_f64);
            #[allow(clippy::cast_precision_loss)]
            ids.iter().any(|id| value == Some(*id as f64))
        };
        let mtype = if is(&TV) {
            Some(MediaType::Tv)
        } else {
            is(&MOVIE).then_some(MediaType::Movie)
        };
        let labels = labels(item.get("tagList"))?;
        let id = match item.get("id") {
            Some(id) if id.is_i64() || id.is_u64() || id.is_boolean() => id,
            _ => return Ok(None),
        };
        let date = |name: &str| normalize_datetime(item.get(name), now(access.tz()), access.tz());
        let download = match text_or_empty(item.get("downloadPromotion")).as_str() {
            "free" => 0.0,
            "half" => 0.5,
            _ => 1.0,
        };
        let upload = match text_or_empty(item.get("uploadPromotion")).as_str() {
            "one_half" => 1.5,
            "double_upload" => 2.0,
            _ => 1.0,
        };
        Ok(Some(torrent([
            ("title", field(item, "showName")),
            ("description", field(item, "shortDesc")),
            ("enclosure", self.recipe(id).into()),
            ("pubdate", date("listingTime")),
            ("size", field(item, "fileSize")),
            ("seeders", field(item, "seedNum")),
            ("peers", field(item, "leechNum")),
            ("grabs", field(item, "completedNum")),
            ("downloadvolumefactor", download.into()),
            ("uploadvolumefactor", upload.into()),
            ("freedate", date("downloadPromotionEndTime")),
            (
                "page_url",
                format!("{}/#/torrent/detail/{}/", self.url, py_str(id)).into(),
            ),
            ("labels", labels),
            ("hit_and_run", truthy(item.get("hrPunishEnable")).into()),
            ("category", media_label(mtype).into()),
        ])))
    }

    /// 解析一个分类的响应；请求失败为 `None`。
    fn parse_response(
        &self,
        access: &SiteAccess,
        response: Option<&SiteResponse>,
    ) -> Result<Option<Vec<Map<String, Value>>>, SearchFailure> {
        let name = &self.name;
        let Some(response) = response else {
            tracing::warn!("{name} 搜索失败，无法连接开放 API");
            return Ok(None);
        };
        if response.status != 200 {
            tracing::warn!("{name} 搜索失败，HTTP 错误码：{}", response.status);
            return Ok(None);
        }
        let Some(payload) = common::json_or_none(response) else {
            tracing::warn!("{name} 搜索响应不是有效 JSON");
            return Ok(None);
        };
        if !truthy(payload.get("success")) {
            let message = text_or_empty(payload.get("errorMessage"));
            tracing::warn!("{name} 搜索失败：{message}");
            return Ok(None);
        }
        let Some(Value::Array(items)) = payload.get("data") else {
            tracing::warn!("{name} 搜索响应 data 不是数组");
            return Ok(None);
        };
        items
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|item| self.parse_item(access, item).transpose())
            .collect::<Result<_, _>>()
            .map(Some)
    }

    /// 旧 Cookie 会话检测。
    async fn test_cookie(
        &self,
        access: &SiteAccess,
        site: &Value,
    ) -> Result<(bool, String), String> {
        let request = SiteRequest {
            cookie: text(site, "cookie"),
            ..self.context.request(
                format!("{}/api/consumer/fetchSelfDetail", self.url),
                &[
                    ("User-Agent", &self.context.ua),
                    ("Content-Type", "application/json"),
                    ("Accept", ACCEPT),
                ],
            )
        };
        let payload = match checked_json(access, request).await? {
            Ok(payload) => payload,
            Err(message) => return Ok((false, message)),
        };
        Ok(if truthy(payload.get("success")) {
            (true, "连接成功".to_owned())
        } else {
            (false, "Cookie已过期".to_owned())
        })
    }
}

/// 请求并解析 JSON；内层 `Err` 为连接或状态码说明，外层 `Err` 为正文不是 JSON。
async fn checked_json(
    access: &SiteAccess,
    request: SiteRequest,
) -> Result<Result<Value, String>, String> {
    let Some(response) = common::send(access, request).await else {
        return Ok(Err("无法打开网站！".to_owned()));
    };
    if response.status != 200 {
        return Ok(Err(format!(
            "错误：{} {}",
            response.status, response.reason
        )));
    }
    common::json(&response).map(Ok).map_err(|e| e.message)
}

fn category_ids(arguments: &SearchArguments) -> Result<Vec<Option<i64>>, SearchFailure> {
    if let Some(cat) = arguments.cat.as_deref().filter(|c| !c.is_empty()) {
        return cat
            .split(',')
            .map(|id| py_int(&id.into()).map(Some))
            .collect();
    }
    Ok(match arguments.mtype {
        Some(MediaType::Movie) => MOVIE.map(Some).to_vec(),
        Some(MediaType::Tv) => TV.map(Some).to_vec(),
        _ => vec![None],
    })
}

impl SiteAdapter for Yema {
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
                tracing::warn!("{} 未配置 API AuthKey", api.name);
                return Ok(failed());
            }
            let mut responses = Vec::new();
            for category in category_ids(arguments)? {
                let mut body = json!({
                    "pageParam": {"current": arguments.page + 1, "pageSize": SIZE},
                    "sorter": {},
                });
                if let Some(keyword) = arguments.keyword.as_deref().filter(|k| !k.is_empty()) {
                    body["keyword"] = keyword.into();
                }
                if let Some(category) = category {
                    body["categoryId"] = category.into();
                }
                let request = SiteRequest {
                    follow_redirects: true,
                    ..api.post("torrent/fetchOpenTorrentList.json", body)
                };
                responses.push(common::send(access, request).await);
            }
            let mut any = false;
            let mut seen = HashSet::new();
            let mut torrents = Vec::new();
            for response in &responses {
                let Some(results) = api.parse_response(access, response.as_ref())? else {
                    continue;
                };
                any = true;
                torrents.extend(
                    results
                        .into_iter()
                        .filter(|torrent| seen.insert(torrent["page_url"].to_string())),
                );
            }
            Ok(if any { found(torrents) } else { failed() })
        })
    }

    /// 只有没填 `AuthKey`、改用旧 Cookie 检测时才核对了 Cookie。
    fn verifies_cookie(&self, access: &SiteAccess, site: &Value) -> bool {
        Api::new(access, site).key.is_empty() && truthy(site.get("legacy_cookie_test"))
    }

    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let api = Api::new(access, site);
            if api.key.is_empty() {
                if truthy(site.get("legacy_cookie_test")) {
                    return api.test_cookie(access, site).await;
                }
                return Ok((false, "未配置 AuthKey".to_owned()));
            }
            let request = api.post("user/fetchBasicInfo.json", json!({}));
            let payload = match checked_json(access, request).await? {
                Ok(payload) => payload,
                Err(message) => return Ok((false, message)),
            };
            let id = payload
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| data.get("id"));
            if truthy(payload.get("success")) && truthy(id) {
                return Ok((true, "连接成功".to_owned()));
            }
            let message = text_or_empty(payload.get("errorMessage"));
            Ok((
                false,
                if message.is_empty() {
                    INVALID_KEY.to_owned()
                } else {
                    message
                },
            ))
        }))
    }
}
