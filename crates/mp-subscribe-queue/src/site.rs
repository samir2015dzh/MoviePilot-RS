//! 站点租约与冷却：同一站点同时只有一个订阅搜索请求在途。

use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;
use mp_runtime::clock::Clock;
use mp_search::ports::WaitReason;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row as _};

use crate::error::QueueResult;
use crate::queue::new_hex;
use crate::time;

/// 站点租约的默认时长（秒）。
pub const SITE_LEASE_SECONDS: i64 = 900;
/// 站点正被占用时最多隔该秒数再试。
const BUSY_RETRY_SECONDS: i64 = 10;

/// 一次站点认领的结果（Python `SiteBudgetClaim`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteClaim {
    /// 站点
    pub site_id: i64,
    /// 是否取得租约
    pub acquired: bool,
    /// 取得租约时为预留的下次请求时间，否则为最早可再次尝试的时间
    pub retry_at: String,
    /// 连续失败次数
    pub consecutive_failures: i64,
    /// 租约令牌；没有取得时为 `None`
    pub lease_token: Option<String>,
    /// 没有取得租约的原因
    pub wait_reason: Option<WaitReason>,
    /// 最近一次失败的原因
    pub last_error: Option<String>,
}

/// 站点预算仓储（`subscriptionsitebudget`）。
#[derive(Clone)]
pub struct SiteStore {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for SiteStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiteStore").finish_non_exhaustive()
    }
}

struct Record {
    lease_token: Option<String>,
    lease_expires_at: Option<String>,
    next_allowed_at: String,
    consecutive_failures: i64,
    last_outcome: Option<String>,
    last_error: Option<String>,
}

impl Record {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            lease_token: row.try_get("lease_token")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            next_allowed_at: row.try_get("next_allowed_at")?,
            consecutive_failures: row.try_get::<i32, _>("consecutive_failures")?.into(),
            last_outcome: row.try_get("last_outcome")?,
            last_error: row.try_get("last_error")?,
        })
    }

    /// 上次请求没有出错（或从未请求过）。
    fn healthy(&self) -> bool {
        matches!(
            self.last_outcome.as_deref(),
            None | Some("success" | "skipped")
        )
    }

    /// 不能认领的原因与再次尝试的时间；冷却优先于占用，便于调用方区分出错暂停与短暂停顿。
    fn blocked(&self, minimum_interval: f64, now: Timestamp) -> Option<(WaitReason, String)> {
        let text = time::text(now);
        if (minimum_interval > 0.0 || !self.healthy()) && self.next_allowed_at > text {
            let reason = match self.last_outcome.as_deref() {
                Some("deferred") => WaitReason::RateLimit,
                _ if self.healthy() => WaitReason::Cooldown,
                _ => WaitReason::Failing,
            };
            return Some((reason, self.next_allowed_at.clone()));
        }
        let expires = self
            .lease_expires_at
            .as_ref()
            .filter(|expires| self.lease_token.is_some() && **expires > text)?;
        let retry = time::after(now, BUSY_RETRY_SECONDS);
        Some((WaitReason::Busy, expires.clone().min(retry)))
    }
}

async fn locked(conn: &mut PgConnection, site_id: i64) -> QueueResult<Option<Record>> {
    let row = sqlx::query(
        "SELECT lease_token, lease_expires_at, next_allowed_at, consecutive_failures, last_outcome, \
         last_error FROM subscriptionsitebudget WHERE site_id = $1 FOR UPDATE",
    )
    .bind(site_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(Record::from_row).transpose()?)
}

impl SiteStore {
    /// 以连接池和时钟创建。
    #[must_use]
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock }
    }

    /// 认领站点的唯一在途租约；`minimum_interval` 大于零时同时预留下次请求的开始时间。
    ///
    /// 先锁住站点行再判断：并发认领按次序进行，只有一个能取得租约，其余看到的是已提交的租约。
    pub async fn claim_site(
        &self,
        site_id: i64,
        owner: &str,
        lease_seconds: i64,
        minimum_interval: f64,
    ) -> QueueResult<SiteClaim> {
        let mut tx = self.pool.begin().await?;
        let record = if let Some(record) = locked(&mut tx, site_id).await? {
            record
        } else {
            sqlx::query(
                "INSERT INTO subscriptionsitebudget \
                 (site_id, next_allowed_at, consecutive_failures, success_streak, updated_at) \
                 VALUES ($1, $2, 0, 0, $2) ON CONFLICT (site_id) DO NOTHING",
            )
            .bind(site_id)
            .bind(time::text(self.clock.now()))
            .execute(&mut *tx)
            .await?;
            locked(&mut tx, site_id)
                .await?
                .ok_or(sqlx::Error::RowNotFound)?
        };
        // 取得行锁之后再读时刻：等锁期间到期的租约按实际时间判断。
        let now = self.clock.now();
        let mut claim = SiteClaim {
            site_id,
            acquired: false,
            retry_at: record.next_allowed_at.clone(),
            consecutive_failures: record.consecutive_failures,
            lease_token: None,
            wait_reason: None,
            last_error: record.last_error.clone(),
        };
        if let Some((reason, retry_at)) = record.blocked(minimum_interval, now) {
            claim.retry_at = retry_at;
            claim.wait_reason = Some(reason);
        } else {
            let token = new_hex();
            claim.acquired = true;
            // 截断到秒之后再加一秒：与其他秒精度的时间比较时不会提前放行。
            claim.retry_at = if minimum_interval > 0.0 {
                time::after_secs_f64(now, minimum_interval.ceil() + 1.0)
            } else {
                time::text(now)
            };
            sqlx::query(
                "UPDATE subscriptionsitebudget SET lease_owner = $2, lease_token = $3, \
                 lease_expires_at = $4, next_allowed_at = $5, updated_at = $6 WHERE site_id = $1",
            )
            .bind(site_id)
            .bind(owner)
            .bind(&token)
            .bind(time::after(now, lease_seconds.max(1)))
            .bind(&claim.retry_at)
            .bind(time::text(now))
            .execute(&mut *tx)
            .await?;
            claim.lease_token = Some(token);
        }
        tx.commit().await?;
        Ok(claim)
    }

    /// 释放站点租约并记录结果；令牌已换人时返回 `false`，不改动。
    ///
    /// 成功减少一次失败计数；没有发出请求（`skipped`、`deferred`）不改计数；其余累加失败。
    pub async fn finish_site(
        &self,
        site_id: i64,
        lease_token: &str,
        outcome: &str,
        next_allowed_at: &str,
        error: Option<&str>,
    ) -> QueueResult<bool> {
        let updated = sqlx::query(
            "UPDATE subscriptionsitebudget SET lease_owner = NULL, lease_token = NULL, \
             lease_expires_at = NULL, next_allowed_at = $4, \
             consecutive_failures = CASE WHEN $3 = 'success' THEN GREATEST(0, consecutive_failures - 1) \
                 WHEN $3 IN ('skipped', 'deferred') THEN consecutive_failures \
                 ELSE consecutive_failures + 1 END, \
             success_streak = CASE WHEN $3 = 'success' THEN success_streak + 1 \
                 WHEN $3 IN ('skipped', 'deferred') THEN success_streak ELSE 0 END, \
             last_outcome = $3, last_error = $5, updated_at = $6 \
             WHERE site_id = $1 AND lease_token = $2",
        )
        .bind(site_id)
        .bind(lease_token)
        .bind(outcome)
        .bind(next_allowed_at)
        .bind(error)
        .bind(time::text(self.clock.now()))
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }
}
