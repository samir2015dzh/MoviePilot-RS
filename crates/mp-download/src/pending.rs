//! 待确认下载核对（工单 #57；Python `app/chain/download/pending.py` 的 `list_pending_downloads` 至
//! `_settle_confirmed_pending`，`app/application/download/pending.py` 的 `ConfirmedPendingDownload` 与
//! `PendingReconciliationResult`）。
//!
//! 下载器已受理添加请求、但任务确认超时的提交由下载链写成待确认记录（#56）。本模块按记录里已知的种子
//! 哈希逐条复核：持任务锁后二次读取记录（并发核对只结算一次）；同一下载器在提交时或之后已写下载历史的
//! 直接转正；否则向下载器核对（下载器未实现核对时按哈希查任务列表兜底），确认后补记下载历史与
//! `download.added*` 意图（#54 的原子写入），明确拒绝或保护期满仍查不到时释放，其余记一次核对时间。
//!
//! 核对后更新订阅状态见 `mp-subscribe` 的 `completion`（#80）；定时整理前的核对由 #59 接入。
//!
//! # 与 Python 的有意差异
//!
//! - 写库失败的待确认记录留在内存里，读取前先补写（[`crate::unsaved`]），不像 Python 那样把两处的记录合并返回；
//!   查询失败按没有记录处理。
//! - 转正结算写库失败返回错误（Python 抛出异常，同样中断本轮核对，已处理的记录保持已处理）。

use std::collections::BTreeSet;

use mp_downloader::qbittorrent::{PendingCheckRequest, SelectionContext};
use mp_downloader::{PendingDownloadCheckResult, PendingDownloadCheckStatus};
use mp_history::download_pending::{self as repo, DownloadPendingSnapshot};
use mp_meta::ParseOptions;
use mp_recognize::MediaInfo;
use mp_torrent::TorrentContent;
use mp_torrent::domain::EpisodeSelection;
use serde_json::{Map, Value};
use tracing::{debug, error, info, warn};

use crate::locks::DOWNLOADER_TASK_LOCKS;
use crate::records::pending::{
    build_pending_target_key, deserialize_episode_selection, is_music, restore_channel,
    restore_media, restore_meta, restore_torrent, strict_int_list,
};
use crate::submission::chain::{Accepted, SettleArgs};
use crate::submission::context::record_media;
use crate::submission::{DownloadContext, DownloadSubmitter, SubmissionError, TorrentInfo};

/// 待确认提交在下载器核对确认并补记下载历史后的回执（Python `ConfirmedPendingDownload`）。
#[derive(Debug, Clone)]
pub struct ConfirmedPendingDownload {
    /// 被转正的原待确认记录。
    pub record: DownloadPendingSnapshot,
    /// 按快照重建的最小下载上下文（订阅完成与进度记账用）。
    pub context: DownloadContext,
    /// 实际下载器名称。
    pub downloader: Option<String>,
    /// 下载器中的任务哈希。
    pub download_hash: String,
}

/// 一次待确认核对的汇总（Python `PendingReconciliationResult`）。
#[derive(Debug, Clone, Default)]
pub struct PendingReconciliationResult {
    /// 已确认并完成下载历史结算的记录。
    pub confirmed: Vec<ConfirmedPendingDownload>,
    /// 仍未确认（保护期内未查到或下载器查询出错），继续拦截同目标。
    pub still_pending: Vec<DownloadPendingSnapshot>,
    /// 因明确拒绝或保护期满且下载器确认缺失而释放的记录。
    pub released: Vec<DownloadPendingSnapshot>,
}

/// 单条记录的核对结果。
enum Outcome {
    Confirmed(Box<ConfirmedPendingDownload>),
    Pending,
    Released,
    /// 已被并发核对结算或释放。
    AlreadyGone,
}

fn payload(record: &DownloadPendingSnapshot) -> Option<&Map<String, Value>> {
    record.payload.as_ref()
}

fn payload_get<'a>(record: &'a DownloadPendingSnapshot, key: &str) -> Option<&'a Value> {
    payload(record).and_then(|map| map.get(key))
}

