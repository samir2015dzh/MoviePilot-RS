//! 插件的持久化：安装清单（系统配置 `UserInstalledPlugins`）、实例行（`plugininstance`，业务配置在
//! `config_data`）与插件数据（`plugindata`）。

use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_core::pyjson;
use serde_json::{Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgExecutor, PgPool, Row};

const INSTALLED: &str = "UserInstalledPlugins";

/// 一个插件实例的设置；`instance_id` 与 `source_id` 相同的是插件本体，不同的是共用代码的分身。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstanceRow {
    /// 实例标识。
    pub instance_id: String,
    /// 提供代码的插件标识。
    pub source_id: String,
    /// 自定义名称。
    pub name: Option<String>,
    /// 自定义描述。
    pub desc: Option<String>,
    /// 自定义图标。
    pub icon: Option<String>,
    /// 是否默认调用目标。
    pub is_default_target: bool,
    /// 是否应当加载。
    pub is_enabled: bool,
    /// 日志等级覆盖。
    pub log_level: Option<String>,
    /// 日志等级覆盖的失效时间。
    pub log_expires_at: Option<String>,
}

impl InstanceRow {
    /// 是否分身。
    #[must_use]
    pub fn is_clone(&self) -> bool {
        self.instance_id != self.source_id
    }

    /// 自定义名称，空白不算。
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.name.as_deref().filter(|name| !name.is_empty())
    }
}

