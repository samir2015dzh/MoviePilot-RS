//! 签到或登录一个站点。
//!
//! 签到：有专用签到的走专用签到，其余有 Cookie 的打开 `attendance.php`；没有 Cookie 的只检测 API 能不能登录。没有得到明确的结果时
//! 再打开首页，确认至少登录过。

use mp_site::domain::site_domain;
use mp_torrent::pyurl::urljoin;
use serde_json::{Value, json};
use tokio::time::Instant;
use tracing::{error, info, warn};

use super::sites::{Handler, TOO_EARLY, Visitor};
use crate::SigninHost;
use crate::evidence::{
    has_login_evidence, has_login_form, has_signin_evidence, is_challenge_page, merge_failures,
};
use crate::web::{Site, Visit};
use mp_site_access::SiteAccess;

/// Cookie 失效的说法。
const EXPIRED: &str = "Cookie已失效";
/// Cookie 失效时告诉所有者怎么办。
pub(super) const RENEW: &str = "Cookie 已失效的站点请用 CookieCloud 同步，或手动更新 Cookie。";

/// 一个站点的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SiteResult {
    pub(super) name: String,
    pub(super) message: String,
    /// 确认完成：签到成功或今日已签到；登录任务则是登录成功。
    pub(super) success: bool,
    /// 确认处于登录状态。
    pub(super) logged_in: bool,
    /// 还没到能签到的时间，稍后要再来。
    pub(super) early: bool,
}

impl SiteResult {
    fn new(site: &Site, message: impl Into<String>, success: bool, logged_in: bool) -> Self {
        Self {
            name: site.name.clone(),
            message: message.into(),
            success,
            logged_in,
            early: false,
        }
    }

    /// 至少确认了登录。
    pub(super) const fn completed(&self) -> bool {
        self.success || self.logged_in
    }

    /// 说明里写着 Cookie 失效。
    pub(super) fn expired(&self) -> bool {
        !self.completed() && self.message.contains(EXPIRED)
    }

    /// 历史里的样子。
    pub(super) fn to_history(&self) -> Value {
        json!({"success": self.success, "message": self.message, "logged_in": self.logged_in})
    }

    /// 历史里的结果。
    pub(super) fn from_history(name: &str, saved: &Value) -> Self {
        Self {
            name: name.to_owned(),
            message: saved["message"].as_str().unwrap_or_default().to_owned(),
            success: saved["success"] == true,
            logged_in: saved["logged_in"] == true,
            early: false,
        }
    }
}

/// 失败的说明里一定带着“失败”，不能被当成成功。
fn failed(action: &str, message: &str) -> String {
    let message = mp_config::py_strip(message);
    if message.is_empty() {
        format!("{action}失败，未返回可确认的结果")
    } else if message.contains("失败") {
        message.to_owned()
    } else {
        format!("{action}失败：{message}")
    }
}

/// 打不开或看不了的页面是什么问题；能看的返回内容。
fn readable(visit: Visit) -> Result<String, String> {
    match visit {
        Visit::Unreachable => Err("，无法打开网站！".to_owned()),
        Visit::Blocked => {
            Err("，站点被Cloudflare防护，请打开站点的「用 FlareSolverr 打开」".to_owned())
        }
        Visit::Status(status) => Err(format!("，状态码：{status}！")),
        Visit::NoSolver(reason) => Err(format!("：{reason}！")),
        Visit::Page { away: true, .. } => {
            Err("，网站跳转到了别的地址，没有带上 Cookie，请核对站点地址".to_owned())
        }
        Visit::Page { html, .. } if html.is_empty() => Err("，站点返回空页面".to_owned()),
        Visit::Page { html, .. } if is_challenge_page(&html) => {
            Err("，无法通过Cloudflare！".to_owned())
        }
        Visit::Page { html, .. } => Ok(html),
    }
}

/// 访问站点要用的东西。
pub(super) struct Caller<'a> {
    pub(super) host: &'a dyn SigninHost,
    pub(super) access: &'a SiteAccess,
    pub(super) hour: i8,
}

