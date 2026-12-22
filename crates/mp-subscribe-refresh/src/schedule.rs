//! 自动刷新按站点分配每日时间片，合并错过的触发并在失败后冷却（Python `app/application/subscription/refresh.py`）。
//!
//! 只保存可以重建的排程事实，不是执行队列：重启与配置变更后沿用已保存的进度，不补排错过的请求。时刻都由调用方给出。
//!
//! 与 Python 的差异：派发站点时先预留最短间隔（[`RefreshSchedule::reserve`]），进程在请求途中退出后重启也不会立即
//! 再次访问同一站点。

use std::collections::BTreeSet;

use indexmap::IndexMap;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use mp_outbox::sha256_hex;
use mp_runtime::clock::utc_isoformat;
use mp_subscribe::activity::new_hex;
use serde_json::{Map, Value, json};

/// 同一站点两次实际访问的最短间隔（秒）。
pub const MIN_INTERVAL: f64 = 1200.0;
/// 没有给出冷却时间时，延后的站点多久再试（秒）。
const DEFERRED_RETRY: f64 = 60.0;
/// 首次失败的冷却（秒），之后逐次加倍。
const FIRST_COOLDOWN: f64 = 300.0;
/// 失败冷却的上限（秒）。
const MAX_COOLDOWN: f64 = 7200.0;
/// 新站点首次检查的分散范围（秒）。
const INITIAL_SPREAD: u64 = 300;

/// 单站每天的刷新预算与时间分布。
#[derive(Debug, Clone)]
pub struct RefreshPolicy {
    /// 排程使用的本地时区。
    pub timezone: TimeZone,
    /// 每个排程日的时间片数，包含夜间次数。
    pub daily_count: u32,
    /// 23 点至次日 7 点的次数，其余在白天。
    pub night_count: u32,
    /// 同时处理的站点数上限；同一站点始终串行。
    pub concurrency: usize,
    /// 两次共享候选匹配的最小间隔（秒）。
    pub match_interval: f64,
}

impl RefreshPolicy {
    /// 默认预算：每天 36 次，其中夜间 4 次，两个站点并发，每 5 分钟最多匹配一次。
    #[must_use]
    pub const fn new(timezone: TimeZone) -> Self {
        Self {
            timezone,
            daily_count: 36,
            night_count: 4,
            concurrency: 2,
            match_interval: 300.0,
        }
    }

    /// 一个排程日（当地 7 点起）的全部计划时刻，升序。
    ///
    /// 每个时间片取中间 40% 范围内的随机位置：相邻间隔有上界，每天重新分散，不同实例由 `seed` 错开。
    #[must_use]
    pub fn slots(&self, day: Date, seed: &str, site_id: i64) -> Vec<f64> {
        let mut out = Vec::new();
        let Some(mut start) = self.local(day, 7) else {
            return out;
        };
        let day_count = self.daily_count.saturating_sub(self.night_count);
        for (phase, count, end) in [
            ("day", day_count, self.local(day, 23)),
            (
                "night",
                self.night_count,
                day.tomorrow().ok().and_then(|day| self.local(day, 7)),
            ),
        ] {
            let Some(end) = end else { break };
            let width = (end - start) / f64::from(count.max(1));
            for index in 0..count {
                let identity = format!("{seed}:{site_id}:{day}:{phase}:{index}");
                let offset = (f64::from(index) + 0.3 + fraction(&identity) * 0.4) * width;
                out.push(round_micros(start + offset));
            }
            start = end;
        }
        out
    }

    /// 当地某日整点的时间戳；夏令时跳过的时刻按切换前的偏移换算，与 Python `zoneinfo` 相同。
    fn local(&self, day: Date, hour: i8) -> Option<f64> {
        let zoned = day
            .at(hour, 0, 0, 0)
            .to_zoned_datetime(self.timezone.clone())
            .ok()?;
        Some(seconds(zoned.timestamp()))
    }
}

/// 摘要前 8 字节换算成 `[0, 1)`。
fn fraction(identity: &str) -> f64 {
    let digest = sha256_hex(identity.as_bytes());
    let head = u64::from_str_radix(&digest[..16], 16).unwrap_or_default();
    #[allow(clippy::cast_precision_loss)]
    let head = head as f64;
    head / 2f64.powi(64)
}

/// Python `datetime.timestamp()`：微秒精度的秒数。
#[allow(clippy::cast_precision_loss)]
fn seconds(at: Timestamp) -> f64 {
    at.as_microsecond() as f64 / 1e6
}

/// Python `datetime.fromtimestamp()`：小数部分按银行家舍入到微秒。
fn round_micros(at: f64) -> f64 {
    let micros = (at.fract() * 1e6).round_ties_even();
    (at.trunc() * 1e6 + micros) / 1e6
}