fn payload_str(record: &DownloadPendingSnapshot, key: &str) -> Option<String> {
    match payload_get(record, key) {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

/// `str(payload.get(key) or "")`。
fn payload_text(record: &DownloadPendingSnapshot, key: &str) -> String {
    match payload_get(record, key) {
        Some(value) if mp_media::text::truthy(Some(value)) => mp_history::py::py_text(value),
        _ => String::new(),
    }
}

/// 快照里的目标集号：非空列表时取其中的整数（不含布尔），否则为 `None`。
fn payload_episodes(record: &DownloadPendingSnapshot) -> Option<BTreeSet<i64>> {
    match payload_get(record, "episodes") {
        Some(Value::Array(items)) if !items.is_empty() => Some(
            strict_int_list(payload_get(record, "episodes"))
                .unwrap_or_default()
                .into_iter()
                .collect(),
        ),
        _ => None,
    }
}

fn non_empty(text: Option<&str>) -> Option<String> {
    text.filter(|t| !t.is_empty()).map(str::to_owned)
}

/// 按待确认记录的脱敏快照重建最小下载上下文（Python `_build_confirmed_context`）。
#[must_use]
pub fn build_confirmed_context(
    record: &DownloadPendingSnapshot,
    options: &ParseOptions,
) -> DownloadContext {
    let restored = restore_media(record);
    let mut media_fields = Map::new();
    media_fields.insert("title".into(), Value::from(restored.title.clone()));
    media_fields.insert(
        "year".into(),
        restored.year.clone().map_or(Value::Null, Value::from),
    );
    media_fields.insert("type".into(), Value::from(restored.media_type.as_str()));
    media_fields.insert(
        "media_source".into(),
        restored
            .media_source
            .clone()
            .map_or(Value::Null, Value::from),
    );
    media_fields.insert(
        "media_id".into(),
        restored.media_id.clone().map_or(Value::Null, Value::from),
    );
    media_fields.insert("category".into(), Value::from(restored.category.clone()));
    media_fields.insert("episode_group".into(), restored.episode_group.clone());
    let mut media = MediaInfo::from_dict(&media_fields).unwrap_or_default();
    if let Some(poster) = restored.poster_path.clone() {
        media.set("poster_path", Value::from(poster));
    }
    if let Some(backdrop) = restored.backdrop_path.clone() {
        media.set("backdrop_path", Value::from(backdrop));
    }
    let meta = restore_meta(record, restored.media_type, options);
    let raw_torrent = restore_torrent(record);
    let mut torrent_fields = Map::new();
    torrent_fields.insert("site".into(), raw_torrent.site);
    torrent_fields.insert("site_name".into(), raw_torrent.site_name);
    torrent_fields.insert("title".into(), Value::from(raw_torrent.title));
    torrent_fields.insert("description".into(), raw_torrent.description);
    torrent_fields.insert("size".into(), raw_torrent.size);
    torrent_fields.insert("pri_order".into(), raw_torrent.pri_order);
    let torrent = TorrentInfo::from_dict(&torrent_fields);
    let mut context = DownloadContext::new(meta, media, torrent);
    if let Some(Value::Object(map)) = payload_get(record, "subscription_download") {
        context.subscription_download = Some(map.clone());
    }
    if let Some(Value::Object(map)) = payload_get(record, "origin_media") {
        context.origin_media = Some(map.clone());
    }
    if let Some(selected) = strict_int_list(payload_get(record, "selected_episodes")) {
        context.selected_episodes = Some(selected);
    } else if let Some(episodes) = record.episodes.as_ref().filter(|e| !e.is_empty()) {
        context.selected_episodes = Some(episodes.clone());
    }
    context.confirmed_full_coverage =
        mp_media::text::truthy(payload_get(record, "confirmed_full_coverage"));
    context
}

impl DownloadSubmitter {
    /// `list_pending_downloads`：只读查询待确认记录（按目标键、订阅主键或全部），不访问下载器；查询失败只记
    /// 错误日志并返回空列表。
    pub async fn list_pending_downloads(
        &self,
        target_keys: Option<&[String]>,
        subscription_id: Option<i64>,
    ) -> Vec<DownloadPendingSnapshot> {
        let fetched = match self.pool.acquire().await {
            Ok(mut conn) => {
                crate::unsaved::flush(&mut conn).await;
                match (target_keys, subscription_id) {
                    (Some(keys), _) => repo::list_by_target_keys(&mut conn, keys).await,
                    (None, Some(id)) => repo::list_by_subscription_id(&mut conn, id).await,
                    (None, None) => repo::list_all(&mut conn).await,
                }
                .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        };
        let fetched = fetched.unwrap_or_else(|error| {
            error!("查询待确认下载状态失败：{error}");
            Vec::new()
        });
        let mut records: Vec<DownloadPendingSnapshot> = Vec::new();
        for item in fetched {
            if let Some(slot) = records
                .iter_mut()
                .find(|existing| existing.pending_key == item.pending_key)
            {
                *slot = item;
            } else {
                records.push(item);
            }
        }
        records
    }

    /// `clear_pending_downloads_for_media`：媒体已确认入库时清理该目标的待确认记录，返回清理数量。
    pub async fn clear_pending_downloads_for_media(&self, media: Option<&MediaInfo>) -> u64 {
        let target_key = build_pending_target_key(media.map(record_media).as_ref());
        if target_key.is_empty() {
            return 0;
        }
        crate::unsaved::forget(&target_key);
        let deleted = match self.pool.acquire().await {
            Ok(mut conn) => repo::delete_by_target_key(&mut conn, &target_key)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        deleted.unwrap_or_else(|error| {
            error!("清理待确认下载状态失败：{error}");
            0
        })
    }

    /// `reconcile_pending_downloads`：按已知种子标识向下载器重新核对待确认提交，分别转正结算、续保或释放。
    /// 没有待确认记录时不访问下载器。
    ///
    /// # Errors
    ///
    /// 转正结算写下载历史与 Outbox 意图失败（Python 抛出异常，本轮剩余记录不再核对）。
    pub async fn reconcile_pending_downloads(
        &self,
        target_keys: Option<&[String]>,
        subscription_id: Option<i64>,
    ) -> Result<PendingReconciliationResult, SubmissionError> {
        let mut candidates = self
            .list_pending_downloads(target_keys, subscription_id)
            .await;
        // 官方版提交的音乐下载还原不出媒体，转正会记成电影，留着不动。
        candidates.retain(|record| !is_music(record));
        let mut result = PendingReconciliationResult::default();
        if candidates.is_empty() {
            return Ok(result);
        }
        let now_time = self.now_text();
        for record in candidates {
            match self.reconcile_single(&record, &now_time).await? {
                Outcome::Confirmed(item) => result.confirmed.push(*item),
                Outcome::Released => result.released.push(record),
                Outcome::Pending => result.still_pending.push(record),
                Outcome::AlreadyGone => {}
            }
        }
        Ok(result)
    }

    /// `_reconcile_single_pending`：在任务锁内完成单条记录的复核、幂等转正或超期释放。
    async fn reconcile_single(
        &self,
        record: &DownloadPendingSnapshot,
        now_time: &str,
    ) -> Result<Outcome, SubmissionError> {
        let keys: Vec<String> = if record.hashes.is_empty() {
            vec![record.pending_key.clone()]
        } else {
            record.hashes.clone()
        };
        let work = async {
            let current = match self.reload_pending(record).await {
                Ok(Some(current)) => current,
                Ok(None) => return Ok(Outcome::AlreadyGone),
                // 读不到不等于已经处理完：当作还在等待，下一轮再核对。
                Err(error) => {
                    error!("复核读取待确认下载状态失败：{error}");
                    return Ok(Outcome::Pending);
                }
            };
            if let Some(settled_hash) = self.find_settled_history(&current).await {
                self.delete_pending(&current.pending_key).await;
                let context = build_confirmed_context(&current, &self.settings().parse_options);
                let downloader = current.downloader.clone();
                return Ok(Outcome::Confirmed(Box::new(ConfirmedPendingDownload {
                    record: current,
                    context,
                    downloader,
                    download_hash: settled_hash,
                })));
            }
            let check = self.query_in_downloader(&current).await;
            match check.status {
                PendingDownloadCheckStatus::Confirmed
                    if check
                        .download_hash
                        .as_deref()
                        .is_some_and(|h| !h.is_empty()) =>
                {
                    let confirmed = self.settle_confirmed(&current, &check).await?;
                    return Ok(Outcome::Confirmed(Box::new(confirmed)));
                }
                PendingDownloadCheckStatus::Rejected => {
                    self.delete_pending(&current.pending_key).await;
                    warn!(
                        "待确认下载任务核对后被下载器拒绝，已释放保护：{}（{}）",
                        py_opt(current.torrent_name.as_deref()),
                        check.message
                    );
                    return Ok(Outcome::Released);
                }
                PendingDownloadCheckStatus::NotFound if now_time >= current.expires_at.as_str() => {
                    self.delete_pending(&current.pending_key).await;
                    warn!(
                        "待确认下载任务在保护期（截止 {}）内未出现在下载器中，已释放保护并允许重新尝试：{}",
                        current.expires_at,
                        py_opt(current.torrent_name.as_deref())
                    );
                    return Ok(Outcome::Released);
                }
                _ => {}
            }
            self.touch_checked(&current.pending_key, now_time).await;
            Ok(Outcome::Pending)
        };
        Box::pin(DOWNLOADER_TASK_LOCKS.hold(&keys, work)).await
    }

    /// `_reload_pending_record`：持锁后二次读取，防止并发核对重复结算。
    async fn reload_pending(
        &self,
        record: &DownloadPendingSnapshot,
    ) -> Result<Option<DownloadPendingSnapshot>, String> {
        let mut conn = self.pool.acquire().await.map_err(|e| e.to_string())?;
        repo::get_by_key(&mut conn, &record.pending_key)
            .await
            .map_err(|e| e.to_string())
    }

    /// `_delete_pending_record`：删除已确认或已释放的记录（失败只记错误日志）。
    async fn delete_pending(&self, pending_key: &str) {
        let deleted = match self.pool.acquire().await {
            Ok(mut conn) => repo::delete_by_key(&mut conn, pending_key)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(error) = deleted {
            error!("删除待确认下载状态失败：{error}");
        }
    }

    /// `_touch_pending_checked`：记录一次未命中的核对时间，不延长保护窗口。
    async fn touch_checked(&self, pending_key: &str, checked_at: &str) {
        let touched = match self.pool.acquire().await {
            Ok(mut conn) => repo::touch_checked(&mut conn, pending_key, checked_at)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(error) = touched {
            debug!("更新待确认下载核对时间失败：{error}");
        }
    }

    /// `_find_settled_history_for_pending`：同一下载器实例在提交时或之后写入的历史作为已结算凭据，返回其
    /// 任务哈希。
    async fn find_settled_history(&self, record: &DownloadPendingSnapshot) -> Option<String> {
        let downloader = record.downloader.as_deref().filter(|d| !d.is_empty())?;
        if record.hashes.is_empty() {
            return None;
        }
        let candidates: Vec<String> = record
            .hashes
            .iter()
            .flat_map(|h| [h.to_lowercase(), h.to_uppercase()])
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let histories = match self.pool.acquire().await {
            Ok(mut conn) => mp_history::download_history::get_by_hashes(
                &mut conn,
                &candidates,
                Some(downloader),
            )
            .await
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        let histories = match histories {
            Ok(rows) => rows,
            Err(error) => {
                debug!("幂等检查待确认下载历史失败：{error}");
                return None;
            }
        };
        histories.into_iter().find_map(|item| {
            let date = item.date.as_deref().filter(|d| !d.is_empty())?;
            (date >= record.submitted_at.as_str())
                .then_some(item.download_hash)
                .flatten()
        })
    }

    /// `_query_pending_in_downloader`：调用下载器核对待确认哈希；读取历史或调用下载器失败时保持待确认。
    async fn query_in_downloader(
        &self,
        record: &DownloadPendingSnapshot,
    ) -> PendingDownloadCheckResult {
        let downloader = non_empty(record.downloader.as_deref());
        if record.hashes.is_empty() {
            return PendingDownloadCheckResult::status(
                PendingDownloadCheckStatus::NotFound,
                downloader,
            );
        }
        let task_hashes: BTreeSet<String> = record.hashes.iter().cloned().collect();
        let previous = match self.confirmed_selection(&task_hashes).await {
            Ok(previous) => previous,
            Err(error) => {
                warn!("核对待确认任务时读取下载历史失败，继续保持待确认：{error}");
                return PendingDownloadCheckResult {
                    message: format!("读取下载历史失败：{error}"),
                    ..PendingDownloadCheckResult::status(
                        PendingDownloadCheckStatus::QueryError,
                        downloader,
                    )
                };
            }
        };
        let request = PendingCheckRequest {
            hashes: record.hashes.clone(),
            downloader: downloader.clone(),
            selection: SelectionContext {
                episodes: payload_episodes(record),
                custom_words: payload_str(record, "custom_words"),
                episode_selection: payload_get(record, "episode_selection")
                    .and_then(deserialize_episode_selection)
                    .map(|item| EpisodeSelection {
                        season: item.season,
                        source_season: item.source_season,
                        episode_map: item.episode_map,
                    }),
                confirmed_selection: previous,
                user_specified: mp_media::text::truthy(payload_get(record, "user_specified")),
            },
        };
        if let Some(result) = self.runtime.confirm_pending_download(&request).await {
            return result;
        }
        // 下载器未实现核对（Python 第三方插件下载器）时，按哈希查任务列表兜底。
        self.fallback_list_torrents(record).await
    }

    /// `_fallback_confirm_via_list_torrents`。
    async fn fallback_list_torrents(
        &self,
        record: &DownloadPendingSnapshot,
    ) -> PendingDownloadCheckResult {
        let downloader = non_empty(record.downloader.as_deref());
        let Some(torrents) = self
            .runtime
            .list_torrents(None, Some(&record.hashes), downloader.as_deref(), true)
            .await
        else {
            return PendingDownloadCheckResult::status(
                PendingDownloadCheckStatus::QueryError,
                downloader,
            );
        };
        let expected: BTreeSet<String> = record.hashes.iter().map(|h| h.to_lowercase()).collect();
        for torrent in torrents {
            let hash = torrent.hash.clone().unwrap_or_default();
            if expected.contains(&hash.to_lowercase()) {
                return PendingDownloadCheckResult {
                    status: PendingDownloadCheckStatus::Confirmed,
                    downloader: non_empty(torrent.downloader.as_deref()).or(downloader),
                    download_hash: Some(hash),
                    layout: Some("Original".to_owned()),
                    message: "添加下载成功".to_owned(),
                };
            }
        }
        PendingDownloadCheckResult::status(PendingDownloadCheckStatus::NotFound, downloader)
    }

    /// `_settle_confirmed_pending`：已在下载器确认的记录补齐下载历史与事件，再删除待确认状态。
    async fn settle_confirmed(
        &self,
        record: &DownloadPendingSnapshot,
        check: &PendingDownloadCheckResult,
    ) -> Result<ConfirmedPendingDownload, SubmissionError> {
        let context = build_confirmed_context(record, &self.settings().parse_options);
        let hash = check.download_hash.clone().unwrap_or_default();
        let episodes = payload_episodes(record);
        let raw_dir = payload_text(record, "download_dir");
        let fallback_dir = if raw_dir.is_empty() {
            ".".to_owned()
        } else {
            mp_naming::pypath::normalize(&raw_dir)
        };
        let file_list: Vec<String> = match payload_get(record, "file_list") {
            Some(Value::Array(items)) => items.iter().map(mp_history::py::py_text).collect(),
            _ => Vec::new(),
        };
        let download_dir = self
            .actual_download_dir(check.downloader.as_deref(), &hash, &fallback_dir)
            .await;
        let task_hashes: BTreeSet<String> = record.hashes.iter().cloned().collect();
        let previous = self.confirmed_selection(&task_hashes).await.ok().flatten();
        let accepted_files = self
            .accepted_task_files(&hash, check.downloader.as_deref())
            .await;
        let (Some(meta), Some(media), Some(torrent)) = (
            context.meta.as_ref(),
            context.media.as_ref(),
            context.torrent.as_ref(),
        ) else {
            unreachable!("build_confirmed_context 总会还原媒体、元数据与种子");
        };
        let folder_name = payload_text(record, "folder_name");
        let empty_torrent = TorrentContent::Bytes(Vec::new());
        let settle = SettleArgs {
            torrent,
            media,
            meta,
            content: &empty_torrent,
            folder_name: &folder_name,
            file_list: &file_list,
            download_dir: &download_dir,
            download_episodes: payload_str(record, "download_episodes"),
            episodes: episodes.clone(),
            channel: restore_channel(payload_get(record, "channel")),
            source: record.source.clone(),
            userid: payload_get(record, "userid")
                .cloned()
                .unwrap_or(Value::Null),
            username: payload_str(record, "username"),
            custom_words: payload_str(record, "custom_words"),
            downloader_scope: {
                let scope = payload_text(record, "downloader_scope");
                if scope.is_empty() {
                    record.downloader.clone().unwrap_or_default()
                } else {
                    scope
                }
            },
        };
        let accepted = Accepted {
            downloader: check.downloader.as_deref(),
            layout: check.layout.as_deref(),
            message: &check.message,
        };
        let selection = self.selection_for(&context, episodes.as_ref());
        self.settle_accepted(
            &settle,
            &context,
            &accepted,
            &hash,
            previous.as_ref(),
            accepted_files.as_deref(),
            selection.as_ref(),
        )
        .await?;
        self.delete_pending(&record.pending_key).await;
        info!(
            "待确认下载任务已在下载器确认：{}（下载器={}，hash={hash}），已补齐下载历史并清除待确认状态",
            py_opt(record.torrent_name.as_deref()),
            py_opt(check.downloader.as_deref())
        );
        Ok(ConfirmedPendingDownload {
            record: record.clone(),
            context,
            downloader: check.downloader.clone(),
            download_hash: hash,
        })
    }
}

fn py_opt(value: Option<&str>) -> String {
    value.map_or_else(|| "None".to_owned(), str::to_owned)
}
