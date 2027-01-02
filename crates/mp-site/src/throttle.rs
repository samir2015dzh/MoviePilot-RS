//! 站点请求流控（Python `app/application/site/throttle.py` 与 `app/runtime/rate.py` 的
//! `RequestRateLimiter`）。
//!
//! 搜索、换票和取种子共用一份进程内额度：按站点主键（未保存的地址按域名）隔离，原子检查相邻请求间隔、
//! 滑动计数窗口与站点明确要求的冷却；受限时不消耗额度，等待者醒来后重新申请。本地额度原地等待超过
//! 60 秒、或站点仍在冷却时直接返回限流说明，交给调用方延后。
//!
//! 闭源资源包的 `check(domain)` 那一半（站点资源自带的访问限制）由工单 #61 接入。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_torrent::helper::{SiteRequestKey, SiteThrottle};
use mp_torrent::transport::BoxFuture;
use sqlx::PgPool;
use tracing::warn;

use crate::domain::site_domain;
use crate::repository;

/// 本地额度最多原地等待的秒数（Python `_MAX_LOCAL_WAIT_SECONDS`）。
pub const MAX_LOCAL_WAIT_SECONDS: f64 = 60.0;

/// 单调时钟（秒）。
pub trait MonotonicClock: Send + Sync {
    /// 当前单调时刻（秒）。
    fn now(&self) -> f64;
}

/// 基于 [`Instant`] 的单调时钟。
#[derive(Debug, Clone, Copy)]
pub struct InstantClock(Instant);

impl Default for InstantClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl MonotonicClock for InstantClock {
    fn now(&self) -> f64 {
        self.0.elapsed().as_secs_f64()
    }
}

#[derive(Debug, Default)]
struct Schedule {
    last_started: Option<f64>,
    starts: VecDeque<f64>,
    retry_at: f64,
    reason: String,
}

/// 按来源原子检查请求间隔、滑动窗口和远端冷却（Python `RequestRateLimiter`），不持锁等待。
pub struct RequestRateLimiter {
    clock: Arc<dyn MonotonicClock>,
    schedules: Mutex<HashMap<String, Schedule>>,
}

impl std::fmt::Debug for RequestRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestRateLimiter").finish_non_exhaustive()
    }
}

impl Default for RequestRateLimiter {
    fn default() -> Self {
        Self::new(Arc::new(InstantClock::default()))
    }
}

impl RequestRateLimiter {
    /// 用给定单调时钟创建。
    #[must_use]
    pub fn new(clock: Arc<dyn MonotonicClock>) -> Self {
        Self {
            clock,
            schedules: Mutex::new(HashMap::new()),
        }
    }

    /// 检查并记录一次实际请求；受限时不消耗额度。返回剩余等待秒数与远端冷却原因（本地排队时原因为空）。
    /// `interval`、`window`、`count` 为 0 表示关闭对应限制。
    pub fn acquire(&self, key: &str, interval: f64, window: f64, count: usize) -> (f64, String) {
        let mut schedules = self
            .schedules
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now();
        let state = schedules.entry(key.to_owned()).or_default();
        if state.retry_at > now {
            return (state.retry_at - now, state.reason.clone());
        }
        let mut ready_at = state
            .last_started
            .map_or(now, |last| now.max(last + interval));
        while state
            .starts
            .front()
            .is_some_and(|first| *first <= now - window)
        {
            state.starts.pop_front();
        }
        if window > 0.0 && count > 0 && state.starts.len() >= count {
            ready_at = ready_at.max(state.starts[state.starts.len() - count] + window);
        }
        if ready_at > now {
            return (ready_at - now, String::new());
        }
        state.last_started = Some(now);
        if window > 0.0 && count > 0 {
            state.starts.push_back(now);
        }
        (0.0, String::new())
    }

    /// 延长一个来源的远端冷却；较短的新提示不能提前解除旧冷却。
    pub fn defer(&self, key: &str, seconds: f64, reason: &str) {
        let mut schedules = self
            .schedules
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let retry_at = self.clock.now() + seconds;
        let state = schedules.entry(key.to_owned()).or_default();
        if retry_at > state.retry_at {
            state.retry_at = retry_at;
            reason.clone_into(&mut state.reason);
        }
    }

    /// 远端冷却剩余秒数（不改变到期时间）。
    pub fn cooldown(&self, key: &str) -> f64 {
        let schedules = self
            .schedules
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now();
        schedules
            .get(key)
            .map_or(0.0, |state| (state.retry_at - now).max(0.0))
    }
}

/// 一次请求所属站点的流控配置（Python `site_request_config` 的返回值）：不含认证凭据。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SiteRateConfig {
    /// 站点主键（已保存站点；未保存时为调用方给出的站点 ID）
    pub id: Option<i64>,
    /// 站点域名
    pub domain: Option<String>,
    /// 相邻请求最小间隔（秒）
    pub limit_seconds: Option<i64>,
    /// 计数窗口（秒）
    pub limit_interval: Option<i64>,
    /// 窗口内最大请求数
    pub limit_count: Option<i64>,
}

