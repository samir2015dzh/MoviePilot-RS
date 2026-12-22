//! 站点与过滤规则组的引用清理（Python `app/application/site/mutation.py` 的 `SiteReferenceMutationService` 与
//! `app/application/rules.py` 的 `SyncRuleGroupMutationService`）。
//!
//! 系统配置与全部订阅在一个事务里改写，先锁配置再锁订阅；不发布 `SubscribeModified`（与 Python 一致）。

use jiff::Timestamp;
use mp_media::text::{py_str, truthy};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Row};

use crate::error::{SubscribeError, SubscribeResult};
use crate::model::{SubscriptionPatch, SubscriptionSnapshot};
use crate::repository;
use crate::service::SubscriptionService;

const RSS_SITES: &str = "RssSites";
const RULE_GROUPS: &str = "UserFilterRuleGroups";
const RULE_GROUP_LISTS: [&str; 3] = [
    "SearchFilterRuleGroups",
    "SubscribeFilterRuleGroups",
    "BestVersionFilterRuleGroups",
];
const DEFAULT_CONFIGS: [&str; 2] = ["DefaultMovieSubscribeConfig", "DefaultTvSubscribeConfig"];

/// 锁定的一项系统配置。
struct LockedConfig {
    key: &'static str,
    id: Option<i32>,
    value: Value,
}

async fn lock_config(conn: &mut PgConnection, key: &'static str) -> SubscribeResult<LockedConfig> {
    let row = sqlx::query(
        "SELECT id, value::text AS value FROM systemconfig WHERE key = $1 \
         ORDER BY id LIMIT 1 FOR UPDATE",
    )
    .bind(key)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(LockedConfig {
            key,
            id: None,
            value: Value::Null,
        });
    };
    let text: Option<String> = row.try_get("value")?;
    let value = text
        .as_deref()
        .map_or(Ok(Value::Null), serde_json::from_str);
    Ok(LockedConfig {
        key,
        id: Some(row.try_get("id")?),
        value: value.map_err(|error| SubscribeError::Json(format!("{key}: {error}")))?,
    })
}

impl LockedConfig {
    async fn store(&self, conn: &mut PgConnection, value: &Value) -> SubscribeResult<()> {
        let query = if let Some(id) = self.id {
            sqlx::query("UPDATE systemconfig SET value = $2::text::json WHERE id = $1").bind(id)
        } else {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json)")
                .bind(self.key)
        };
        query.bind(value.to_string()).execute(conn).await?;
        Ok(())
    }

    /// Python `value or default`。
    fn or(&self, default: Value) -> Value {
        if truthy(Some(&self.value)) {
            self.value.clone()
        } else {
            default
        }
    }
}

/// 改写全部订阅的一个列表字段；内容没有变化的订阅不写。
async fn rewrite_subscriptions(
    conn: &mut PgConnection,
    now: Timestamp,
    field: &str,
    current: impl Fn(&SubscriptionSnapshot) -> Option<&Value>,
    rewrite: impl Fn(&[Value]) -> Vec<Value>,
) -> SubscribeResult<Vec<i64>> {
    let mut changed = Vec::new();
    for row in repository::list_for_reference_rewrite(conn).await? {
        let original = current(&row).and_then(Value::as_array).cloned();
        let original = original.unwrap_or_default();
        let updated = rewrite(&original);
        if updated == original {
            continue;
        }
        let mut fields = Map::new();
        fields.insert(field.to_owned(), Value::Array(updated));
        let patch = SubscriptionPatch::new(fields)?;
        repository::stage_update(conn, &row, &patch, now).await?;
        changed.push(row.id);
    }
    Ok(changed)
}

/// 去掉已删除的站点；`*` 清空全部。
fn without_site(sites: &[Value], site_id: &Value) -> Vec<Value> {
    let kept = sites
        .iter()
        .filter(|site| site_id != "*" && *site != site_id);
    kept.cloned().collect()
}

