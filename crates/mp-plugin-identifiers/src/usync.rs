//! 识别词单向同步（原 `USyncIdentifiers`）：订阅自带的识别词同步到全局识别词。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mp_plugin::{Form, Manifest, Plugin, PluginContext, PluginResult, Subscription};
use mp_runtime::event::{BoxFuture, Event, EventKind, EventType};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tracing::info;

use crate::ledger::{Ledger, Place};
use crate::{IdentifierHost, edit_words, flag};

/// 登记信息，照抄原插件。
pub static USYNC: Manifest = Manifest {
    desc: "单向同步订阅自定义识别词至全局词表",
    icon: "https://raw.githubusercontent.com/wikrin/MoviePilot-Plugins/main/icons/unisync_a.png",
    author: "Attente",
    author_url: "https://github.com/wikrin",
    order: 12,
    events: &[
        Subscription {
            event: EventType::SubscribeAdded,
            method: "handle_subscribe_added",
        },
        Subscription {
            event: EventType::SubscribeDeleted,
            method: "handle_subscribe_deleted_or_completed",
        },
        Subscription {
            event: EventType::SubscribeComplete,
            method: "handle_subscribe_deleted_or_completed",
        },
        Subscription {
            event: EventType::SubscribeModified,
            method: "handle_subscribe_updated",
        },
    ],
    ..Manifest::new("USyncIdentifiers", "识别词单向同步", "1.0.0")
};

/// 插件数据：每个订阅写过的识别词，格式同 Python 版。
const SUBSCRIPTIONS_KEY: &str = "FullIdentifiers";
/// 插件数据：订阅也要用、但由所有者手写的行。Python 版没有这一项，也不看它。
const HANDWRITTEN_KEY: &str = "HandwrittenIdentifiers";
/// “立即运行一次”的延迟，同原插件。
const ONCE_DELAY: Duration = Duration::from_secs(3);

struct USync {
    host: Arc<dyn IdentifierHost>,
    ctx: PluginContext,
    enabled: bool,
}

pub(crate) async fn create(
    host: Arc<dyn IdentifierHost>,
    ctx: PluginContext,
    config: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let enabled = flag(&config, "enabled", false);
    if flag(&config, "onlyonce", false) {
        info!("订阅识别词同步：立即运行一次");
        let (once, context) = (Arc::clone(&host), ctx.clone());
        ctx.later("立即运行一次", ONCE_DELAY, async move {
            sync_all(&*once, context).await
        });
        if let Value::Object(saved) = json!({"enabled": enabled, "onlyonce": false}) {
            ctx.save_config(&saved).await?;
        }
    }
    Ok(Arc::new(USync { host, ctx, enabled }))
}

async fn load(ctx: &PluginContext, db: &mut PgConnection) -> PluginResult<Ledger> {
    let subscriptions = ctx.data_in(db, SUBSCRIPTIONS_KEY).await?;
    let handwritten = ctx.data_in(db, HANDWRITTEN_KEY).await?;
    Ok(Ledger::new(subscriptions, handwritten.as_ref()))
}

/// 只写有变化的，免得每次事件都改库。
async fn store(
    ctx: &PluginContext,
    db: &mut PgConnection,
    before: &Ledger,
    after: Ledger,
) -> PluginResult<()> {
    if before.subscriptions != after.subscriptions {
        let value = Value::Object(after.subscriptions);
        ctx.save_data_in(db, SUBSCRIPTIONS_KEY, &value).await?;
    }
    if before.handwritten != after.handwritten {
        let value = Value::from(after.handwritten);
        ctx.save_data_in(db, HANDWRITTEN_KEY, &value).await?;
    }
    Ok(())
}

/// 订阅的识别词按行拆开；没有填时为空。
fn split(words: Option<&str>) -> Vec<&str> {
    match words {
        None | Some("") => Vec::new(),
        Some(words) => words.split('\n').collect(),
    }
}

/// 同步一个订阅；`ended` 为已经删除或完成，撤下它写的行。
///
/// 以数据库里现在的识别词为准：重复或迟到的事件得到同样的结果，已经删掉的订阅按撤下处理。
async fn sync_one(
    host: &dyn IdentifierHost,
    ctx: PluginContext,
    id: i64,
    ended: bool,
) -> PluginResult<()> {
    let changed = edit_words(host, move |db, mut list| {
        Box::pin(async move {
            let words: Option<Option<String>> =
                sqlx::query_scalar("SELECT custom_words FROM subscribe WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *db)
                    .await?;
            let words = words.flatten().filter(|_| !ended);
            let words = split(words.as_deref());
            let before = load(&ctx, db).await?;
            let key = id.to_string();
            if before.unchanged(&key, &words)
                || words.is_empty() && !before.subscriptions.contains_key(&key)
            {
                return Ok((None, false));
            }
            let mut after = before.clone();
            let changed = after.assign(&mut list, &key, &words, Place::Same);
            store(&ctx, db, &before, after).await?;
            Ok((changed.then_some(list), changed))
        })
    })
    .await?;
    if changed {
        info!("订阅 {id} 的识别词已同步到全局识别词");
    }
    Ok(())
}

/// 同步全部订阅，并撤下已经不存在的订阅留下的行。
async fn sync_all(host: &dyn IdentifierHost, ctx: PluginContext) -> PluginResult<()> {
    let count = edit_words(host, move |db, mut list| {
        Box::pin(async move {
            let rows: Vec<(i32, Option<String>)> =
                sqlx::query_as("SELECT id, custom_words FROM subscribe ORDER BY id")
                    .fetch_all(&mut *db)
                    .await?;
            let words: HashMap<String, Vec<&str>> = rows
                .iter()
                .map(|(id, words)| (id.to_string(), split(words.as_deref())))
                .collect();
            let before = load(&ctx, db).await?;
            let mut after = before.clone();
            for id in before.subscriptions.keys() {
                if words.get(id).is_none_or(Vec::is_empty) {
                    after.assign(&mut list, id, &[], Place::Same);
                }
            }
            let mut count = 0;
            for (id, _) in &rows {
                let id = id.to_string();
                if let Some(words) = words.get(&id).filter(|words| !words.is_empty()) {
                    after.assign(&mut list, &id, words, Place::Top);
                    count += 1;
                }
            }
            store(&ctx, db, &before, after).await?;
            Ok((Some(list), count))
        })
    })
    .await?;
    info!("已同步 {count} 个订阅的识别词");
    Ok(())
}

impl Plugin for USync {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(form()) })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            let ended = matches!(
                event.event_type,
                EventKind::Broadcast(EventType::SubscribeDeleted | EventType::SubscribeComplete)
            );
            match event.event_data["subscribe_id"].as_i64() {
                Some(id) => sync_one(&*self.host, self.ctx.clone(), id, ended).await,
                None => Ok(()),
            }
        })
    }
}

fn form() -> Form {
    let switch = |model: &str, label: &str| {
        json!({
            "component": "VCol",
            "props": {"cols": 6, "md": 3},
            "content": [{"component": "VSwitch", "props": {"model": model, "label": label}}],
        })
    };
    Form {
        conf: vec![json!({"component": "VForm", "content": [{
            "component": "VRow",
            "content": [switch("enabled", "启用插件"), switch("onlyonce", "立即运行一次")],
        }]})],
        model: Map::from_iter([
            ("enabled".to_owned(), Value::from(false)),
            ("onlyonce".to_owned(), Value::from(false)),
        ]),
    }
}