/// 标识是否合法：字母开头，只含 ASCII 字母、数字与下划线，最长 128。
#[must_use]
pub fn is_valid_id(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphabetic())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Python `datetime.isoformat()`（UTC）：没有小数秒时省略。
pub(crate) fn iso(at: Timestamp) -> String {
    let at = at.to_zoned_datetime(TimeZone::UTC);
    if at.subsec_nanosecond() / 1000 == 0 {
        at.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        at.strftime("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}

fn parse(text: Option<&str>) -> Value {
    text.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// 插件表的读写。
#[derive(Debug, Clone)]
pub struct PluginStore {
    pool: PgPool,
}

const COLUMNS: &str = "SELECT instance_id, source_plugin_id, plugin_name, plugin_desc, plugin_icon, \
     is_default_target, is_enabled, log_level, log_expires_at FROM plugininstance";

fn instance(row: &PgRow) -> Result<InstanceRow, sqlx::Error> {
    Ok(InstanceRow {
        instance_id: row.try_get("instance_id")?,
        source_id: row.try_get("source_plugin_id")?,
        name: row.try_get("plugin_name")?,
        desc: row.try_get("plugin_desc")?,
        icon: row.try_get("plugin_icon")?,
        is_default_target: row.try_get("is_default_target")?,
        is_enabled: row.try_get("is_enabled")?,
        log_level: row.try_get("log_level")?,
        log_expires_at: row.try_get("log_expires_at")?,
    })
}

fn installed_list(text: Option<&str>) -> Vec<String> {
    match parse(text) {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::String(id) => Some(id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 本体行除身份外没有任何设置时回收；分身行本身就表示分身存在，不回收。
async fn reclaim(conn: &mut PgConnection, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM plugininstance WHERE instance_id = $1 AND source_plugin_id = $1 \
         AND config_data IS NULL AND NOT is_default_target AND NOT is_enabled \
         AND coalesce(log_level, '') = '' AND coalesce(log_expires_at, '') = '' \
         AND coalesce(plugin_name, '') = '' AND coalesce(plugin_desc, '') = '' \
         AND coalesce(plugin_icon, '') = ''",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

impl PluginStore {
    /// 使用连接池创建。
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 已安装的插件标识，按安装次序。
    pub async fn installed(&self) -> Result<Vec<String>, sqlx::Error> {
        let text: Option<Option<String>> = sqlx::query_scalar(
            "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
        )
        .bind(INSTALLED)
        .fetch_optional(&self.pool)
        .await?;
        Ok(installed_list(text.flatten().as_deref()))
    }

    /// 全部实例行，按建立次序；标识不合法的行跳过。
    pub async fn instances(&self) -> Result<Vec<InstanceRow>, sqlx::Error> {
        let sql = sqlx::AssertSqlSafe(format!("{COLUMNS} ORDER BY id"));
        let rows = sqlx::query(sql).fetch_all(&self.pool).await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in &rows {
            let row = instance(row)?;
            if is_valid_id(&row.instance_id) && is_valid_id(&row.source_id) {
                result.push(row);
            } else {
                tracing::warn!("插件实例表里有标识不合法的行，已跳过");
            }
        }
        Ok(result)
    }

    /// 一个实例的业务配置；没有配置时为空对象，空键去掉。
    pub async fn config(&self, id: &str) -> Result<Map<String, Value>, sqlx::Error> {
        let text: Option<Option<String>> = sqlx::query_scalar(
            "SELECT config_data::text FROM plugininstance WHERE instance_id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match parse(text.flatten().as_deref()) {
            Value::Object(mut config) => {
                config.retain(|key, _| !key.is_empty());
                config
            }
            _ => Map::new(),
        })
    }

    /// 保存业务配置；还没有行时按 `source_id` 建立，建出的行不会因此变成启用。
    pub async fn save_config(
        &self,
        id: &str,
        source_id: &str,
        config: &Map<String, Value>,
    ) -> Result<(), sqlx::Error> {
        let text = pyjson::dumps_default(&Value::Object(config.clone()));
        sqlx::query(
            "INSERT INTO plugininstance (instance_id, source_plugin_id, config_data, created_at, updated_at) \
             VALUES ($1, $2, CAST($3 AS json), $4, $4) \
             ON CONFLICT (instance_id) DO UPDATE \
             SET config_data = excluded.config_data, updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(source_id)
        .bind(text)
        .bind(iso(Timestamp::now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 清空业务配置与插件数据。
    pub async fn reset(&self, id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE plugininstance SET config_data = NULL, updated_at = $2 WHERE instance_id = $1",
        )
        .bind(id)
        .bind(iso(Timestamp::now()))
        .execute(&mut *tx)
        .await?;
        reclaim(&mut tx, id).await?;
        sqlx::query("DELETE FROM plugindata WHERE plugin_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }

    /// 启用插件本体：没有安装过时加入安装清单。已经安装并启用时返回 `false`。
    pub async fn enable_host(&self, id: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('systemconfig:' || $1, 0))")
            .bind(INSTALLED)
            .execute(&mut *tx)
            .await?;
        let current: Option<(i32, Option<String>)> = sqlx::query_as(
            "SELECT id, value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1 FOR UPDATE",
        )
        .bind(INSTALLED)
        .fetch_optional(&mut *tx)
        .await?;
        let text = current.as_ref().and_then(|(_, text)| text.as_deref());
        let mut installed = installed_list(text);
        let added = !installed.iter().any(|item| item == id);
        if added {
            installed.push(id.to_owned());
            let value = pyjson::dumps_default(&Value::from(installed));
            let query = match current {
                Some((row, _)) => {
                    sqlx::query("UPDATE systemconfig SET value = CAST($2 AS json) WHERE id = $1")
                        .bind(row)
                }
                None => sqlx::query(
                    "INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))",
                )
                .bind(INSTALLED),
            };
            query.bind(value).execute(&mut *tx).await?;
        }
        let changed = sqlx::query(
            "INSERT INTO plugininstance (instance_id, source_plugin_id, is_enabled, created_at, updated_at) \
             VALUES ($1, $1, true, $2, $2) \
             ON CONFLICT (instance_id) DO UPDATE SET is_enabled = true, updated_at = excluded.updated_at \
             WHERE NOT plugininstance.is_enabled",
        )
        .bind(id)
        .bind(iso(Timestamp::now()))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(added || changed)
    }

    /// 启用已有的实例行；不存在或已启用时返回 `false`。
    pub async fn enable(&self, id: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE plugininstance SET is_enabled = true, updated_at = $2 \
             WHERE instance_id = $1 AND NOT is_enabled",
        )
        .bind(id)
        .bind(iso(Timestamp::now()))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 停用，同时清除默认目标与日志等级覆盖，配置保留；不存在或已停用时返回 `false`。
    pub async fn disable(&self, id: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE plugininstance SET is_enabled = false, is_default_target = false, \
             log_level = NULL, log_expires_at = NULL, updated_at = $2 \
             WHERE instance_id = $1 AND is_enabled",
        )
        .bind(id)
        .bind(iso(Timestamp::now()))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 保存或清除（`None`）日志等级覆盖；插件本体还没有行时建立一行。
    pub async fn save_log_level(
        &self,
        id: &str,
        level: Option<(&str, Option<Timestamp>)>,
    ) -> Result<(), sqlx::Error> {
        let now = iso(Timestamp::now());
        let mut tx = self.pool.begin().await?;
        if let Some((level, expires_at)) = level {
            sqlx::query(
                "INSERT INTO plugininstance \
                 (instance_id, source_plugin_id, log_level, log_expires_at, created_at, updated_at) \
                 VALUES ($1, $1, $2, $3, $4, $4) \
                 ON CONFLICT (instance_id) DO UPDATE SET log_level = excluded.log_level, \
                 log_expires_at = excluded.log_expires_at, updated_at = excluded.updated_at",
            )
            .bind(id)
            .bind(level)
            .bind(expires_at.map(iso))
            .bind(now)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE plugininstance SET log_level = NULL, log_expires_at = NULL, updated_at = $2 \
                 WHERE instance_id = $1 AND (log_level IS NOT NULL OR log_expires_at IS NOT NULL)",
            )
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            reclaim(&mut tx, id).await?;
        }
        tx.commit().await
    }

    /// 一项插件数据；不存在或为 `null` 时返回 `None`。
    pub async fn data(&self, id: &str, key: &str) -> Result<Option<Value>, sqlx::Error> {
        Self::data_in(&self.pool, id, key).await
    }

    /// 同 [`Self::data`]，在调用方的事务里读。
    pub async fn data_in(
        db: impl PgExecutor<'_>,
        id: &str,
        key: &str,
    ) -> Result<Option<Value>, sqlx::Error> {
        let text: Option<Option<String>> = sqlx::query_scalar(
            "SELECT value::text FROM plugindata WHERE plugin_id = $1 AND key = $2",
        )
        .bind(id)
        .bind(key)
        .fetch_optional(db)
        .await?;
        Ok(match parse(text.flatten().as_deref()) {
            Value::Null => None,
            value => Some(value),
        })
    }

    /// 全部插件数据，按写入次序。
    pub async fn all_data(&self, id: &str) -> Result<IndexMap<String, Value>, sqlx::Error> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT key, value::text FROM plugindata WHERE plugin_id = $1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(key, value)| (key, parse(value.as_deref())))
            .collect())
    }

    /// 保存一项插件数据。
    pub async fn save_data(&self, id: &str, key: &str, value: &Value) -> Result<(), sqlx::Error> {
        Self::save_data_in(&self.pool, id, key, value).await
    }

    /// 同 [`Self::save_data`]，写在调用方的事务里。
    pub async fn save_data_in(
        db: impl PgExecutor<'_>,
        id: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO plugindata (plugin_id, key, value) VALUES ($1, $2, CAST($3 AS json)) \
             ON CONFLICT (plugin_id, key) DO UPDATE SET value = excluded.value",
        )
        .bind(id)
        .bind(key)
        .bind(pyjson::dumps_default(value))
        .execute(db)
        .await?;
        Ok(())
    }

    /// 删除一项插件数据。
    pub async fn delete_data(&self, id: &str, key: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM plugindata WHERE plugin_id = $1 AND key = $2")
            .bind(id)
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        for id in ["A", "AutoSignIn", "a_1"] {
            assert!(is_valid_id(id), "{id}");
        }
        for id in [
            "",
            "1a",
            "_a",
            "a-b",
            "a/b",
            "a.b",
            "插件",
            &"a".repeat(129),
        ] {
            assert!(!is_valid_id(id), "{id}");
        }
    }

    #[test]
    fn iso_time() {
        let at: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
        assert_eq!(iso(at), "2026-01-02T03:04:05+00:00");
        let at: Timestamp = "2026-01-02T03:04:05.0123456Z".parse().unwrap();
        assert_eq!(iso(at), "2026-01-02T03:04:05.012345+00:00");
    }
}