impl SiteRateConfig {
    /// 稳定流控键（Python `_site_key`）：有主键时为 `id:{id}`，否则为域名（空域名时为 `None`）。
    #[must_use]
    pub fn key(&self) -> String {
        match (self.id, self.domain.as_deref().filter(|d| !d.is_empty())) {
            (Some(id), _) => format!("id:{id}"),
            (None, Some(domain)) => domain.to_owned(),
            (None, None) => "None".to_owned(),
        }
    }
}

/// 以站点 ID（优先）或地址的域名读取流控配置（Python `site_request_config`）；没有匹配站点时只带
/// 主键与域名。
///
/// # Errors
///
/// 地址无法切分或数据库错误。
pub async fn site_request_config(
    pool: &PgPool,
    url: &str,
    site_id: Option<i64>,
) -> crate::SiteResult<SiteRateConfig> {
    let domain = site_domain(Some(url))?;
    let mut conn = pool.acquire().await?;
    let site = match site_id {
        Some(id) => repository::get(&mut conn, id).await?,
        None => repository::get_by_domain(&mut conn, &domain).await?,
    };
    Ok(match site {
        Some(site) => SiteRateConfig {
            id: Some(site.id),
            domain: site.domain,
            limit_seconds: site.limit_seconds,
            limit_interval: site.limit_interval,
            limit_count: site.limit_count,
        },
        None => SiteRateConfig {
            id: site_id,
            domain: Some(domain),
            ..SiteRateConfig::default()
        },
    })
}

/// 正数配置（Python `_positive_number`）：非正或缺失时为 0。
#[allow(clippy::cast_precision_loss)]
fn positive(value: Option<i64>) -> f64 {
    value.filter(|v| *v > 0).map_or(0.0, |v| v as f64)
}

/// 超过原地等待上限时的限流说明（Python `_local_limit_reason`）。`now` 为墙上时间，`tz` 为宿主时区。
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn local_limit_reason(delay: f64, now: Timestamp, tz: &TimeZone) -> String {
    let seconds = delay.ceil() as i64;
    let ready_at = now
        .checked_add(jiff::SignedDuration::from_secs(seconds))
        .unwrap_or(now)
        .to_zoned_datetime(tz.clone())
        .strftime("%H:%M")
        .to_string();
    format!(
        "站点限流：站点设置的访问间隔或次数未到，还需等待 {seconds} 秒（约 {ready_at} 后可再访问）"
    )
}

/// 申请一次站点请求（Python `_request_delay`）：远端冷却或本地等待超过上限时返回限流说明（不消耗额度），
/// 否则返回需要等待的秒数（0 表示可以立即请求）。
///
/// # Errors
///
/// 限流说明（Python `RateLimitExceededException`）。
pub fn request_delay(
    limiter: &RequestRateLimiter,
    site: &SiteRateConfig,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<f64, String> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let count = positive(site.limit_count) as usize;
    let (delay, reason) = limiter.acquire(
        &site.key(),
        positive(site.limit_seconds),
        positive(site.limit_interval),
        count,
    );
    if !reason.is_empty() {
        return Err(reason);
    }
    if delay > MAX_LOCAL_WAIT_SECONDS {
        return Err(local_limit_reason(delay, now, tz));
    }
    Ok(delay)
}

/// 等待站点额度（Python `async_wait_for_site_request`）：醒来后重新申请许可。
///
/// # Errors
///
/// 站点仍在冷却或本地额度需等待超过上限时的限流说明。
pub async fn wait_for_site_request(
    limiter: &RequestRateLimiter,
    site: &SiteRateConfig,
    tz: &TimeZone,
) -> Result<(), String> {
    loop {
        let delay = request_delay(limiter, site, Timestamp::now(), tz)?;
        if delay <= 0.0 {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs_f64(delay)).await;
    }
}

/// 按站点额度放慢访问：站点要求暂停时返回原因；本地额度未到时最多等 [`MAX_LOCAL_WAIT_SECONDS`] 秒，之后照常访问。
///
/// 读取用户数据与签到用它：一次要连着看好几页，半途放弃会丢掉整次结果，额度很紧的站点就再也更新不了。
///
/// # Errors
///
/// 站点仍在冷却时的说明。
pub async fn pace_site_request(
    limiter: &RequestRateLimiter,
    site: &SiteRateConfig,
) -> Result<(), String> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let count = positive(site.limit_count) as usize;
    let mut left = MAX_LOCAL_WAIT_SECONDS;
    loop {
        let interval = positive(site.limit_seconds);
        let window = positive(site.limit_interval);
        let (delay, reason) = limiter.acquire(&site.key(), interval, window, count);
        if !reason.is_empty() {
            return Err(reason);
        }
        let wait = delay.min(left);
        if wait <= 0.0 {
            return Ok(());
        }
        left -= wait;
        tokio::time::sleep(std::time::Duration::from_secs_f64(wait)).await;
    }
}

