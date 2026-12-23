//! 有任务被删除后清理用不到的标签（Python `_task_del_unused_tags`）。

use std::collections::HashMap;
use std::sync::Arc;

use mp_downloader::pyfmt::truthy;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_plugin::{PluginContext, PluginResult};
use serde_json::Value;
use tracing::{error, info};

use crate::Shared;
use crate::config::Config;
use crate::titles::TitleCache;
use crate::torrent::clean_unused;

/// 各下载器上次增量同步的编号。
pub(crate) type SyncIds = tokio::sync::Mutex<HashMap<String, Value>>;

/// 检查每个下载器：第一次只记下编号，之后发现有任务被删除才清理。
pub(crate) async fn run(
    ctx: &PluginContext,
    shared: &Shared,
    config: &Config,
    ids: &SyncIds,
    clients: Vec<(String, Arc<Qbittorrent>)>,
) -> PluginResult<()> {
    let mut ids = ids.lock().await;
    for (name, client) in &clients {
        if ctx.is_stopping() {
            return Ok(());
        }
        let Some(api) = client.api() else {
            continue;
        };
        let last = ids.get(name).cloned();
        let data = match api
            .sync_maindata(&last.clone().unwrap_or(Value::from(0)))
            .await
        {
            Ok(data) => data,
            Err(cause) => {
                error!("下载器 {name} 查询任务变化失败：{cause}");
                continue;
            }
        };
        let next = data.get("rid").cloned();
        let next = next.or_else(|| last.clone()).unwrap_or(Value::from(0));
        ids.insert(name.clone(), next);
        // 完整数据说明下载器重启过，没有可以比较的变化。
        if last.is_none() || data.get("full_update").is_some_and(truthy) {
            continue;
        }
        if data.get("torrents_removed").is_some_and(truthy) {
            info!("下载器 {name} 有任务被删除，清理未使用的标签");
            let titles = TitleCache::load(ctx).await?.owned(config);
            clean_unused(shared, config, name, client, &titles).await;
        }
    }
    Ok(())
}
