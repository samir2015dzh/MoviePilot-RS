//! 站点 RSS 地址的补全与续期（Python `ensure_site_rss`）：手工维护、`CookieCloud` 与订阅抓取共用。
//!
//! 同一站点同时只有一次生成请求；失败按配置摘要退避，更新 Cookie 或手工修改 RSS 后立即获得新预算。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use mp_resource::fetch::mask_url_credentials;
use mp_site::throttle::SiteRateConfig;
use mp_site::{SiteRecord, repository};
use mp_site_access::SiteAccess;
use mp_torrent::pyurl::normalize_http_url;
use sha2::{Digest as _, Sha256};

use crate::feed::RssItem;
use crate::helper::{self, FetchOptions, Fetched};
use crate::link;

/// 退避状态最多保存一天、1024 份配置的摘要。
const STATE_TTL: f64 = 24.0 * 3600.0;
const STATE_LIMIT: usize = 1024;
const RETRY_INITIAL: f64 = 300.0;
const RETRY_MAX: f64 = 3600.0;
const MAX_FAILURES: i32 = 12;

/// 补全或续期的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkResult {
    /// 当前可使用的地址；失败或正在退避时为 `None`
    pub url: Option<String>,
    /// 本次验证抓取到的资源，供同轮复用；没有抓取时为 `None`
    pub items: Option<Vec<RssItem>>,
    /// 不含凭据的失败或延后原因
    pub message: String,
    /// 是否需要发送续期失败通知（同一配置最多每天一次）
    pub notify: bool,
}

impl LinkResult {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }
}

/// 单份站点配置的失败退避与通知时间；不保存 Cookie、RSS 地址等原文。
#[derive(Debug, Clone, Copy, Default)]
struct State {
    failures: i32,
    retry_at: f64,
    notified_at: Option<f64>,
    expires_at: f64,
}

#[derive(Debug, Default)]
struct Inner {
    states: HashMap<[u8; 32], State>,
    inflight: HashSet<i64>,
}

/// 单调时钟（秒）。
type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// 退避状态与同站准入；全进程一份，克隆共享。
#[derive(Clone)]
pub struct LinkRecovery {
    clock: Clock,
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for LinkRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkRecovery").finish_non_exhaustive()
    }
}

impl Default for LinkRecovery {
    fn default() -> Self {
        let start = Instant::now();
        Self::with_clock(move || start.elapsed().as_secs_f64())
    }
}

/// 站点生成许可；离开作用域时释放。
struct Admission<'a> {
    recovery: &'a LinkRecovery,
    site_id: i64,
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.recovery.lock().inflight.remove(&self.site_id);
    }
}

impl LinkRecovery {
    /// 使用指定的单调时钟（秒）。
    pub fn with_clock(clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self {
            clock: Arc::new(clock),
            inner: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn admit(&self, site_id: i64, key: &[u8; 32]) -> Option<Admission<'_>> {
        let now = (self.clock)();
        let mut inner = self.lock();
        let waiting = inner
            .states
            .get(key)
            .is_some_and(|s| s.expires_at > now && s.retry_at > now);
        if waiting || !inner.inflight.insert(site_id) {
            return None;
        }
        Some(Admission {
            recovery: self,
            site_id,
        })
    }

    /// 失败从五分钟逐次退避到一小时；过期通知对同一配置最多每天发送一次。
    fn failure(&self, key: [u8; 32], message: String, expired: bool) -> LinkResult {
        let now = (self.clock)();
        let mut inner = self.lock();
        inner.states.retain(|_, state| state.expires_at > now);
        let previous = inner.states.get(&key).copied().unwrap_or_default();
        let failures = (previous.failures + 1).min(MAX_FAILURES);
        let notify = expired && previous.notified_at.is_none_or(|at| now - at >= STATE_TTL);
        if inner.states.len() >= STATE_LIMIT && !inner.states.contains_key(&key) {
            let oldest = inner
                .states
                .iter()
                .min_by(|a, b| a.1.expires_at.total_cmp(&b.1.expires_at))
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                inner.states.remove(&oldest);
            }
        }
        inner.states.insert(
            key,
            State {
                failures,
                retry_at: now + (RETRY_INITIAL * 2_f64.powi(failures - 1)).min(RETRY_MAX),
                notified_at: if notify {
                    Some(now)
                } else {
                    previous.notified_at
                },
                expires_at: now + STATE_TTL,
            },
        );
        drop(inner);
        tracing::warn!("{message}");
        LinkResult {
            message,
            notify,
            ..LinkResult::default()
        }
    }