impl Caller<'_> {
    /// 签到，并记入站点访问统计。
    pub(super) async fn sign(&self, site: &Site) -> SiteResult {
        let started = Instant::now();
        let mut result = self.sign_once(site).await;
        result.message = site.clean(&result.message);
        self.record(site, result.completed(), started).await;
        result
    }

    /// 登录，并记入站点访问统计。
    pub(super) async fn login(&self, site: &Site) -> SiteResult {
        let started = Instant::now();
        let mut result = self.login_once(site).await;
        result.message = site.clean(&result.message);
        self.record(site, result.success, started).await;
        result
    }

    async fn record(&self, site: &Site, success: bool, started: Instant) {
        let domain = site_domain(Some(&site.url)).unwrap_or_default();
        let seconds = i64::try_from(started.elapsed().as_secs()).unwrap_or(i64::MAX);
        self.access
            .record_statistic(&domain, success, seconds)
            .await;
    }

    async fn sign_once(&self, site: &Site) -> SiteResult {
        let mut early = false;
        let result = if let Some(handler) = Handler::of(&site.url) {
            let (host, access, hour) = (self.host, self.access, self.hour);
            let visitor = Visitor {
                host,
                access,
                site,
                hour,
            };
            match handler.sign(&visitor).await {
                Ok(message) => SiteResult::new(site, message, true, true),
                Err(reason) => {
                    early = reason == TOO_EARLY;
                    error!("{} {}", site.name, site.clean(&reason));
                    SiteResult::new(site, failed("签到", &reason), false, false)
                }
            }
        } else {
            if site.cookie.is_empty()
                && let Some(login) = self.api(site).await
            {
                // 没有 Cookie 就签不了到，检测的结果已经是登录的结果，不用再看首页。
                let message = if login.logged_in {
                    "登录成功，签到未确认".to_owned()
                } else {
                    login.message.replacen("模拟登录失败", "签到失败", 1)
                };
                return SiteResult::new(site, message, false, login.logged_in);
            }
            self.attend(site).await
        };
        if result.completed() {
            return result;
        }
        let login = self.login_once(site).await;
        let mut result = if login.success {
            info!(
                "{} 已确认登录，原签到结果：{}",
                site.name,
                site.clean(&result.message)
            );
            SiteResult::new(site, "登录成功，签到未确认", false, true)
        } else {
            let reason = merge_failures(&[&result.message, &login.message]);
            SiteResult::new(site, format!("签到失败，{reason}"), false, false)
        };
        result.early = early;
        result
    }

    /// 通用签到：打开 `attendance.php`，看页面有没有明确的完成提示。
    async fn attend(&self, site: &Site) -> SiteResult {
        let fail = |reason: &str| SiteResult::new(site, format!("签到失败{reason}"), false, false);
        if site.url.is_empty() || site.cookie.is_empty() {
            warn!("未配置 {} 的站点地址或Cookie，无法签到", site.name);
            return fail("，未配置站点地址或Cookie");
        }
        let url = if site.url.contains("attendance.php") {
            Ok(site.url.clone())
        } else {
            urljoin(&site.url, "attendance.php")
        };
        let Ok(url) = url else {
            return fail("，站点地址无效");
        };
        info!("开始站点签到：{}，地址：{}...", site.name, site.clean(&url));
        let page = match readable(site.visit(self.access, &url).await) {
            Ok(page) => page,
            Err(reason) => return fail(&reason),
        };
        if !has_login_evidence(&page) {
            fail("，未识别到登录状态")
        } else if has_signin_evidence(&page) {
            info!("{} 签到成功，已确认站点返回的签到状态", site.name);
            SiteResult::new(site, "签到成功", true, true)
        } else {
            info!("{} 登录成功，签到未确认", site.name);
            SiteResult::new(site, "登录成功，签到未确认", false, true)
        }
    }

    /// 确认登录：站点有 API 检测的用它，其余打开首页。
    async fn login_once(&self, site: &Site) -> SiteResult {
        if let Some(result) = self.api(site).await {
            return result;
        }
        match self.home(site).await {
            Ok(()) => SiteResult::new(site, "模拟登录成功", true, true),
            Err(reason) => SiteResult::new(site, format!("模拟登录失败{reason}"), false, false),
        }
    }

    /// 宿主的专站连接检测；没有专站检测的返回 `None`。
    async fn api(&self, site: &Site) -> Option<SiteResult> {
        let mut raw = site.raw.clone();
        if !site.url.is_empty() {
            raw["domain"] = json!(site.url);
        }
        raw["ua"] = json!(site.ua);
        let message = match self.access.test_adapter(&raw).await {
            Ok(None) => return None,
            Ok(Some((true, _))) => return Some(SiteResult::new(site, "模拟登录成功", true, true)),
            Ok(Some((false, message))) => failed("模拟登录", &message),
            Err(cause) if cause.is_empty() => "模拟登录失败，站点 API 检测异常".to_owned(),
            Err(cause) => format!("模拟登录失败，{cause}"),
        };
        Some(SiteResult::new(site, message, false, false))
    }

    async fn home(&self, site: &Site) -> Result<(), String> {
        if site.url.is_empty() || site.cookie.is_empty() {
            warn!("未配置 {} 的站点地址或Cookie，无法登录", site.name);
            return Err("，未配置站点地址或Cookie".to_owned());
        }
        let url = if site.url.contains("attendance.php") {
            urljoin(&site.url, "./").map_err(|_| "，站点地址无效".to_owned())?
        } else {
            site.url.clone()
        };
        info!(
            "开始站点模拟登录：{}，地址：{}...",
            site.name,
            site.clean(&url)
        );
        let page = readable(site.visit(self.access, &url).await)?;
        if has_login_evidence(&page) {
            info!("{} 模拟登录成功", site.name);
            Ok(())
        } else if has_login_form(&page) {
            Err(format!("，{EXPIRED}"))
        } else {
            Err("，未识别到登录状态".to_owned())
        }
    }
}