/// 一个站点的排程与健康事实，不含凭据与资源。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SiteState {
    /// 最近一次实际访问所用的时间片。
    pub slot: f64,
    /// 最早再次检查的时刻。
    pub next_due: f64,
    /// 连续失败次数；成功（包括没有新资源）清零。
    pub failures: u32,
    /// 最近一次实际访问的开始时刻，0 表示尚未访问。
    pub last_attempt: f64,
    /// 最近一次成功完成的时刻，0 表示尚未成功。
    pub last_success: f64,
}

impl SiteState {
    fn restore(raw: &Value) -> Option<Self> {
        let raw = raw.as_object()?;
        let known = [
            "slot",
            "next_due",
            "failures",
            "last_attempt",
            "last_success",
        ];
        if raw.keys().any(|key| !known.contains(&key.as_str())) {
            return None;
        }
        let number = |name| match raw.get(name) {
            None => Some(0.0),
            Some(value) => value
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0),
        };
        Some(Self {
            slot: number("slot")?,
            next_due: number("next_due")?,
            failures: match raw.get("failures") {
                None => 0,
                Some(value) => u32::try_from(value.as_u64()?).unwrap_or(u32::MAX),
            },
            last_attempt: number("last_attempt")?,
            last_success: number("last_success")?,
        })
    }

    fn snapshot(&self) -> Value {
        json!({
            "slot": self.slot,
            "next_due": self.next_due,
            "failures": self.failures,
            "last_attempt": self.last_attempt,
            "last_success": self.last_success,
        })
    }
}

/// 一次站点刷新用于排程的结论。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SiteResult<'a> {
    /// 结论：`success`、`deferred` 或任一失败。
    pub status: &'a str,
    /// 是否实际请求了站点。
    pub attempted: bool,
    /// 站点要求的等待时间（秒），0 表示没有要求。
    pub retry_after: f64,
}

/// 在时间片预算内选择到期站点。
#[derive(Debug, Clone)]
pub struct RefreshSchedule {
    policy: RefreshPolicy,
    seed: String,
    needs_match: bool,
    match_after: f64,
    states: IndexMap<i64, SiteState>,
}

impl RefreshSchedule {
    /// 从上次保存的快照恢复；没有快照、旧版或损坏时重建，损坏的单个站点只丢弃自己。
    #[must_use]
    pub fn new(policy: RefreshPolicy, snapshot: Option<&Value>) -> Self {
        let data = snapshot
            .and_then(Value::as_object)
            .filter(|data| data.get("version").and_then(Value::as_f64) == Some(1.0));
        let field = |name| data.and_then(|data| data.get(name));
        let sites = field("sites").and_then(Value::as_object);
        Self {
            policy,
            seed: field("seed")
                .and_then(Value::as_str)
                .map_or_else(new_hex, str::to_owned),
            needs_match: field("needs_match") == Some(&Value::Bool(true)),
            match_after: field("match_after")
                .and_then(Value::as_f64)
                .filter(|at| at.is_finite() && *at >= 0.0)
                .unwrap_or(0.0),
            states: sites
                .into_iter()
                .flatten()
                .filter_map(|(id, raw)| Some((id.trim().parse().ok()?, SiteState::restore(raw)?)))
                .collect(),
        }
    }

    /// 当前策略。
    #[must_use]
    pub const fn policy(&self) -> &RefreshPolicy {
        &self.policy
    }

    /// 是否有该站点的排程事实。
    #[must_use]
    pub fn contains(&self, site_id: i64) -> bool {
        self.states.contains_key(&site_id)
    }

    /// 站点当前的排程事实。
    #[must_use]
    pub fn state(&self, site_id: i64) -> Option<&SiteState> {
        self.states.get(&site_id)
    }

    /// 可持久化的快照，不含在途信息。
    #[must_use]
    pub fn snapshot(&self) -> Map<String, Value> {
        let sites: Map<String, Value> = self
            .states
            .iter()
            .map(|(id, state)| (id.to_string(), state.snapshot()))
            .collect();
        let mut out = Map::new();
        out.insert("version".into(), 1.into());
        out.insert("seed".into(), self.seed.as_str().into());
        out.insert("needs_match".into(), self.needs_match.into());
        out.insert("match_after".into(), self.match_after.into());
        out.insert("sites".into(), sites.into());
        out
    }

    /// 是否有待匹配的候选且合并窗口已结束，避免匹配次数随站点数增长。
    #[must_use]
    pub fn matching_due(&self, now: Timestamp) -> bool {
        self.needs_match && seconds(now) >= self.match_after
    }

