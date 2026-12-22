//! 高清视界与可乐共用：用 API Key 访问、自行申请站点额度，出错时给出可以展示的说明。
//!
//! 说明里不带密钥；命中限流时让同站点后续请求一起冷却。

use mp_site::throttle::SiteRateConfig;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

use super::common::{self, ApiContext, failed_with, hide, is_rate_limited};
use crate::adapter::{AdapterSearch, SearchFailure};
use crate::http::SiteResponse;
use crate::module::{SiteAccess, rate_config};
use crate::value::{int, text_or_empty, truthy};

/// API 拒绝或响应无效的说明（Python `ValueError`）。
pub(crate) type Checked<T> = Result<T, String>;

/// 由站点配置得到的 API 访问上下文。
pub(crate) struct KeyedSite {
    pub name: String,
    /// 网页根地址，不带末尾斜杠
    pub site_url: String,
    /// API 根地址，不带末尾斜杠
    pub api_url: String,
    pub apikey: String,
    pub context: ApiContext,
    pub rate: SiteRateConfig,
}

impl KeyedSite {
    pub(crate) fn new(access: &SiteAccess, site: &Value, name: &str, site_url: &str) -> Self {
        let text = |key: &str| text_or_empty(site.get(key));
        let site_url = common::base_url(site, "domain", site_url);
        Self {
            name: Some(text("name"))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| name.to_owned()),
            api_url: common::base_url(site, "api_url", &format!("{site_url}/api/v1")),
            site_url,
            apikey: mp_config::py_strip(&text("apikey")).to_owned(),
            context: ApiContext::new(access, site, 15),
            rate: rate_config(site),
        }
    }

    /// 申请额度后请求 API；没有响应时为 `None`。
    pub(crate) async fn get(
        &self,
        access: &SiteAccess,
        path: &str,
        params: Vec<(String, String)>,
    ) -> Result<Option<SiteResponse>, String> {
        access.wait_for_site(&self.rate).await?;
        let mut request = self.context.request(
            format!("{}{path}", self.api_url),
            &[
                ("X-API-Key", &self.apikey),
                ("Accept", "application/json"),
                ("User-Agent", &self.context.ua),
            ],
        );
        request.params = params;
        Ok(common::send(access, request).await)
    }

    /// 把搜索响应的检查结果换成搜索结果：限流抛给调用方并让站点冷却，其余写进失败说明。
    pub(crate) fn settle(
        &self,
        access: &SiteAccess,
        result: Checked<AdapterSearch>,
    ) -> Result<AdapterSearch, SearchFailure> {
        result.or_else(|message| {
            let message = hide(&message, &self.apikey);
            if is_rate_limited(&message) {
                access.defer_site(&self.rate, &message);
                return Err(SearchFailure::rate_limited(message));
            }
            tracing::warn!("{} 搜索失败：{message}", self.name);
            Ok(failed_with(message))
        })
    }

    /// 没有填写密钥的搜索结果。
    pub(crate) fn missing_key(&self, hint: &str) -> AdapterSearch {
        tracing::warn!("{} {hint}", self.name);
        failed_with(hint)
    }

    /// 连接检测的结论。
    pub(crate) fn verdict(
        &self,
        access: &SiteAccess,
        result: Checked<(bool, String)>,
    ) -> (bool, String) {
        result.unwrap_or_else(|message| {
            access.defer_site(&self.rate, &message);
            (false, message)
        })
    }
}

/// 整数 ID、计数与字节数：只认十进制整数或其文本。
pub(crate) fn integer(value: Option<&Value>, minimum: i64, error: &str) -> Checked<i64> {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:0|[1-9][0-9]*)$").expect("正则合法"));
    let valid = match value {
        Some(Value::String(s)) => PATTERN.is_match(s),
        Some(Value::Number(n)) => n.is_i64() || n.is_u64(),
        _ => false,
    };
    int(value.filter(|_| valid))
        .filter(|n| *n >= minimum)
        .ok_or_else(|| error.to_owned())
}

/// `integer(value or 0)`。
pub(crate) fn integer_or_zero(value: Option<&Value>, error: &str) -> Checked<i64> {
    if truthy(value) {
        integer(value, 0, error)
    } else {
        Ok(0)
    }
}

/// 换票配方请求头里的密钥。
pub(crate) fn recipe_key(params: &Map<String, Value>) -> String {
    text_or_empty(params.get("header").and_then(|h| h.get("X-API-Key")))
}

/// 外部媒体身份：优先 `IMDb`，其次豆瓣。
pub(crate) fn media_identity(
    item: &Map<String, Value>,
    imdb: &Regex,
) -> Option<(&'static str, String)> {
    static DOUBAN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[1-9][0-9]*$").expect("正则合法"));
    let id = |key: &str, pattern: &Regex| {
        Some(text_or_empty(item.get(key))).filter(|id| pattern.is_match(id))
    };
    id("imdb_id", imdb)
        .map(|id| ("imdb", id))
        .or_else(|| id("douban_id", &DOUBAN).map(|id| ("douban", id)))
}
