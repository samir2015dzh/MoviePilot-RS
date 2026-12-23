//! 天空：取验证码图片识别后提交。站点明确说验证码不对时才换一张图重来，最多提交三次；其他结果一律不再提交。

use std::sync::Arc;
use std::time::Duration;

use mp_site_access::browser::captcha_port;
use mp_site_access::http::{RedirectPolicy, open_get};
use mp_site_access::{HttpError, SiteHttp, SiteRequest, SiteResponse};
use mp_sitebridge::browser::{CaptchaPort, CaptchaRequest};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};
use tokio::time::Instant;
use tracing::{info, warn};

use super::{ALREADY, EXPIRED, NO_REPLY, Outcome, SIGNED, Visitor};
use crate::evidence::{collapse, is_challenge_page, shows};
use crate::web::SHORT_TIMEOUT;

/// 整个过程最少给这么多秒，站点设了更长的超时则跟着放宽。
const BUDGET: u64 = 90;
/// 最多提交几次，也是最多换几张图。
const SUBMITS: usize = 3;
/// 一张图最多识别几次。
const READS: usize = 4;
/// 全部图加起来最多识别几次。
const ALL_READS: usize = 2 * READS;
/// 一张图最多请求几次。
const FETCHES: usize = 4;
/// 验证码的位数。
const LENGTH: usize = 6;

const BLOCKED: &str = "签到失败，站点被Cloudflare防护，请打开站点浏览器仿真";
const NO_CODE: &str = "签到失败：未获取到验证码";

/// 验证码图片要带 Cookie 取，跳转到别的主机时不能带过去；`captcha_port` 让客户端自己跟随跳转，这里改成逐跳跟随。
struct Careful(Arc<dyn SiteHttp>);

impl SiteHttp for Careful {
    fn send(&self, request: SiteRequest) -> BoxFuture<'_, Result<SiteResponse, HttpError>> {
        Box::pin(async move {
            if request.post || request.cookie.is_none() {
                return self.0.send(request).await;
            }
            let reply = open_get(&*self.0, request, RedirectPolicy::Page).await;
            reply.ok_or(HttpError::NoResponse)
        })
    }
}

struct Hdsky<'a> {
    visitor: &'a Visitor<'a>,
    captcha: CaptchaPort,
    deadline: Instant,
    late: String,
}

fn object(text: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str(text) {
        Ok(Value::Object(reply)) => Some(reply),
        _ => None,
    }
}

