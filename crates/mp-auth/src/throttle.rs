//! 密码登录限流：Python `app/application/security/throttle.py`（`LoginThrottle`）。
//!
//! 按 `(客户端地址, 小写用户名)` 记录连续失败；达到 5 次后锁定 30 秒，之后每再失败一次翻倍，
//! 上限 15 分钟；最后一次失败 1 小时后且未锁定的记录被清理，超过 4096 条时淘汰最久未更新的。
//! 状态只在进程内存中，登录成功清除。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// 连续失败达到该次数后开始锁定。
pub const LOGIN_MAX_FAILURES: u32 = 5;
/// 首次锁定秒数。
pub const LOGIN_BASE_LOCK_SECONDS: u64 = 30;
/// 单次锁定上限秒数。
pub const LOGIN_MAX_LOCK_SECONDS: u64 = 15 * 60;
/// 最后一次失败后记录保留秒数。
pub const LOGIN_THROTTLE_TTL_SECONDS: u64 = 60 * 60;
/// 内存记录上限。
pub const LOGIN_THROTTLE_MAX_ITEMS: usize = 4096;
const MAX_BACKOFF_EXPONENT: u32 = 20;

/// 限流键：(客户端地址, 归一化用户名)。
pub type LoginThrottleKey = (String, String);

/// 构造限流键：去首尾空白，用户名转小写（Python `build_login_throttle_key`）。
///
/// 只用直连客户端地址，不解析 `X-Forwarded-For`。
#[must_use]
pub fn build_login_throttle_key(
    client_host: Option<&str>,
    username: Option<&str>,
) -> LoginThrottleKey {
    (
        client_host.unwrap_or("").trim().to_owned(),
        username.unwrap_or("").trim().to_lowercase(),
    )
}

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    failures: u32,
    locked_until: f64,
    updated_at: f64,
    /// 正在核对、还没有结果的尝试数。
    pending: u32,
    /// 插入顺序：更新时间相同时按插入先后淘汰（与 Python 字典稳定排序一致）。
    seq: u64,
}

#[derive(Default)]
struct State {
    entries: HashMap<LoginThrottleKey, Entry>,
    next_seq: u64,
}

type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

/// 进程内登录限流器。
pub struct LoginThrottle {
    max_failures: u32,
    base_lock_seconds: u64,
    max_lock_seconds: u64,
    ttl_seconds: u64,
    max_items: usize,
    clock: Clock,
    state: Mutex<State>,
}

impl std::fmt::Debug for LoginThrottle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginThrottle")
            .field("max_failures", &self.max_failures)
            .field("max_items", &self.max_items)
            .finish_non_exhaustive()
    }
}

/// 一次进行中的登录尝试；丢弃时归还名额。
#[derive(Debug)]
pub struct LoginAttempt {
    throttle: Arc<LoginThrottle>,
    key: LoginThrottleKey,
}

impl Drop for LoginAttempt {
    fn drop(&mut self) {
        self.throttle.finish(&self.key);
    }
}

impl Default for LoginThrottle {
    fn default() -> Self {
        let start = Instant::now();
        Self::with_clock(LOGIN_THROTTLE_MAX_ITEMS, move || {
            start.elapsed().as_secs_f64()
        })
    }
}

