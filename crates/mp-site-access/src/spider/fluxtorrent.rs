//! `FluxTorrent` 建站系统（Python `spider/fluxtorrent.py`）：只访问 `NexusPHP` 字段口径的兼容层接口，自行申请站点额度。

use mp_meta::identity::MediaType;
use mp_site::throttle::SiteRateConfig;
use mp_torrent::resource::resolve_site_user_agent;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};

use super::common::{self, ApiContext, failed, field, found, json_or_none, torrent};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::SiteResponse;
use crate::module::{AccessSettings, SiteAccess, rate_config};
use crate::time::format_timestamp;
use crate::value::{int_or_zero, py_str, text, text_or_empty, truthy};

const PREFIX: &str = "/api/v1/compat/nexusphp";
const PAGE_SIZE: i64 = 50;
/// 网关偶发 503 时只读请求的退避秒数。
const RETRIES: [u64; 2] = [3, 6];

/// `FluxTorrent` 兼容层爬虫。
#[derive(Debug, Clone, Copy, Default)]
pub struct FluxTorrent;

pub(crate) struct FluxSite {
    pub name: String,
    pub url: String,
    pub token: String,
    pub context: ApiContext,
    pub rate: SiteRateConfig,
}

fn or_default(text: String, default: &str) -> String {
    if text.is_empty() {
        default.to_owned()
    } else {
        text
    }
}

fn first_text(site: &Value, keys: [&str; 2]) -> String {
    let value = or_default(
        text_or_empty(site.get(keys[0])),
        &text_or_empty(site.get(keys[1])),
    );
    mp_config::py_strip(&value).to_owned()
}

/// 站点根地址，不带末尾斜杠；没有协议时补 `https://`。
fn site_base_url(site: &Value) -> String {
    let mut url = first_text(site, ["url", "domain"]);
    if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
        url = format!("https://{}", url.trim_start_matches('/'));
    }
    url.trim_end_matches('/').to_owned()
}

/// 网关会拒绝宿主默认标识：站点没有单独配置时先用通用站点配置，再回退浏览器标识。
fn user_agent(settings: &AccessSettings, ua: Option<&str>) -> String {
    resolve_site_user_agent(
        ua,
        settings.site_user_agent.as_deref(),
        &settings.normal_user_agent,
        Some(&settings.user_agent),
    )
}

impl FluxSite {
    pub(crate) fn new(access: &SiteAccess, site: &Value) -> Self {
        let url = site_base_url(site);
        let mut context = ApiContext::new(access, site, 30);
        context.ua = user_agent(&access.settings(), text(site, "ua").as_deref());
        Self {
            name: or_default(text_or_empty(site.get("name")), "FluxTorrent"),
            token: first_text(site, ["apikey", "token"]),
            context,
            rate: SiteRateConfig {
                domain: Some(url.clone()),
                ..rate_config(site)
            },
            url,
        }
    }

    /// 每次请求都申请额度；503 最多再试两次。
    pub(crate) async fn get(
        &self,
        access: &SiteAccess,
        path: &str,
        params: &[(String, String)],
    ) -> Result<Option<SiteResponse>, String> {
        let mut retries = RETRIES.iter();
        loop {
            access.wait_for_site(&self.rate).await?;
            let mut request = self.context.request(
                format!("{}{path}", self.url),
                &[
                    ("Authorization", &format!("Token {}", self.token)),
                    ("Accept", "application/json"),
                    ("User-Agent", &self.context.ua),
                ],
            );
            request.params = params.to_vec();
            let response = common::send(access, request).await;
            match (&response, retries.next()) {
                (Some(r), Some(seconds)) if r.status == 503 => access.sleep(*seconds).await,
                _ => return Ok(response),
            }
        }
    }

    /// 响应信封中的业务数据；失败时写日志并返回 `None`。
    fn data(&self, response: Option<&SiteResponse>) -> Option<Map<String, Value>> {
        let name = &self.name;
        let Some(response) = response else {
            tracing::warn!("{name} 搜索失败：站点无响应");
            return None;
        };
        let Some(payload) = json_or_none(response) else {
            tracing::warn!(
                "{name} 搜索失败：响应不是 JSON（状态码 {}）",
                response.status
            );
            return None;
        };
        let Value::Object(mut payload) = payload else {
            tracing::warn!("{name} 搜索失败：响应结构异常");
            return None;
        };
        if !is_zero(payload.get("code")) {
            tracing::warn!(
                "{name} 搜索失败：接口返回 {} {}",
                py_str(&field(&payload, "code")),
                text_or_empty(payload.get("message"))
            );
            return None;
        }
        match payload.shift_remove("data") {
            Some(Value::Object(data)) => Some(data),
            _ => None,
        }
    }