/// 把站点返回的明确限流应用到同站点后续请求（Python `defer_site_request`）：说明里能识别出冷却秒数时才记录。
pub fn defer_site_request(limiter: &RequestRateLimiter, site: &SiteRateConfig, reason: &str) {
    if let Some(seconds) = mp_torrent::ratelimit::rate_limit_cooldown(Some(reason)) {
        #[allow(clippy::cast_precision_loss)]
        limiter.defer(&site.key(), seconds as f64, reason);
    }
}

/// 站点远端冷却剩余秒数（Python `site_request_cooldown`）。
#[must_use]
pub fn site_request_cooldown(limiter: &RequestRateLimiter, site: &SiteRateConfig) -> f64 {
    limiter.cooldown(&site.key())
}

/// 进程内共享的站点额度（Python 模块级 `_site_requests`）。
#[must_use]
pub fn shared_limiter() -> Arc<RequestRateLimiter> {
    static SHARED: std::sync::OnceLock<Arc<RequestRateLimiter>> = std::sync::OnceLock::new();
    Arc::clone(SHARED.get_or_init(|| Arc::new(RequestRateLimiter::default())))
}

/// 接到种子下载（`mp-torrent`）的站点额度：每次实际请求前按站点表读取流控配置并等待额度，
/// 站点返回限流时记录冷却。读配置失败时只按域名隔离（并记录日志）。
pub struct SiteRequestThrottle {
    pool: PgPool,
    limiter: Arc<RequestRateLimiter>,
    tz: TimeZone,
    /// 最近一次等待解析出的流控配置，`defer` 用它定位同一份额度。
    resolved: Mutex<HashMap<SiteRequestKey, SiteRateConfig>>,
}

impl std::fmt::Debug for SiteRequestThrottle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteRequestThrottle")
            .finish_non_exhaustive()
    }
}

impl SiteRequestThrottle {
    /// 使用进程内共享额度与宿主时区。
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self::with_limiter(pool, shared_limiter(), TimeZone::system())
    }

    /// 指定额度与时区（测试用）。
    #[must_use]
    pub fn with_limiter(pool: PgPool, limiter: Arc<RequestRateLimiter>, tz: TimeZone) -> Self {
        Self {
            pool,
            limiter,
            tz,
            resolved: Mutex::new(HashMap::new()),
        }
    }

    async fn config(&self, site: &SiteRequestKey) -> SiteRateConfig {
        match site_request_config(&self.pool, &site.url, site.site_id).await {
            Ok(config) => config,
            Err(error) => {
                warn!("读取站点流控配置失败：{error}");
                SiteRateConfig {
                    id: site.site_id,
                    domain: site_domain(Some(&site.url)).ok(),
                    ..SiteRateConfig::default()
                }
            }
        }
    }
}

impl SiteThrottle for SiteRequestThrottle {
    fn wait<'a>(&'a self, site: &'a SiteRequestKey) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let config = self.config(site).await;
            {
                let mut resolved = self.resolved.lock().unwrap_or_else(PoisonError::into_inner);
                if resolved.len() > 1024 {
                    resolved.clear();
                }
                resolved.insert(site.clone(), config.clone());
            }
            wait_for_site_request(&self.limiter, &config, &self.tz).await
        })
    }

    fn defer(&self, site: &SiteRequestKey, error: &str) {
        let config = self
            .resolved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(site)
            .cloned()
            .unwrap_or_else(|| SiteRateConfig {
                id: site.site_id,
                domain: site_domain(Some(&site.url)).ok(),
                ..SiteRateConfig::default()
            });
        defer_site_request(&self.limiter, &config, error);
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    struct Fake(Mutex<f64>);
    impl MonotonicClock for Fake {
        fn now(&self) -> f64 {
            *self.0.lock().unwrap()
        }
    }

    #[test]
    fn interval_window_and_cooldown() {
        let clock = Arc::new(Fake(Mutex::new(100.0)));
        let limiter = RequestRateLimiter::new(clock.clone());
        assert_eq!(limiter.acquire("a", 2.0, 10.0, 2), (0.0, String::new()));
        assert_eq!(limiter.acquire("a", 2.0, 10.0, 2), (2.0, String::new()));
        *clock.0.lock().unwrap() = 102.0;
        assert_eq!(limiter.acquire("a", 2.0, 10.0, 2).0, 0.0);
        *clock.0.lock().unwrap() = 104.0;
        assert_eq!(limiter.acquire("a", 2.0, 10.0, 2).0, 6.0);
        limiter.defer("a", 30.0, "slow down");
        assert_eq!(
            limiter.acquire("a", 0.0, 0.0, 0),
            (30.0, "slow down".to_owned())
        );
        assert_eq!(limiter.cooldown("a"), 30.0);
        limiter.defer("a", 5.0, "short");
        assert_eq!(limiter.cooldown("a"), 30.0);
    }
}
