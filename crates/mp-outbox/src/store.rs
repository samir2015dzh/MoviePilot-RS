//! 持久存储（Python `app/db/adapters/outbox.py`）。
//!
//! 表、列、状态值与 Python 版相同；时间列是 UTC `datetime.isoformat()` 文本（`+00:00`，微秒为零时省略），
//! SQL 里按字符串比较；`payload` 列（`json` 类型）写入 Python `json.dumps` 默认格式的文本，
//! 读取时取原始文本解析，键顺序保持不变。

use jiff::Timestamp;
use mp_core::pyjson;
use mp_db::PgPool;
use mp_runtime::clock::utc_isoformat;
use serde_json::{Map, Value};
use sqlx::{PgConnection, Postgres, QueryBuilder, Row};

use crate::credentials;
use crate::model::{
    ClaimedOutboxMessage, EVENT_FANOUT_COMPLETE_FIELD, EVENT_HANDLER_TOPIC_PREFIX, OutboxError,
    OutboxIntent,
};

/// 认领条件。
#[derive(Debug, Clone, Default)]
pub struct ClaimFilter {
    /// 只认领该事件键。
    pub event_key: Option<String>,
    /// 只认领该主题。
    pub topic: Option<String>,
    /// 排除这些主题（正在执行中的主题）。
    pub exclude_topics: Vec<String>,
    /// 只认领这些主题或前缀（Rust 侧有处理器的主题）；`None` 不限制。
    pub handled: Option<HandledTopics>,
}

/// 有处理器的主题集合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HandledTopics {
    /// 精确主题。
    pub exact: Vec<String>,
    /// 主题前缀。
    pub prefixes: Vec<String>,
}

/// 把带意图的载荷编码为与 Python 相同的行内容。
fn payload_text(intent: &OutboxIntent) -> String {
    let mut payload = intent.payload.clone();
    payload.insert(
        "idempotency_key".into(),
        Value::String(intent.event_key.clone()),
    );
    pyjson::dumps_default(&Value::Object(payload))
}

fn parse_payload(id: i64, text: &str) -> Result<Map<String, Value>, OutboxError> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(OutboxError::InvalidPayload { id }),
    }
}

/// 在调用方事务中暂存意图（Python `SqlAlchemyOutboxStager.stage`），不提交；返回新行主键。
///
/// 事件键冲突时返回数据库唯一约束错误，由调用方回滚业务事务。
pub async fn stage(
    conn: &mut PgConnection,
    intent: &OutboxIntent,
    now: Timestamp,
) -> Result<i64, OutboxError> {
    let now_text = utc_isoformat(now);
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO outboxmessage (event_key, topic, payload_version, payload, status, attempt, \
         next_retry_at, created_at) VALUES ($1, $2, $3, $4::json, 'pending', 0, $5, $5) RETURNING id",
    )
    .bind(&intent.event_key)
    .bind(&intent.topic)
    .bind(intent.payload_version)
    .bind(payload_text(intent))
    .bind(&now_text)
    .fetch_one(&mut *conn)
    .await?;
    Ok(i64::from(id))
}

/// 用独立短事务认领与结算的存储（Python `SqlAlchemyOutboxDispatchStore`）。
#[derive(Debug, Clone)]
pub struct OutboxStore {
    pool: PgPool,
}

fn push_claimable(builder: &mut QueryBuilder<Postgres>, now_text: &str) {
    builder.push("status IN ('pending', 'processing') AND next_retry_at <= ");
    builder.push_bind(now_text.to_owned());
    builder.push(" AND (lease_until IS NULL OR lease_until <= ");
    builder.push_bind(now_text.to_owned());
    builder.push(")");
}