impl LoginThrottle {
    /// 使用指定单调时钟（秒）与容量构造，其余参数取默认值。
    pub fn with_clock(max_items: usize, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self {
            max_failures: LOGIN_MAX_FAILURES,
            base_lock_seconds: LOGIN_BASE_LOCK_SECONDS,
            max_lock_seconds: LOGIN_MAX_LOCK_SECONDS,
            ttl_seconds: LOGIN_THROTTLE_TTL_SECONDS,
            max_items: max_items.max(1),
            clock: Box::new(clock),
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 占一个尝试名额；需要等待时返回秒数。名额在返回值丢弃时归还。
    ///
    /// 同时发来的尝试按都会失败计算：先查后记会让并发请求一起越过次数限制。
    ///
    /// # Errors
    ///
    /// 已锁定，或同时进行的尝试已经用完剩余次数。
    pub fn begin(self: &Arc<Self>, key: &LoginThrottleKey) -> Result<LoginAttempt, u64> {
        let retry_after = self.retry_after(key);
        if retry_after > 0 {
            return Err(retry_after);
        }
        let now = (self.clock)();
        let mut guard = self.lock();
        let state = &mut *guard;
        let seq = state.next_seq;
        let entry = state.entries.entry(key.clone()).or_insert_with(|| Entry {
            seq,
            updated_at: now,
            ..Entry::default()
        });
        if entry.pending > 0 && entry.failures + entry.pending >= self.max_failures {
            return Err(1);
        }
        entry.pending += 1;
        if entry.seq == seq {
            state.next_seq += 1;
        }
        Ok(LoginAttempt {
            throttle: Arc::clone(self),
            key: key.clone(),
        })
    }

    fn finish(&self, key: &LoginThrottleKey) {
        let mut state = self.lock();
        if let Some(entry) = state.entries.get_mut(key) {
            entry.pending = entry.pending.saturating_sub(1);
            if entry.pending == 0 && entry.failures == 0 {
                state.entries.remove(key);
            }
        }
    }

    /// 仍需等待的秒数（向上取整），0 表示允许尝试。
    pub fn retry_after(&self, key: &LoginThrottleKey) -> u64 {
        let now = (self.clock)();
        let mut state = self.lock();
        self.cleanup(&mut state.entries, now);
        state.entries.get(key).map_or(0, |entry| {
            let remaining = entry.locked_until - now;
            if remaining > 0.0 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let seconds = remaining.ceil() as u64;
                seconds
            } else {
                0
            }
        })
    }

    /// 记录一次失败，返回本次施加的锁定秒数（0 表示未达到阈值）。
    pub fn record_failure(&self, key: &LoginThrottleKey) -> u64 {
        let now = (self.clock)();
        let mut guard = self.lock();
        let state = &mut *guard;
        self.cleanup(&mut state.entries, now);
        let seq = state.next_seq;
        let entry = state.entries.entry(key.clone()).or_insert_with(|| Entry {
            seq,
            ..Entry::default()
        });
        if entry.seq == seq {
            state.next_seq += 1;
        }
        entry.failures += 1;
        entry.updated_at = now;
        let mut lock_seconds = 0;
        if entry.failures >= self.max_failures {
            let exponent = (entry.failures - self.max_failures).min(MAX_BACKOFF_EXPONENT);
            lock_seconds = (self.base_lock_seconds << exponent).min(self.max_lock_seconds);
            #[allow(clippy::cast_precision_loss)]
            let until = now + lock_seconds as f64;
            entry.locked_until = until;
        }
        self.cleanup(&mut state.entries, now);
        lock_seconds
    }

    /// 登录成功后清除失败记录。
    pub fn record_success(&self, key: &LoginThrottleKey) {
        let mut state = self.lock();
        match state.entries.get_mut(key) {
            Some(entry) if entry.pending > 0 => {
                (entry.failures, entry.locked_until) = (0, 0.0);
            }
            _ => {
                state.entries.remove(key);
            }
        }
    }

    fn cleanup(&self, entries: &mut HashMap<LoginThrottleKey, Entry>, now: f64) {
        #[allow(clippy::cast_precision_loss)]
        let ttl = self.ttl_seconds as f64;
        entries.retain(|_, e| !(e.locked_until <= now && now - e.updated_at > ttl));
        let overflow = entries.len().saturating_sub(self.max_items);
        if overflow == 0 {
            return;
        }
        let mut ordered: Vec<(LoginThrottleKey, f64, u64)> = entries
            .iter()
            .map(|(k, e)| (k.clone(), e.updated_at, e.seq))
            .collect();
        ordered.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.2.cmp(&b.2)));
        for (key, _, _) in ordered.into_iter().take(overflow) {
            entries.remove(&key);
        }
    }
}