    fn parse_item(
        &self,
        access: &SiteAccess,
        item: &Map<String, Value>,
    ) -> Result<Map<String, Value>, SearchFailure> {
        let id = py_str(&field(item, "id"));
        let (download, upload) = match mp_config::py_strip(&text_or_empty(item.get("promotion"))) {
            "free" => (0.0, 1.0),
            "x2free" => (0.0, 2.0),
            "half" => (0.5, 1.0),
            "x2half" => (0.5, 2.0),
            "x2" => (1.0, 2.0),
            "p30" => (0.3, 1.0),
            _ => (1.0, 1.0),
        };
        let mut labels = Vec::new();
        let promotion = text_or_empty(item.get("promotion_name"));
        if !mp_config::py_strip(&promotion).is_empty() {
            labels.push(Value::from(mp_config::py_strip(&promotion)));
        }
        if item.get("official") == Some(&Value::Bool(true)) {
            labels.push("官方".into());
        }
        let url = &self.url;
        Ok(torrent([
            ("title", field(item, "name")),
            ("description", field(item, "small_descr")),
            (
                "enclosure",
                format!("{url}{PREFIX}/download.php?id={id}&apikey={}", self.token).into(),
            ),
            ("pubdate", format_timestamp(item.get("added"), access.tz())),
            ("size", int_or_zero(item.get("size"))?.into()),
            ("seeders", int_or_zero(item.get("seeders"))?.into()),
            ("peers", int_or_zero(item.get("leechers"))?.into()),
            ("grabs", int_or_zero(item.get("completed"))?.into()),
            ("downloadvolumefactor", download.into()),
            ("uploadvolumefactor", upload.into()),
            ("page_url", format!("{url}/torrent/{id}").into()),
            ("labels", labels.into()),
            ("category", media_type(item).into()),
        ]))
    }
}

/// Python `value == 0`。
pub(crate) fn is_zero(code: Option<&Value>) -> bool {
    match code {
        Some(Value::Bool(flag)) => !flag,
        Some(code) => code.as_f64() == Some(0.0),
        None => false,
    }
}

/// 分类的媒体类型：标准号优先，其次分类名；都不认识时用站内分类名。
fn media_type(item: &Map<String, Value>) -> String {
    let category = text_or_empty(item.get("category_name"));
    let category = mp_config::py_strip(&category);
    let mtype = match item.get("category_newznab").and_then(Value::as_i64) {
        Some(2000 | 2010 | 2030 | 2040 | 2045) => MediaType::Movie,
        Some(5000 | 5030 | 5040 | 5060 | 5070 | 5080 | 5090) => MediaType::Tv,
        Some(7000 | 7010 | 7020 | 7030) => MediaType::Collection,
        _ => match category {
            "电影" => MediaType::Movie,
            "电视剧" | "短剧" | "综艺" | "动漫" | "纪录片" => MediaType::Tv,
            "有声书" | "电子书" => MediaType::Collection,
            "" => MediaType::Unknown,
            _ => return category.to_owned(),
        },
    };
    mtype.as_str().to_owned()
}

/// 用户接口响应的检测结论。
fn check_user(response: Option<&SiteResponse>) -> (bool, String) {
    let Some(response) = response else {
        return (false, "无法连接 FluxTorrent 兼容层接口".to_owned());
    };
    let payload = json_or_none(response).filter(Value::is_object);
    let message = payload
        .as_ref()
        .map(|p| text_or_empty(p.get("message")))
        .unwrap_or_default();
    if response.status != 200 {
        let status = response.status;
        return if message.is_empty() {
            (false, format!("错误：{status} {}", response.reason))
        } else {
            (
                false,
                format!("开放 API Token 无效：{message}（HTTP {status}）"),
            )
        };
    }
    match payload {
        None => (false, "站点未返回 FluxTorrent 兼容层响应".to_owned()),
        Some(p) if is_zero(p.get("code")) && p.get("data").is_some_and(Value::is_object) => {
            (true, "连接成功".to_owned())
        }
        Some(_) => (false, or_default(message, "开放 API Token 无效或已过期")),
    }
}

impl SiteAdapter for FluxTorrent {
    fn manages_request_throttle(&self) -> bool {
        true
    }

    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        Some(PAGE_SIZE)
    }

    fn user_agent(&self, settings: &AccessSettings, site_ua: Option<&str>) -> Option<String> {
        Some(user_agent(settings, site_ua))
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let site = FluxSite::new(access, site);
            if site.token.is_empty() {
                tracing::warn!("{} 未配置开放 API 令牌", site.name);
                return Ok(failed());
            }
            let mut params = vec![
                ("page".to_owned(), (arguments.page + 1).to_string()),
                ("pagesize".to_owned(), PAGE_SIZE.to_string()),
            ];
            if let Some(keyword) = arguments.keyword.as_ref().filter(|k| !k.is_empty()) {
                params.push(("keyword".to_owned(), keyword.clone()));
            }
            let response = site
                .get(access, &format!("{PREFIX}/torrents.json"), &params)
                .await
                .map_err(SearchFailure::rate_limited)?;
            let Some(data) = site.data(response.as_ref()) else {
                return Ok(failed());
            };
            let items = match data.get("items") {
                Some(Value::Array(items)) => items.as_slice(),
                items if truthy(items) => return Err(common::invalid_structure()),
                _ => &[],
            };
            items
                .iter()
                .filter_map(Value::as_object)
                .map(|item| site.parse_item(access, item))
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
            let site = FluxSite::new(access, site);
            if site.token.is_empty() {
                return Ok((false, "未配置开放 API Token（fxo_ 开头）".to_owned()));
            }
            let response = site
                .get(access, &format!("{PREFIX}/user.json"), &[])
                .await?;
            Ok(check_user(response.as_ref()))
        }))
    }
}
