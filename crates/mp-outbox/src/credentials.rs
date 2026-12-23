//! 去掉已完成记录里的凭据。
//!
//! 下载事件的载荷是下载时的上下文快照，带有站点 Cookie、下载地址（多数含有 passkey）与种子内容。派发时要原样交给
//! 处理器，完成后就没有人再读：两个版本都只认领 `pending` 与 `processing`，去重只看事件键，清理只看状态与完成时间。
//! 因此完成时清空，待投递、处理中与死信的记录不动。Python 版会一直留着。
//!
//! 只清空值、保留键：形状仍是合法的快照，回退到 Python 版也能读。

use std::sync::Arc;

use mp_core::pyjson;
use mp_runtime::event::EventType;
use serde_json::{Map, Value};
use sqlx::Row;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::model::{
    DOWNLOAD_ADDED_TOPIC, DOWNLOAD_MODULE_TOPIC, EVENT_HANDLER_TOPIC_PREFIX, OutboxError,
};
use crate::store::OutboxStore;

/// 载荷可能带有凭据的精确主题；另有 [`EVENT_HANDLER_TOPIC_PREFIX`] 开头的逐处理器投递。
///
/// `download.added.notification` 只有已渲染的消息，订阅、整理与 webhook 主题的载荷不含站点凭据。
pub(crate) const CREDENTIAL_TOPICS: [&str; 2] = [DOWNLOAD_ADDED_TOPIC, DOWNLOAD_MODULE_TOPIC];
/// `context.torrent_info` 里要清空的字段。
const TORRENT_FIELDS: [&str; 4] = ["site_cookie", "site_ua", "enclosure", "page_url"];
/// 每批读取的条数。
const BATCH: i64 = 50;
/// 每轮最多处理的批数。
const BATCHES_PER_RUN: usize = 10;