impl OutboxStore {
    /// 包装连接池。
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 连接池。
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 原子认领最早一条到期消息：先查候选，再以旧 `attempt` 做条件更新；并发落败时返回 `None`
    /// （与 Python 相同，不在本次调用内换下一条重试）。
    pub async fn claim(
        &self,
        now: Timestamp,
        lease_until: Timestamp,
        filter: &ClaimFilter,
    ) -> Result<Option<ClaimedOutboxMessage>, OutboxError> {
        let now_text = utc_isoformat(now);
        let mut tx = self.pool.begin().await?;
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT id, event_key, topic, payload::text AS payload, payload_version, attempt \
             FROM outboxmessage WHERE ",
        );
        push_claimable(&mut query, &now_text);
        if let Some(event_key) = &filter.event_key {
            query.push(" AND event_key = ").push_bind(event_key.clone());
        }
        if let Some(topic) = &filter.topic {
            query.push(" AND topic = ").push_bind(topic.clone());
        }
        if !filter.exclude_topics.is_empty() {
            query
                .push(" AND topic <> ALL(")
                .push_bind(filter.exclude_topics.clone())
                .push(")");
        }
        if let Some(handled) = &filter.handled {
            query
                .push(" AND (topic = ANY(")
                .push_bind(handled.exact.clone())
                .push(") OR EXISTS (SELECT 1 FROM unnest(")
                .push_bind(handled.prefixes.clone())
                .push("::text[]) AS p(prefix) WHERE starts_with(topic, p.prefix)))");
        }
        query.push(" ORDER BY id LIMIT 1");
        let Some(row) = query.build().fetch_optional(&mut *tx).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let id: i32 = row.try_get("id")?;
        let attempt: i32 = row.try_get("attempt")?;
        let mut update = QueryBuilder::<Postgres>::new(
            "UPDATE outboxmessage SET status = 'processing', attempt = ",
        );
        update
            .push_bind(attempt + 1)
            .push(", lease_until = ")
            .push_bind(utc_isoformat(lease_until))
            .push(" WHERE id = ")
            .push_bind(id)
            .push(" AND attempt = ")
            .push_bind(attempt)
            .push(" AND ");
        push_claimable(&mut update, &now_text);
        let changed = update.build().execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        if changed == 0 {
            return Ok(None);
        }
        let payload: String = row.try_get("payload")?;
        Ok(Some(ClaimedOutboxMessage {
            message_id: i64::from(id),
            event_key: row.try_get("event_key")?,
            topic: row.try_get("topic")?,
            payload: parse_payload(i64::from(id), &payload)?,
            payload_version: row.try_get("payload_version")?,
            attempt: attempt + 1,
        }))
    }

    /// 按事件键认领（Python `claim_by_event_key`）。
    pub async fn claim_by_event_key(
        &self,
        event_key: &str,
        now: Timestamp,
        lease_until: Timestamp,
    ) -> Result<Option<ClaimedOutboxMessage>, OutboxError> {
        let filter = ClaimFilter {
            event_key: Some(event_key.to_owned()),
            ..ClaimFilter::default()
        };
        self.claim(now, lease_until, &filter).await
    }

    /// 只为当前 processing 拥有者续租。
    pub async fn renew(
        &self,
        message_id: i64,
        attempt: i32,
        lease_until: Timestamp,
    ) -> Result<bool, OutboxError> {
        let changed = sqlx::query(
            "UPDATE outboxmessage SET lease_until = $1 WHERE id = $2 AND status = 'processing' AND attempt = $3",
        )
        .bind(utc_isoformat(lease_until))
        .bind(id32(message_id))
        .bind(attempt)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(changed > 0)
    }

    /// 这条消息所属的事件最早什么时候入库：子投递按父事件算，父事件已被清理时按自己算。时间写坏时为空。
    pub async fn staged_at(
        &self,
        message: &ClaimedOutboxMessage,
    ) -> Result<Option<Timestamp>, OutboxError> {
        let parent = message.payload.get("event_key").and_then(Value::as_str);
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT created_at FROM outboxmessage WHERE id = $1 OR event_key = $2",
        )
        .bind(id32(message.message_id))
        .bind(parent)
        .fetch_all(&self.pool)
        .await?;
        let times: Result<Vec<Timestamp>, _> = rows.iter().map(|text| text.parse()).collect();
        Ok(times.ok().and_then(|times| times.into_iter().min()))
    }

    /// 当前拥有者标记完成，并在同一事务里去掉载荷里的凭据。
    pub async fn complete(
        &self,
        message_id: i64,
        attempt: i32,
        completed_at: Timestamp,
    ) -> Result<bool, OutboxError> {
        let mut tx = self.pool.begin().await?;
        let completed: Option<(String, Option<String>)> = sqlx::query_as(
            "UPDATE outboxmessage SET status = 'completed', completed_at = $1, lease_until = NULL \
             WHERE id = $2 AND status = 'processing' AND attempt = $3 \
             RETURNING topic, CASE WHEN topic = ANY($4) OR starts_with(topic, $5) THEN payload::text END",
        )
        .bind(utc_isoformat(completed_at))
        .bind(id32(message_id))
        .bind(attempt)
        .bind(credentials::CREDENTIAL_TOPICS.as_slice())
        .bind(EVENT_HANDLER_TOPIC_PREFIX)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((topic, payload)) = completed else {
            tx.rollback().await?;
            return Ok(false);
        };
        if let Some(text) = payload.and_then(|text| credentials::cleared_text(&topic, &text)) {
            sqlx::query("UPDATE outboxmessage SET payload = $1::json WHERE id = $2")
                .bind(text)
                .bind(id32(message_id))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// 当前拥有者释放租约等待重试，或写入死信。
    pub async fn retry(
        &self,
        message_id: i64,
        attempt: i32,
        next_retry_at: Timestamp,
        last_error: &str,
        dead: bool,
    ) -> Result<bool, OutboxError> {
        let changed = sqlx::query(
            "UPDATE outboxmessage SET status = $1, next_retry_at = $2, lease_until = NULL, last_error = $3 \
             WHERE id = $4 AND status = 'processing' AND attempt = $5",
        )
        .bind(if dead { "dead" } else { "pending" })
        .bind(utc_isoformat(next_retry_at))
        .bind(last_error)
        .bind(id32(message_id))
        .bind(attempt)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(changed > 0)
    }

    /// 在独立短事务内冻结子投递记录并标记父消息已展开（Python `stage_fanout`）。
    ///
    /// 先以空更新锁定并核对父消息的 `attempt`；父消息已带展开标记时什么也不做。
    pub async fn stage_fanout(
        &self,
        message: &ClaimedOutboxMessage,
        intents: &[OutboxIntent],
        now: Timestamp,
    ) -> Result<(), OutboxError> {
        let mut tx = self.pool.begin().await?;
        let locked = sqlx::query(
            "UPDATE outboxmessage SET lease_until = lease_until \
             WHERE id = $1 AND status = 'processing' AND attempt = $2",
        )
        .bind(id32(message.message_id))
        .bind(message.attempt)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if locked == 0 {
            tx.rollback().await?;
            return Err(OutboxError::LeaseLost("Outbox 事件展开凭证已失效".into()));
        }
        let text: String =
            sqlx::query_scalar("SELECT payload::text FROM outboxmessage WHERE id = $1")
                .bind(id32(message.message_id))
                .fetch_one(&mut *tx)
                .await?;
        let mut payload = parse_payload(message.message_id, &text)?;
        if payload
            .get(EVENT_FANOUT_COMPLETE_FIELD)
            .is_some_and(mp_runtime::progress::truthy)
        {
            tx.rollback().await?;
            return Ok(());
        }
        for intent in intents {
            stage(&mut tx, intent, now).await?;
        }
        payload.insert(EVENT_FANOUT_COMPLETE_FIELD.into(), Value::Bool(true));
        sqlx::query("UPDATE outboxmessage SET payload = $1::json WHERE id = $2")
            .bind(pyjson::dumps_default(&Value::Object(payload)))
            .bind(id32(message.message_id))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// 主键列是 `integer`。
fn id32(id: i64) -> i32 {
    i32::try_from(id).unwrap_or(i32::MAX)
}