impl Hdsky<'_> {
    fn is_late(&self) -> bool {
        Instant::now() > self.deadline
    }

    /// 没有拿到验证码的原因：时间用完，或就是没拿到。
    fn no_code(&self) -> String {
        if self.is_late() {
            self.late.clone()
        } else {
            NO_CODE.to_owned()
        }
    }

    /// 单次请求的超时：不超过站点设置，也不超过剩下的时间。
    fn request(&self, url: &str) -> SiteRequest {
        let left = self.deadline.saturating_duration_since(Instant::now());
        let timeout = self.visitor.site.timeout.unwrap_or(SHORT_TIMEOUT);
        let mut request = self.visitor.form(url);
        request.timeout = Some(timeout.min(left.as_secs()).max(1));
        request
    }

    async fn pause(&self) {
        self.visitor.host.pause(Duration::from_secs(1)).await;
    }

    /// 要一张新的验证码图，返回它的编号。
    async fn new_image(&self) -> Option<String> {
        for attempt in 1..=FETCHES {
            if self.is_late() {
                return None;
            }
            let mut request = self.request("https://hdsky.me/image_code_ajax.php");
            request.referer = Some("https://hdsky.me/index.php".to_owned());
            request.extra_headers = [
                ("Accept", "*/*"),
                (
                    "Content-Type",
                    "application/x-www-form-urlencoded; charset=UTF-8",
                ),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .to_vec();
            let (site, access) = (self.visitor.site, self.visitor.access);
            let reply = site.submit(access, request, &[("action", "new")]).await;
            let reply = reply.filter(|reply| reply.status == 200);
            let code = reply
                .and_then(|reply| object(&reply.text))
                .and_then(|reply| {
                    let code = reply.get("code").and_then(Value::as_str);
                    code.filter(|code| {
                        reply.get("success") == Some(&Value::Bool(true)) && !code.is_empty()
                    })
                    .map(str::to_owned)
                });
            if code.is_some() {
                return code;
            }
            if attempt < FETCHES {
                self.pause().await;
            }
        }
        None
    }

    /// 识别一张图，只接受六位的结果；`used` 累计识别次数。
    async fn read(&self, image: &str, used: &mut usize) -> Option<String> {
        let limit = READS.min(ALL_READS - *used);
        for attempt in 1..=limit {
            if self.is_late() {
                break;
            }
            *used += 1;
            let request = CaptchaRequest {
                url: format!("https://hdsky.me/image.php?action=regimage&imagehash={image}"),
                cookie: self.visitor.site.cookie.clone(),
                ua: self.visitor.site.ua.clone(),
            };
            let text = (self.captcha)(request).await.unwrap_or_default();
            if text.chars().count() == LENGTH {
                return Some(text);
            }
            if attempt < limit {
                self.pause().await;
            }
        }
        None
    }

    async fn submit(&self) -> Outcome {
        let name = &self.visitor.site.name;
        let mut reads = 0;
        let mut failure = NO_CODE.to_owned();
        for round in 1..=SUBMITS {
            if self.is_late() {
                return Err(self.late.clone());
            }
            if reads >= ALL_READS {
                return Err(NO_CODE.to_owned());
            }
            let Some(image) = self.new_image().await else {
                return Err(self.no_code());
            };
            let Some(text) = self.read(&image, &mut reads).await else {
                failure = self.no_code();
                info!("{name} 第 {round} 张验证码没有识别出来");
                continue;
            };
            if self.is_late() {
                return Err(self.late.clone());
            }
            let mut request = self.request("https://hdsky.me/showup.php");
            request.referer = Some(self.visitor.site.url.clone());
            let form = [
                ("action", "showup"),
                ("imagehash", &image),
                ("imagestring", &text),
            ];
            let (site, access) = (self.visitor.site, self.visitor.access);
            let Some(reply) = site.submit(access, request, &form).await else {
                // 可能已经签到，只是没有收到应答，不再提交。
                return Err("签到失败，签到接口请求失败：未收到响应".to_owned());
            };
            if is_challenge_page(&reply.text) {
                return Err(BLOCKED.to_owned());
            }
            if reply.status != 200 {
                let text: String = collapse(&reply.text).chars().take(60).collect();
                return Err(format!(
                    "签到失败，签到接口返回 HTTP {}：{text}",
                    reply.status
                ));
            }
            let Some(reply) = object(&reply.text) else {
                return Err("签到失败，签到接口返回非 JSON 响应".to_owned());
            };
            if reply.get("success") == Some(&Value::Bool(true)) {
                return Ok(SIGNED);
            }
            match reply.get("message").and_then(Value::as_str) {
                Some("date_unmatch") => return Ok(ALREADY),
                Some("invalid_imagehash") => {
                    warn!("{name} 第 {round} 次提交的验证码不对");
                    "签到失败：验证码错误".clone_into(&mut failure);
                }
                reason => {
                    let reason = reason.filter(|reason| !reason.is_empty());
                    let reason = reason.unwrap_or("未返回成功状态");
                    return Err(format!("签到失败，签到接口返回：{reason}"));
                }
            }
        }
        Err(failure)
    }
}

pub(super) async fn sign(visitor: &Visitor<'_>) -> Outcome {
    let budget = BUDGET.max(visitor.site.timeout.unwrap_or(SHORT_TIMEOUT) + 30);
    let deadline = Instant::now() + Duration::from_secs(budget);
    let home = visitor.page("https://hdsky.me").await;
    if home.is_empty() {
        return Err(NO_REPLY.to_owned());
    }
    if is_challenge_page(&home) {
        return Err(BLOCKED.to_owned());
    }
    if home.contains("login.php") {
        return Err(EXPIRED.to_owned());
    }
    if shows(&home, &["已签到"], false) {
        return Ok(ALREADY);
    }
    let http = visitor.access.clone().into_deps().http;
    let signin = Hdsky {
        visitor,
        captcha: captcha_port(Arc::new(Careful(http)), &visitor.host.ocr_host()),
        deadline,
        late: format!("签到失败，单站签到超时（超过 {budget} 秒）"),
    };
    signin.submit().await
}
