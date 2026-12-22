//! 站点访问契约回放的替身：按到达顺序应答并记录请求的 HTTP、合成的资源包与浏览器。
//! `mp-api` 的接口契约测试也引用本文件。

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jiff::tz::TimeZone;
use mp_http::DetectMode;
use mp_meta::MediaType;
use mp_resource::service::SitesApi;
use mp_site::throttle::RequestRateLimiter;
use mp_site_access::connection::RenderRequest;
use mp_site_access::{
    AccessDeps, AccessSettings, AdapterRegistry, HttpError, SiteAccess, SiteBody, SiteBrowser,
    SiteHttp, SiteRequest, SiteResponse,
};
use mp_sitebridge::BridgeError;
use mp_torrent::helper::Sleeper;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

/// 不真正等待、只记录秒数的休眠。
#[derive(Debug, Default)]
pub struct FakeSleep(pub Mutex<Vec<u64>>);

impl Sleeper for FakeSleep {
    fn sleep(&self, seconds: u64) -> BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(seconds);
        Box::pin(async {})
    }
}

/// HTTP 替身。
#[derive(Debug, Default)]
pub struct FakeHttp {
    pub replies: Mutex<Vec<Value>>,
    /// 按地址应答（优先于 `replies`）；每个地址按到达顺序取，最后一项重复使用，没有登记的地址返回 404
    pub routes: Mutex<Map<String, Value>>,
    pub requests: Mutex<Vec<Value>>,
}

fn pairs(items: &[(String, String)]) -> Value {
    items.iter().map(|(k, v)| json!([k, v])).collect()
}

/// 与 Python 替身相同的请求记录：默认表单类型与空请求头不记录，请求头名小写。
fn record(request: &SiteRequest) -> Value {
    let mut headers = BTreeMap::new();
    let mut put = |name: &str, value: &str| {
        let default = name.eq_ignore_ascii_case("content-type")
            && value == "application/x-www-form-urlencoded; charset=UTF-8";
        if !value.is_empty() && !default {
            headers.insert(name.to_lowercase(), value.to_owned());
        }
    };
    if request.headers.is_empty() {
        put("user-agent", request.ua.as_deref().unwrap_or("").trim());
        put("referer", request.referer.as_deref().unwrap_or(""));
    }
    for (name, value) in request.headers.iter().chain(&request.extra_headers) {
        put(name, value);
    }
    let cookies: Map<String, Value> = request
        .cookie
        .as_deref()
        .filter(|c| !c.is_empty())
        .map(mp_http::cookie_parse)
        .into_iter()
        .flatten()
        .map(|(k, v)| (k, json!(v)))
        .collect();
    json!({
        "method": if request.post { "POST" } else { "GET" },
        "url": request.url,
        "params": pairs(&request.params),
        "headers": headers,
        "cookies": cookies,
        "proxy": request.proxy,
        "timeout": request.timeout.unwrap_or(20),
        "body": match &request.body {
            SiteBody::Empty => Value::Null,
            SiteBody::Form(items) => json!({"form": pairs(items)}),
            SiteBody::Json(value) => json!({"json": value}),
            SiteBody::Bytes(bytes) => json!({"bytes": String::from_utf8_lossy(bytes)}),
        },
        "redirects": request.follow_redirects,
    })
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

impl SiteHttp for FakeHttp {
    fn send(&self, request: SiteRequest) -> BoxFuture<'_, Result<SiteResponse, HttpError>> {
        self.requests.lock().unwrap().push(record(&request));
        let mut routes = self.routes.lock().unwrap();
        let reply = if routes.is_empty() {
            let mut replies = self.replies.lock().unwrap();
            if replies.is_empty() {
                json!({"status": 599, "headers": {}, "body": "no route"})
            } else {
                replies.remove(0)
            }
        } else {
            let query: Vec<String> = request
                .params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let url = if query.is_empty() {
                request.url.clone()
            } else {
                format!("{}?{}", request.url, query.join("&"))
            };
            match routes.get_mut(&url).and_then(Value::as_array_mut) {
                Some(replies) if replies.len() > 1 => replies.remove(0),
                Some(replies) => replies[0].clone(),
                None => json!({"status": 404, "headers": {}, "body": "no route"}),
            }
        };
        drop(routes);
        Box::pin(async move {
            if reply["fail"] == true {
                return Err(HttpError::NoResponse);
            }
            if reply["invalid"] == true {
                return Err(HttpError::Invalid);
            }
            let content = reply["body_hex"].as_str().map_or_else(
                || reply["body"].as_str().unwrap().as_bytes().to_vec(),
                unhex,
            );
            let status = u16::try_from(reply["status"].as_u64().unwrap()).unwrap();
            Ok(SiteResponse {
                status,
                reason: mp_http::StatusCode::from_u16(status)
                    .unwrap()
                    .canonical_reason()
                    .unwrap_or("")
                    .to_owned(),
                headers: reply["headers"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect(),
                text: String::from_utf8_lossy(&content).into_owned(),
                content,
            })
        })
    }
}

/// 资源包与浏览器替身。
#[derive(Debug, Default)]
pub struct FakeSites {
    pub indexers: Mutex<Map<String, Value>>,
    pub list: Mutex<Vec<Value>>,
    pub check: Mutex<(bool, String)>,
    pub checked: Mutex<Vec<String>>,
    pub rendered: Mutex<Option<String>>,
    pub renders: Mutex<Vec<Value>>,
}

impl SitesApi for FakeSites {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async { Ok(2) })
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        let indexer = self.indexers.lock().unwrap().get(domain).cloned();
        Box::pin(async move { Ok(indexer.unwrap_or(Value::Null)) })
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        let list = self.list.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn check<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        self.checked.lock().unwrap().push(domain.to_owned());
        let reply = self.check.lock().unwrap().clone();
        Box::pin(async move { Ok(reply) })
    }
    fn check_user<'a>(
        &'a self,
        _site: Option<&'a str>,
        _params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }
}

