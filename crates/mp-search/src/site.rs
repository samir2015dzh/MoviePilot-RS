//! 删除站点后清理搜索范围（Python `app/chain/search/site.py`）。

use mp_media::text::truthy;
use serde_json::{Value, json};
use sqlx::{PgPool, Row as _};

/// 清理后的搜索站点（系统配置 `IndexerSites`）；不需要改动时为 `None`。
///
/// `site_id` 为 `"*"` 表示全部站点已删除。
#[must_use]
pub fn without_site(selected: &Value, site_id: &Value) -> Option<Value> {
    if !truthy(Some(site_id)) {
        return None;
    }
    if site_id == "*" {
        return Some(json!([]));
    }
    let mut sites = selected.as_array()?.clone();
    let at = sites.iter().position(|id| id == site_id)?;
    sites.remove(at);
    Some(Value::Array(sites))
}

/// 从系统配置 `IndexerSites` 中移除已删除的站点；读取与写回在同一事务内锁定配置行。
///
/// # Errors
///
/// 数据库错误。
pub async fn remove_site(pool: &PgPool, site_id: &Value) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT id, value::text AS value FROM systemconfig WHERE key = 'IndexerSites' \
         ORDER BY id LIMIT 1 FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let (id, selected) = match row {
        Some(row) => {
            let text: Option<String> = row.try_get("value")?;
            let value = text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();
            (Some(row.try_get::<i32, _>("id")?), value)
        }
        None => (None, Value::Null),
    };
    let Some(value) = without_site(&selected, site_id).filter(|value| *value != selected) else {
        return Ok(());
    };
    let text = value.to_string();
    if let Some(id) = id {
        sqlx::query("UPDATE systemconfig SET value = CAST($2 AS json) WHERE id = $1")
            .bind(id)
            .bind(text)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('IndexerSites', CAST($1 AS json))",
        )
        .bind(text)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}