    /// 匹配完成：清除意图并开始下一个合并窗口；匹配失败时不调用，意图留到下一轮。
    pub fn matched(&mut self, now: Timestamp) {
        self.needs_match = false;
        self.match_after = seconds(now) + self.policy.match_interval;
    }

    /// 最近已到期与下一个时间片；停机多日只保留最近一次机会。
    #[must_use]
    pub fn window(&self, site_id: i64, now: Timestamp) -> (f64, f64) {
        let today = now.to_zoned_datetime(self.policy.timezone.clone()).date();
        let mut slots: Vec<f64> = [-1, 0, 1]
            .into_iter()
            .filter_map(|days| today.checked_add(Span::new().days(days)).ok())
            .flat_map(|day| self.policy.slots(day, &self.seed, site_id))
            .collect();
        slots.sort_by(f64::total_cmp);
        let now = seconds(now);
        let index = slots.partition_point(|slot| *slot <= now);
        let previous = index.checked_sub(1).and_then(|index| slots.get(index));
        (
            previous.copied().unwrap_or(0.0),
            slots.get(index).copied().unwrap_or(now + MIN_INTERVAL),
        )
    }

    /// 到期的站点，按到期时刻与编号排序；`site_ids` 之外的站点不再保留排程事实。
    ///
    /// 新站点在五分钟内分散首次检查。
    pub fn due(&mut self, site_ids: &BTreeSet<i64>, now: Timestamp) -> Vec<i64> {
        self.states.retain(|id, _| site_ids.contains(id));
        let at = seconds(now);
        let mut due = Vec::new();
        for id in site_ids {
            let (previous, following) = self.window(*id, now);
            let seed = &self.seed;
            let state = self.states.entry(*id).or_insert_with(|| {
                let digest = sha256_hex(format!("{seed}:{id}:initial").as_bytes());
                let head = u64::from_str_radix(&digest[..8], 16).unwrap_or_default();
                let offset = u32::try_from(head % INITIAL_SPREAD).unwrap_or_default();
                SiteState {
                    next_due: at + f64::from(offset),
                    ..SiteState::default()
                }
            });
            if state.slot >= previous {
                state.next_due = state.next_due.max(following);
            } else if state.next_due <= at {
                due.push((state.next_due, *id));
            }
        }
        due.sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.cmp(&right.1)));
        due.into_iter().map(|(_, id)| id).collect()
    }

    /// 站点即将开始刷新：先占用最短间隔，途中退出后重启也不会立即重试；完成时由 [`Self::finish`] 改写。
    pub fn reserve(&mut self, site_id: i64, started: Timestamp) {
        if let Some(state) = self.states.get_mut(&site_id) {
            state.next_due = seconds(started) + MIN_INTERVAL;
        }
    }

    /// 登记一次刷新的结论。只有实际访问才消耗时间片；延后的站点保留这次机会，失败按站点退避，恢复后不补排历史请求。
    pub fn finish(
        &mut self,
        site_id: i64,
        started: Timestamp,
        result: SiteResult<'_>,
        now: Timestamp,
    ) {
        let (previous, following) = self.window(site_id, started);
        let state = self.states.entry(site_id).or_default();
        let (started, now) = (seconds(started), seconds(now));
        if result.attempted {
            state.slot = previous;
            state.last_attempt = started;
            self.needs_match = true;
        }
        if result.status == "success" {
            state.failures = 0;
            state.last_success = now;
        } else if result.attempted {
            state.failures = state.failures.saturating_add(1);
        }
        let retry_after = result.retry_after.max(0.0);
        if result.status == "deferred" || !result.attempted {
            let wait = if retry_after > 0.0 {
                retry_after
            } else {
                DEFERRED_RETRY
            };
            state.next_due = now + wait;
            if result.attempted {
                state.next_due = state.next_due.max(started + MIN_INTERVAL);
            }
            return;
        }
        let cooldown = match state.failures {
            0 => 0.0,
            failures => (FIRST_COOLDOWN * f64::from(1_u32 << failures.min(5))).min(MAX_COOLDOWN),
        };
        state.next_due = following
            .max(started + MIN_INTERVAL)
            .max(now + cooldown.max(retry_after));
    }

    /// 最早的计划检查时刻，供进度显示。
    #[must_use]
    pub fn next_due(&self) -> Option<String> {
        let earliest = self.states.values().map(|state| state.next_due);
        let earliest = earliest.min_by(f64::total_cmp)?;
        #[allow(clippy::cast_possible_truncation)]
        let micros = (round_micros(earliest) * 1e6).round() as i64;
        Some(utc_isoformat(Timestamp::from_microsecond(micros).ok()?))
    }
}