    /// 按最新已提交的配置补全缺失地址，或在给出 `expired_url`（本轮明确过期的地址）时续期。
    ///
    /// 只有新地址验证通过且配置没有变化时才保存。
    pub async fn ensure(
        &self,
        access: &SiteAccess,
        domain: &str,
        expired_url: Option<&str>,
    ) -> LinkResult {
        let site = match read_site(access, domain).await {
            Ok(Some(site)) => site,
            Ok(None) => return LinkResult::failed("站点不存在"),
            Err(error) => {
                let message = format!("站点 {domain} RSS配置读取失败（数据库错误）");
                tracing::error!("{message}：{error}");
                return LinkResult::failed(message);
            }
        };
        if let Some(existing) = existing(&site, expired_url) {
            return existing;
        }
        let key = fingerprint(access, &site);
        let Some(_admission) = self.admit(site.id, &key) else {
            return LinkResult::failed("RSS自动获取正在进行或等待重试");
        };
        let result = match read_site(access, domain).await {
            // 准入前另一个生成任务可能刚结束，重新读取以复用其保存结果。
            Ok(current) if current.as_ref() != Some(&site) => {
                return current
                    .and_then(|current| existing(&current, expired_url))
                    .unwrap_or_else(|| LinkResult::failed("站点配置已变化或已删除，稍后重试"));
            }
            Ok(_) => attempt(access, &site, expired_url).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(result) if result.url.is_some() => {
                self.lock().states.remove(&key);
                result
            }
            Ok(result) => self.failure(key, result.message, expired_url.is_some()),
            Err(error) => {
                tracing::error!("站点 {domain} RSS自动获取失败：{error}");
                let message = format!("站点 {domain} RSS自动获取失败（数据库错误）");
                self.failure(key, message, expired_url.is_some())
            }
        }
    }
}

async fn read_site(access: &SiteAccess, domain: &str) -> mp_site::SiteResult<Option<SiteRecord>> {
    let mut conn = access.pool().acquire().await?;
    repository::get_by_domain(&mut conn, domain).await
}

/// 保留有效配置及并发手工修改；停用或公开站点不自动生成私有订阅。
fn existing(site: &SiteRecord, expired_url: Option<&str>) -> Option<LinkResult> {
    let rss = site.rss.as_deref().unwrap_or("");
    let current = normalize_http_url(rss);
    if current.is_some() && current.as_deref() != expired_url {
        return Some(LinkResult {
            url: current,
            ..LinkResult::default()
        });
    }
    if site.is_active == Some(false) || flag(site.public) {
        return Some(LinkResult::failed("站点已停用或无需生成私有RSS"));
    }
    (current.is_none() && !mp_config::py_strip(rss).is_empty())
        .then(|| LinkResult::failed("RSS地址无效，请修正或清空后自动获取"))
}

fn flag(value: Option<i64>) -> bool {
    value.is_some_and(|v| v != 0)
}

/// 影响生成结果的配置摘要。
fn fingerprint(access: &SiteAccess, site: &SiteRecord) -> [u8; 32] {
    let values = format!(
        "{:?}",
        (
            (site.id, &site.url, &site.rss, &site.cookie, &site.ua),
            access.settings().site_user_agent,
            (&site.apikey, &site.token),
            (site.proxy, site.timeout, site.render),
        )
    );
    Sha256::digest(values.as_bytes()).into()
}

/// 生成并实际验证候选，只有验证成功且配置未变化时才保存。
async fn attempt(
    access: &SiteAccess,
    site: &SiteRecord,
    expired_url: Option<&str>,
) -> mp_site::SiteResult<LinkResult> {
    let cookie = site.cookie.as_deref().unwrap_or("");
    if site.url.is_empty() || cookie.is_empty() {
        return Ok(LinkResult::failed("站点缺少地址或Cookie，无法自动获取RSS"));
    }
    let options = FetchOptions {
        rate: Some(SiteRateConfig {
            id: Some(site.id),
            domain: site.domain.clone(),
            limit_seconds: site.limit_seconds,
            limit_interval: site.limit_interval,
            limit_count: site.limit_count,
        }),
        proxy: flag(site.proxy),
        timeout: site.timeout,
        ua: access.settings().site_ua(site.ua.as_deref()),
    };
    let generated = helper::site_link(access, &site.url, cookie, flag(site.render), &options).await;
    let generated = match generated {
        Ok(generated) => link::normalize_link(&generated, &site.url, false).ok_or(String::new()),
        Err(message) => Err(mask_url_credentials(&message).replace(cookie, "<REDACTED>")),
    };
    let generated = match generated {
        Ok(generated) => generated,
        Err(message) if message.is_empty() => {
            return Ok(LinkResult::failed("未获取到有效RSS地址"));
        }
        Err(message) => return Ok(LinkResult::failed(message)),
    };
    let candidate = link::renew_link(site.rss.as_deref(), &generated);
    if Some(candidate.as_str()) == expired_url {
        return Ok(LinkResult::failed(
            "站点仍返回已过期的RSS地址，请更新Cookie或手工填写",
        ));
    }
    let Fetched::Items(items) = helper::fetch(access, &candidate, &options).await else {
        return Ok(LinkResult::failed(
            "新RSS地址验证失败，保留原配置并稍后重试",
        ));
    };
    let mut conn = access.pool().acquire().await?;
    let (saved, message) = repository::update_rss_if_unchanged(&mut conn, site, &candidate).await?;
    if !saved {
        return Ok(LinkResult::failed(message));
    }
    tracing::info!(
        "站点 {} RSS地址已验证并更新",
        site.domain.as_deref().unwrap_or("")
    );
    Ok(LinkResult {
        url: Some(candidate),
        items: Some(items),
        ..LinkResult::default()
    })
}
