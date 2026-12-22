//! 订阅候选的下载冷却（Python `_active_download_failure_fingerprints`）：下载失败台账里仍在退避期的资源本轮不再提交。

use std::collections::HashMap;

use indexmap::IndexMap;
use mp_history::download_failure::DownloadFailureSnapshot;

use super::BatchPort;
use crate::records::failure::{FailureContext, build_download_failure_fingerprint};
use crate::records::{download_scope, is_subscribe_source};
use crate::submission::DownloadContext;
use crate::submission::chain::record_parts;

fn fingerprint(
    context: &DownloadContext,
    backoff: bool,
    source: Option<&str>,
    downloader: Option<&str>,
) -> Option<String> {
    let (media, meta, torrent) = record_parts(context);
    let scope = if backoff {
        download_scope(downloader, torrent.as_ref())
    } else {
        String::new()
    };
    build_download_failure_fingerprint(
        FailureContext {
            media: media.as_ref(),
            meta: meta.as_ref(),
            torrent: torrent.as_ref(),
        },
        backoff,
        source,
        &scope,
    )
}

/// `_build_download_failure_fingerprint(context)`（普通失败指纹）。
pub(super) fn failure_fingerprint(context: &DownloadContext) -> Option<String> {
    fingerprint(context, false, None, None)
}

/// 只对订阅来源查询普通失败与整包退避，按候选的普通失败指纹返回仍有效的记录；台账读不到时记日志并按没有冷却
/// 处理。
pub(super) async fn active_failures<P: BatchPort + ?Sized>(
    port: &P,
    contexts: &[DownloadContext],
    source: Option<&str>,
    downloader: Option<&str>,
) -> IndexMap<String, DownloadFailureSnapshot> {
    if !is_subscribe_source(source) {
        return IndexMap::new();
    }
    let related: IndexMap<String, Option<String>> = contexts
        .iter()
        .filter_map(|context| {
            let extra = fingerprint(context, true, source, downloader);
            Some((failure_fingerprint(context)?, extra))
        })
        .collect();
    let mut fingerprints: Vec<String> = Vec::new();
    for (own, extra) in &related {
        for item in std::iter::once(own).chain(extra) {
            if !fingerprints.contains(item) {
                fingerprints.push(item.clone());
            }
        }
    }
    if fingerprints.is_empty() {
        return IndexMap::new();
    }
    let records = match port.active_failures(&fingerprints).await {
        Ok(records) => records,
        Err(error) => {
            tracing::error!("查询下载失败冷却失败：{error}");
            return IndexMap::new();
        }
    };
    related
        .into_iter()
        .filter_map(|(own, extra)| {
            let record = std::iter::once(&own)
                .chain(&extra)
                .find_map(|item| records.get(item))
                .cloned()?;
            Some((own, record))
        })
        .collect()
}

/// 候选中仍处于下载冷却的资源，按搜索资源键返回；范围与批量下载相同（Python `_subscription_candidate_cooldowns`）。
pub async fn candidate_cooldowns<P: BatchPort + ?Sized>(
    port: &P,
    contexts: &[DownloadContext],
    source: Option<&str>,
    downloader: Option<&str>,
) -> HashMap<String, DownloadFailureSnapshot> {
    let records = active_failures(port, contexts, source, downloader).await;
    contexts
        .iter()
        .filter_map(|context| {
            let id = context.torrent.as_ref()?.get("search_resource_id")?;
            let record = records.get(&failure_fingerprint(context)?)?;
            Some((id.as_str()?.to_owned(), record.clone()))
        })
        .collect()
}