fn clear_torrent(payload: &mut Map<String, Value>) -> bool {
    let Some(torrent) = payload
        .get_mut("context")
        .and_then(|context| context.get_mut("torrent_info"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    for field in TORRENT_FIELDS {
        if let Some(value) = torrent.get_mut(field)
            && !value.is_null()
        {
            *value = Value::Null;
            changed = true;
        }
    }
    changed
}

/// 清空载荷里的凭据，返回有没有改动；与主题无关的载荷不动。
///
/// `torrent_content.value` 是磁力链接或种子文件，改成空文本而不是 `null`：Python 恢复快照时要求它是文本。
pub(crate) fn clear(topic: &str, payload: &mut Map<String, Value>) -> bool {
    if topic.starts_with(EVENT_HANDLER_TOPIC_PREFIX) {
        return payload.get("event_type").and_then(Value::as_str)
            == Some(EventType::DownloadAdded.value())
            && payload
                .get_mut("event_payload")
                .and_then(Value::as_object_mut)
                .is_some_and(clear_torrent);
    }
    if !CREDENTIAL_TOPICS.contains(&topic) {
        return false;
    }
    let mut changed = clear_torrent(payload);
    if let Some(value) = payload
        .get_mut("torrent_content")
        .and_then(|content| content.get_mut("value"))
        && value.as_str() != Some("")
    {
        *value = Value::String(String::new());
        changed = true;
    }
    changed
}

/// 清空载荷文本里的凭据；没有需要清空的内容或不是对象时返回 `None`。
pub(crate) fn cleared_text(topic: &str, text: &str) -> Option<String> {
    let Ok(Value::Object(mut payload)) = serde_json::from_str(text) else {
        return None;
    };
    clear(topic, &mut payload).then(|| pyjson::dumps_default(&Value::Object(payload)))
}

#[derive(Debug, Default)]
struct Progress {
    /// 已查看到的主键。
    after: i32,
    cleared: u64,
    done: bool,
}

/// 补清以前完成的记录（升级前的，或回退到 Python 版期间写入的）。
///
/// 按主键从头分批查看，每轮有上限，逐条更新，不长时间占用锁。进度只在内存里：每次启动重新查看一遍，清过的记录只读
/// 不写；看完之后本次运行不再查询，新完成的记录由 [`OutboxStore::complete`] 处理。
#[derive(Debug, Clone)]
pub struct CredentialCleanup {
    store: OutboxStore,
    progress: Arc<Mutex<Progress>>,
}

impl CredentialCleanup {
    /// 从头开始。
    #[must_use]
    pub fn new(store: OutboxStore) -> Self {
        Self {
            store,
            progress: Arc::default(),
        }
    }

    /// 处理一轮，返回是否已全部看完。
    ///
    /// # Errors
    ///
    /// 数据库出错；已处理的部分保留，下一轮接着做。
    pub async fn run(&self) -> Result<bool, OutboxError> {
        let mut progress = self.progress.lock().await;
        for _ in 0..BATCHES_PER_RUN {
            if progress.done {
                break;
            }
            self.batch(&mut progress).await?;
        }
        Ok(progress.done)
    }

    async fn batch(&self, progress: &mut Progress) -> Result<(), OutboxError> {
        let pool = self.store.pool();
        let rows = sqlx::query(
            "SELECT id, topic, payload::text AS payload FROM outboxmessage \
             WHERE id > $1 AND status = 'completed' AND (topic = ANY($2) OR starts_with(topic, $3)) \
             ORDER BY id LIMIT $4",
        )
        .bind(progress.after)
        .bind(CREDENTIAL_TOPICS.as_slice())
        .bind(EVENT_HANDLER_TOPIC_PREFIX)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        for row in &rows {
            let id: i32 = row.try_get("id")?;
            let topic: &str = row.try_get("topic")?;
            if let Some(text) = cleared_text(topic, row.try_get("payload")?) {
                let updated = sqlx::query(
                    "UPDATE outboxmessage SET payload = $1::json WHERE id = $2 AND status = 'completed'",
                )
                .bind(text)
                .bind(id)
                .execute(pool)
                .await?;
                progress.cleared += updated.rows_affected();
            }
            progress.after = id;
        }
        if i64::try_from(rows.len()).is_ok_and(|count| count < BATCH) {
            progress.done = true;
            if progress.cleared > 0 {
                info!(
                    "已去掉 {} 条已完成后台处理记录里的站点凭据",
                    progress.cleared
                );
            }
        }
        Ok(())
    }

    /// 处理一轮；失败只记录，不影响派发，下一轮再试。
    pub(crate) async fn run_logged(&self) {
        if let Err(error) = self.run().await {
            warn!("去掉已完成后台处理记录里的站点凭据失败，稍后重试：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn cleared(topic: &str, payload: &Value) -> Option<Value> {
        let text = cleared_text(topic, &payload.to_string())?;
        Some(serde_json::from_str(&text).unwrap())
    }

    #[test]
    fn only_credentials_of_download_events_are_cleared() {
        let context = json!({
            "meta_info": {"title": "甲"},
            "torrent_info": {
                "site": 1, "site_cookie": "c", "site_ua": "u", "site_proxy": true,
                "title": "t", "enclosure": "https://x/dl?passkey=p", "page_url": "https://x/1", "size": 1.0
            }
        });
        let clean = json!({
            "meta_info": {"title": "甲"},
            "torrent_info": {
                "site": 1, "site_cookie": null, "site_ua": null, "site_proxy": true,
                "title": "t", "enclosure": null, "page_url": null, "size": 1.0
            }
        });
        let added = json!({"hash": "h", "context": context});
        let expected = json!({"hash": "h", "context": clean});
        assert_eq!(cleared("download.added", &added), Some(expected.clone()));
        // 清过的不再改写。
        assert_eq!(cleared("download.added", &expected), None);

        let torrent = |value: &str| json!({"kind": "bytes", "value": value});
        let module =
            json!({"context": context, "torrent_content": torrent("ZA=="), "download_dir": "/d"});
        let expected =
            json!({"context": clean, "torrent_content": torrent(""), "download_dir": "/d"});
        assert_eq!(
            cleared("download.added.module", &module),
            Some(expected.clone())
        );
        assert_eq!(cleared("download.added.module", &expected), None);

        let child = |kind: &str, payload: &Value| json!({"event_type": kind, "handler_id": "p", "event_payload": payload});
        let expected = json!({"hash": "h", "context": clean});
        let topic = "event.handler.0a";
        assert_eq!(
            cleared(topic, &child("download.added", &added)),
            Some(child("download.added", &expected))
        );
        assert_eq!(cleared(topic, &child("transfer.complete", &added)), None);
        for topic in [
            "download.added.notification",
            "subscribe.added",
            "webhook.delivery",
        ] {
            assert_eq!(cleared(topic, &added), None, "{topic}");
        }
    }

    #[test]
    fn unexpected_shapes_are_left_alone() {
        for payload in [
            json!([]),
            json!({}),
            json!({"context": null}),
            json!({"context": {"torrent_info": "x"}}),
            json!({"torrent_content": null}),
            json!({"event_type": "download.added", "event_payload": 1}),
        ] {
            for topic in ["download.added", "download.added.module", "event.handler.a"] {
                assert_eq!(cleared(topic, &payload), None, "{topic} {payload}");
            }
        }
        assert_eq!(cleared_text("download.added", "不是 JSON"), None);
    }
}