/// 只保留仍存在的规则组名称并去重。
fn valid_groups(names: &[Value], valid: &[&str]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for name in names.iter().map(py_str) {
        if valid.contains(&name.as_str()) && !out.contains(&json!(name)) {
            out.push(name.into());
        }
    }
    out
}

fn items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

impl SubscriptionService {
    /// 站点删除后移除 `RssSites` 与全部订阅里的引用；`site_id` 为 `"*"` 时清空。返回改写的订阅主键。
    ///
    /// # Errors
    ///
    /// `site_id` 不是整数或 `"*"`，或数据库错误（均不写入）。
    pub async fn remove_site_references(&self, site_id: &Value) -> SubscribeResult<Vec<i64>> {
        if site_id != "*" && !site_id.is_i64() {
            return Err(SubscribeError::Invalid(
                "站点引用清理只接受整数 ID 或通配符 *".into(),
            ));
        }
        let mut tx = self.pool().begin().await?;
        let rss = lock_config(&mut tx, RSS_SITES).await?;
        let listed: Vec<Value> = items(Some(&rss.value))
            .iter()
            .filter(|site| site.is_i64())
            .cloned()
            .collect();
        let kept = Value::Array(without_site(&listed, site_id));
        if kept != rss.or(json!([])) {
            rss.store(&mut tx, &kept).await?;
        }
        let changed = rewrite_subscriptions(
            &mut tx,
            self.now(),
            "sites",
            |row| row.sites.as_ref(),
            |sites| without_site(sites, site_id),
        )
        .await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// 规则组定义变更后，清理默认配置与全部订阅里已不存在的名称。`definitions` 为变更事件携带的定义，与库中不一致
    /// （已被后来的请求修改）时不写入。返回改写的订阅主键。
    ///
    /// # Errors
    ///
    /// 定义已被其他请求修改，或数据库错误（均不写入）。
    pub async fn reconcile_rule_groups(&self, definitions: &Value) -> SubscribeResult<Vec<i64>> {
        let definitions: Vec<Value> = items(Some(definitions))
            .iter()
            .filter(|group| group.is_object())
            .cloned()
            .collect();
        let names = definitions
            .iter()
            .filter_map(|group| group["name"].as_str());
        let valid: Vec<&str> = names.filter(|name| !name.is_empty()).collect();
        let mut tx = self.pool().begin().await?;
        let stored = lock_config(&mut tx, RULE_GROUPS).await?;
        let target = Value::Array(definitions.clone());
        if stored.value != target {
            if stored.or(json!([])) != target {
                return Err(SubscribeError::Invalid(
                    "规则组已被其他请求修改，请重新读取后再试".into(),
                ));
            }
            stored.store(&mut tx, &target).await?;
        }
        for key in RULE_GROUP_LISTS {
            let config = lock_config(&mut tx, key).await?;
            let kept = Value::Array(valid_groups(items(Some(&config.value)), &valid));
            if kept != config.or(json!([])) {
                config.store(&mut tx, &kept).await?;
            }
        }
        for key in DEFAULT_CONFIGS {
            let config = lock_config(&mut tx, key).await?;
            let mut value = config.value.as_object().cloned().unwrap_or_default();
            let groups = value.get("filter_groups").cloned();
            let kept = Value::Array(valid_groups(items(groups.as_ref()), &valid));
            let unchanged = match groups.filter(|groups| truthy(Some(groups))) {
                Some(groups) => groups == kept,
                None => kept == json!([]),
            };
            if !unchanged {
                value.insert("filter_groups".into(), kept);
            }
            let value = Value::Object(value);
            if value != config.or(json!({})) {
                config.store(&mut tx, &value).await?;
            }
        }
        let changed = rewrite_subscriptions(
            &mut tx,
            self.now(),
            "filter_groups",
            |row| row.filter_groups.as_ref(),
            |groups| valid_groups(groups, &valid),
        )
        .await?;
        tx.commit().await?;
        Ok(changed)
    }
}