impl SiteBrowser for FakeSites {
    fn render(&self, request: RenderRequest) -> BoxFuture<'_, Result<Option<String>, String>> {
        self.renders.lock().unwrap().push(json!({
            "url": request.url, "cookie": request.cookie, "ua": request.ua,
            "proxy": request.proxy, "timeout": request.timeout,
        }));
        let rendered = self.rendered.lock().unwrap().clone();
        Box::pin(async move { Ok(rendered) })
    }
}

/// 契约文件记录的部署配置。
pub fn settings(contract: &Value) -> AccessSettings {
    let text = |key: &str| contract[key].as_str().map(str::to_owned);
    AccessSettings {
        site_user_agent: text("site_user_agent"),
        user_agent: text("user_agent").unwrap_or_default(),
        normal_user_agent: text("normal_user_agent").unwrap_or_default(),
        proxy: text("proxy"),
        detect: DetectMode::Performance,
        site_message: true,
    }
}

/// 用替身组合站点访问；`limiter` 决定站点额度是否延续。
pub fn access(
    pool: PgPool,
    http: Arc<FakeHttp>,
    sites: Arc<FakeSites>,
    limiter: Arc<RequestRateLimiter>,
    settings: AccessSettings,
) -> SiteAccess {
    SiteAccess::new(AccessDeps {
        sites: Some(Arc::clone(&sites) as Arc<dyn SitesApi>),
        pool,
        http,
        browser: sites,
        adapters: AdapterRegistry::default(),
        limiter,
        tz: TimeZone::system(),
        settings: Arc::new(move || settings.clone()),
        sleeper: Arc::new(FakeSleep::default()),
    })
}

/// 限流说明里的墙上时间写成占位。
pub fn mask_time(text: &str) -> String {
    match (text.find("（约 "), text.find(" 后可再访问")) {
        (Some(start), Some(end)) => {
            format!("{}<HH:MM>{}", &text[..start + "（约 ".len()], &text[end..])
        }
        _ => text.to_owned(),
    }
}

/// 站点访问统计表的内容。
pub async fn statistics(pool: &PgPool) -> Value {
    let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT domain, success::int8, fail::int8, lst_state::int8 FROM sitestatistic ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(domain, success, fail, state)| {
            json!({"domain": domain, "success": success, "fail": fail, "lst_state": state})
        })
        .collect()
}

/// 逐项比较并汇总差异。
#[derive(Default)]
pub struct Diff(Vec<String>);

impl Diff {
    pub fn eq(&mut self, label: &str, want: &Value, got: &Value) {
        if want != got {
            self.0.push(format!("{label}\n  期望 {want}\n  实际 {got}"));
        }
    }
    pub fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} 处与 Python 契约不一致：\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

/// 执行一次搜索，结果写成契约的形状。
pub async fn search(access: &SiteAccess, site: &Value, call: &Value) -> Value {
    let mtype = call["mtype"].as_str().map(|m| match m {
        "movie" => MediaType::Movie,
        _ => MediaType::Tv,
    });
    let report = access
        .search_torrents(
            site,
            call["keyword"].as_str(),
            mtype,
            call["cat"].as_str(),
            call["page"].as_i64().unwrap_or(0),
        )
        .await;
    let now = jiff::Timestamp::now();
    let tz = access.tz().clone();
    let torrents: Vec<Value> = report
        .torrents
        .iter()
        .map(|torrent| {
            let mut fields =
                mp_download::submission::TorrentInfo::from_dict(torrent).to_dict(now, &tz);
            fields.shift_remove("freedate_diff");
            Value::Object(fields)
        })
        .collect();
    json!({
        "torrents": torrents,
        "attempted": report.attempted,
        "outcome": report.outcome.as_str(),
        "error": report.error.map(|e| mask_time(&e)),
        "raw_count": report.raw_count,
        "has_more": report.has_more,
    })
}
