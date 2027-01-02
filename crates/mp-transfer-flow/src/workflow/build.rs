//! 由请求构造整理任务，以及手动整理时的历史判定与旧结果清理（`_build_transfer_tasks`）。

use std::collections::BTreeSet;

use mp_history::retry::{FileFingerprint, RetryPolicy};
use mp_history::{TransferHistorySnapshot, transfer_history};
use mp_meta::MediaType;
use mp_storage::FileItem;
use mp_storage::instances::StorageSnapshot;
use mp_transfer::error::TransferError;
use mp_transfer::planner::build_planning_input;
use mp_transfer::task::TransferTask;
use serde_json::Value;

use super::{FlowEnv, FlowTask, TransferFlow, TransferRequest, bind_item, truthy};
use crate::candidates::{Candidate, ContinueCallback, resolve_download_history};
use crate::error::{FlowError, FlowResult};
use crate::files::{display_name, file_key, media_year_conflict, path_text};
use crate::meta::{CandidatePlanner, InheritedMeta};
use crate::submission::{ReceiptState, SubmissionCollector};

/// `_build_transfer_tasks` 的上下文。
pub(super) struct BuildContext<'a> {
    pub(super) env: &'a FlowEnv,
    pub(super) request: &'a TransferRequest,
    pub(super) planner: &'a CandidatePlanner<'a>,
    pub(super) inherited: &'a InheritedMeta,
    pub(super) batch_mtype: Option<MediaType>,
    pub(super) batch_id: &'a str,
    pub(super) background: bool,
    pub(super) preview: bool,
    pub(super) snapshot: Option<&'a StorageSnapshot>,
    pub(super) policy: &'a RetryPolicy<'a>,
    pub(super) continue_callback: ContinueCallback<'a>,
    /// 请求开始时的队列取消世代。
    pub(super) cancel_epoch: u64,
}

/// `_build_transfer_tasks` 的结果。
pub(super) struct BuiltTasks {
    pub(super) tasks: Vec<FlowTask>,
    pub(super) all_success: bool,
    pub(super) errors: Vec<String>,
    pub(super) skipped_history_count: usize,
    pub(super) skipped_torrents: BTreeSet<(String, String)>,
}

impl Default for BuiltTasks {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            all_success: true,
            errors: Vec::new(),
            skipped_history_count: 0,
            skipped_torrents: BTreeSet::new(),
        }
    }
}

fn is_successful_move(history: &TransferHistorySnapshot) -> bool {
    history.status
        && history
            .row
            .mode
            .as_deref()
            .is_some_and(|mode| !mode.is_empty() && mode.contains("move"))
}

impl TransferFlow {
    /// `_get_manual_transfer_history`。
    pub(super) async fn manual_history(
        &self,
        conn: &mut sqlx::PgConnection,
        policy: &RetryPolicy<'_>,
        item: &FileItem,
        include_move_dest: bool,
        aliases: &[String],
    ) -> FlowResult<Option<TransferHistorySnapshot>> {
        let Some(path) = path_text(item).filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let storage = item.storage.as_deref();
        let extra: Vec<String> = if aliases.iter().any(|a| Some(a.as_str()) != storage) {
            aliases.to_vec()
        } else {
            Vec::new()
        };
        let history = policy.resolve_history(conn, &path, storage, &extra).await?;
        if history.is_some() || !include_move_dest {
            return Ok(history);
        }
        let mut references: Vec<Option<String>> = vec![item.storage.clone()];
        for alias in aliases {
            if !references.contains(&Some(alias.clone())) {
                references.push(Some(alias.clone()));
            }
        }
        for reference in references {
            if let Some(row) =
                transfer_history::get_by_dest(conn, &path, reference.as_deref()).await?
            {
                let snapshot = TransferHistorySnapshot::project(row, policy);
                if is_successful_move(&snapshot) {
                    return Ok(Some(snapshot));
                }
            }
        }
        Ok(None)
    }

    /// `_request_durable_transfer_retry`：旧历史返回 `None`。
    pub(crate) async fn request_durable_retry(
        &self,
        history: &TransferHistorySnapshot,
        requested_by: &str,
    ) -> Option<(bool, String)> {
        let task_id = history
            .row
            .transfer_task_id
            .as_deref()
            .filter(|t| !t.is_empty())?;
        let reason = format!("用户请求重试整理历史 #{}", history.row.id);
        match self
            .execution
            .request_retry(task_id, &reason, requested_by)
            .await
        {
            Ok(result) => Some((result.accepted, result.message)),
            Err(error) => {
                tracing::warn!(
                    "登记 durable 整理重试失败：history_id={} task_id={task_id} error={error}",
                    history.row.id
                );
                Some((false, "整理任务暂时无法重试，请稍后重试".into()))
            }
        }
    }

    /// 历史的目标位置是否已是其他成功记录的文件（洗版覆盖后两条记录同路径），是则重新整理前不能当旧目标删除。
    /// 拒绝覆盖的失败记录由调用方按是否确认重新整理决定，这里不拦。
    pub(crate) async fn target_taken_over(
        &self,
        env: &FlowEnv,
        history: &TransferHistorySnapshot,
    ) -> FlowResult<bool> {
        if history.refused_existing_target() {
            return Ok(false);
        }
        let mut conn = self.deps.pool.acquire().await?;
        let snapshot = StorageSnapshot::new(&env.storages);
        let owner =
            transfer_history::other_target_owner(&mut conn, &history.row, &snapshot).await?;
        if let Some(owner) = owner {
            tracing::info!(
                "重新整理历史 #{}：{} 已是整理记录 #{owner} 的文件，予以保留",
                history.row.id,
                history.row.dest.as_deref().unwrap_or_default()
            );
        }
        Ok(owner.is_some())
    }

    /// `_delete_manual_transfer_history`：放弃旧任务、删除旧目标与历史。
    pub(crate) async fn delete_manual_history(
        &self,
        env: &FlowEnv,
        policy: &RetryPolicy<'_>,
        history: &TransferHistorySnapshot,
        snapshot: Option<&StorageSnapshot>,
    ) -> FlowResult<(bool, String)> {
        if let Some(task_id) = history
            .row
            .transfer_task_id
            .as_deref()
            .filter(|t| !t.is_empty())
        {
            let recovery =
                mp_history::TransferRecovery::new(self.deps.pool.clone(), self.deps.clock.clone());
            let discard = recovery
                .discard_corrupt_by_history(task_id, history.row.id)
                .await?;
            if !discard.discarded {
                return Ok((false, discard.message));
            }
        }
        if let Some(dest) = history
            .row
            .dest_fileitem
            .as_ref()
            .filter(|v| truthy(Some(v)))
            && !is_successful_move(history)
            && !self.target_taken_over(env, history).await?
        {
            let Value::Object(dest) = dest else {
                return Ok((
                    false,
                    "目标文件历史数据无效，请删除该整理记录后从文件管理重新整理".into(),
                ));
            };
            let Ok(mut dest_item) = mp_transfer::snapshot::fileitem_from_payload(dest) else {
                return Ok((
                    false,
                    "目标文件历史数据无效，请删除该整理记录后从文件管理重新整理".into(),
                ));
            };
            if let Some(snapshot) = snapshot {
                bind_item(snapshot, &mut dest_item);
            }
            let dest_path = path_text(&dest_item).unwrap_or_default();
            if dest_item.storage.as_deref().is_none_or(str::is_empty) || dest_path.is_empty() {
                return Ok((
                    false,
                    "目标文件历史数据缺少存储或路径，请检查该整理记录".into(),
                ));
            }
            let rules = self.deps.rules.current();
            let deleter = mp_history::MediaFileDeleter::new(
                &self.deps.storage,
                &env.storages,
                &env.directories,
                &rules.media_exts,
            )
            .keeping(&rules.unfinished_exts);
            let outcome: Result<Option<(bool, String)>, String> = async {
                if deleter.exists(&dest_item).await.map_err(|e| e.0)? {
                    let removed = deleter.delete_media_file(&dest_item).await.map_err(|e| e.0)?;
                    if !removed && deleter.exists(&dest_item).await.map_err(|e| e.0)? {
                        return Ok(Some((
                            false,
                            format!(
                                "旧目标文件 {dest_path} 删除失败，请检查媒体库权限，或手动删除该文件后重试"
                            ),
                        )));
                    }
                }
                Ok(None)
            }
            .await;
            match outcome {
                Ok(Some(failure)) => return Ok(failure),
                Ok(None) => {}
                Err(_) => {
                    return Ok((
                        false,
                        format!("无法确认旧目标文件 {dest_path} 的状态，请检查存储后重试"),
                    ));
                }
            }
        }
        let mut conn = self.deps.pool.acquire().await?;
        transfer_history::delete_non_durable(&mut conn, history.row.id).await?;
        policy.clear_transfer_failures(
            history.row.src.as_deref(),
            Some(history.row.src_storage.as_str()),
        );
        Ok((true, String::new()))
    }

    /// `_build_transfer_tasks`：历史去重、下载历史与元数据、构建任务并准入（后台）或登记作业视图（同步）。
    /// 出错或取消时 `built` 保留已登记的任务，由调用方撤销。
    #[allow(clippy::too_many_lines)]
    pub(super) async fn build_tasks(
        &self,
        conn: &mut sqlx::PgConnection,
        ctx: &BuildContext<'_>,
        items: Vec<Candidate>,
        submission: &mut SubmissionCollector,
        built: &mut BuiltTasks,
    ) -> FlowResult<()> {
        let request = ctx.request;
        let explicit_identity = request.media_source.is_some() || request.media_id.is_some();
        let mut cleanup_assigned = false;
        for (item, bluray) in items {
            let interrupted = self.stopped.load(std::sync::atomic::Ordering::SeqCst)
                || ctx.continue_callback.is_some_and(|callback| !callback());
            if interrupted {
                return Err(FlowError::Interrupted);
            }
            let file_path = path_text(&item).unwrap_or_default();
            let file_name = crate::files::base_name(&file_path);
            let storage = item
                .storage
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "local".into());
            let aliases = ctx
                .snapshot
                .map(|s| s.get_aliases(&storage))
                .unwrap_or_default();
            if (!request.force || request.reorganize || (request.manual && explicit_identity))
                && !ctx.preview
            {
                let mut history = self
                    .manual_history(
                        conn,
                        ctx.policy,
                        &item,
                        request.manual && request.reorganize,
                        &aliases,
                    )
                    .await?;
                if let Some(found) = history.clone()
                    && request.manual
                    && (request.reorganize || !found.status)
                {
                    if !request.reorganize
                        && !explicit_identity
                        && let Some((accepted, message)) = self
                            .request_durable_retry(&found, "manual_reorganize")
                            .await
                    {
                        if accepted {
                            submission.record(&item, ReceiptState::RetryWait, Some(&message), None);
                            tracing::info!("{message}");
                        } else {
                            submission.record(&item, ReceiptState::Failed, Some(&message), None);
                            built.all_success = false;
                            tracing::error!("{message}");
                            built.errors.push(message);
                        }
                        continue;
                    }
                    // 没有确认重新整理时，拒绝覆盖所指向的已有文件不属于失败任务，不能随历史一起删除。
                    let found = if request.reorganize {
                        found
                    } else {
                        found.without_refused_target()
                    };
                    let (deleted, message) = self
                        .delete_manual_history(ctx.env, ctx.policy, &found, ctx.snapshot)
                        .await?;
                    if !deleted {
                        submission.record(&item, ReceiptState::Failed, Some(&message), None);
                        built.all_success = false;
                        tracing::error!("{message}");
                        built.errors.push(message);
                        continue;
                    }
                    tracing::info!("{file_path} 已清理旧整理记录，继续重新整理。");
                    history = None;
                }
                if let Some(found) = history {
                    let fingerprint = FileFingerprint {
                        size: item.size,
                        modify_time: item.modify_time,
                        fileid: item.fileid.clone().filter(|f| !f.is_empty()),
                    };
                    let description = ctx.policy.describe_history_gate(Some(&found), &fingerprint);
                    let mut skip = true;
                    if !request.manual {
                        let action = ctx.policy.evaluate_history_gate(
                            Some(&found),
                            &fingerprint,
                            Some(found.retry_count),
                        );
                        if !action.is_skip() {
                            tracing::info!("{file_path} 命中{description}，重新送入整理");
                            skip = false;
                        }
                    }
                    if skip {
                        let message = format!("{} 已整理过", display_name(&item));
                        submission.record(
                            &item,
                            if found.status {
                                ReceiptState::Skipped
                            } else {
                                ReceiptState::Failed
                            },
                            Some(&message),
                            None,
                        );
                        built.skipped_history_count += 1;
                        if !found.status {
                            built.all_success = false;
                        }
                        let hash = request
                            .download_hash
                            .clone()
                            .or_else(|| found.row.download_hash.clone());
                        let downloader = request
                            .downloader
                            .clone()
                            .or_else(|| found.row.downloader.clone());
                        if let (Some(hash), Some(downloader)) = (
                            hash.filter(|h| !h.is_empty()),
                            downloader.filter(|d| !d.is_empty()),
                        ) {
                            built.skipped_torrents.insert((hash, downloader));
                        }
                        tracing::info!(
                            "{file_path} 已整理过（{description}），如需重新处理，请删除整理记录。"
                        );
                        built.errors.push(message);
                        continue;
                    }
                }
            }
            let download_history = resolve_download_history(
                conn,
                &ctx.env.directories,
                &file_path,
                bluray,
                request.download_hash.as_deref(),
            )
            .await?;
            let file_meta = ctx
                .planner
                .build_file_context(
                    conn,
                    &item,
                    download_history.as_ref(),
                    ctx.inherited.get(&file_key(&item)),
                )
                .await?;
            let Some(file_meta) = file_meta else {
                let message = format!("{file_name} 无法识别有效信息");
                submission.record(&item, ReceiptState::Failed, Some(&message), None);
                built.all_success = false;
                tracing::error!("{message}");
                built.errors.push(message);
                continue;
            };
            let (downloader, download_hash) = match &download_history {
                Some(history)
                    if request.downloader.is_none() || request.download_hash.is_none() =>
                {
                    (history.downloader.clone(), history.download_hash.clone())
                }
                _ => (request.downloader.clone(), request.download_hash.clone()),
            };
            let mut task_media = request.mediainfo.clone();
            if !request.manual
                && task_media
                    .as_ref()
                    .is_some_and(|media| media_year_conflict(&file_meta, media))
            {
                task_media = None;
            }
            let mut task = TransferTask::new(item.clone());
            task.meta = Some(file_meta);
            task.mediainfo = task_media;
            task.media_source.clone_from(&request.media_source);
            task.media_id.clone_from(&request.media_id);
            task.mtype = ctx.batch_mtype;
            task.target_directory.clone_from(&request.target_directory);
            task.target_storage.clone_from(&request.target_storage);
            task.target_path.clone_from(&request.target_path);
            task.transfer_type.clone_from(&request.transfer_type);
            task.scrape = request.scrape;
            task.library_type_folder = request.library_type_folder;
            task.library_category_folder = request.library_category_folder;
            task.downloader = downloader;
            task.download_hash = download_hash;
            task.manual = Some(request.manual);
            task.background = Some(ctx.background);
            task.preview = Some(ctx.preview);
            let cleanup_intent = if !ctx.preview && !cleanup_assigned {
                request.cleanup_dest_fileitem.as_ref()
            } else {
                None
            };
            if let Some(snapshot) = ctx.snapshot {
                task.bind_storage_identity(snapshot.clone());
            }
            task.bind_planning_input(build_planning_input(&task, cleanup_intent)?)?;
            if let Some(admission) = &request.recovery_admission
                && item.storage.as_deref() == Some(admission.storage.as_str())
                && path_text(&item).as_deref() == Some(admission.src_path.as_str())
            {
                task.bind_admission_task_id(admission.task_id.clone());
                self.leases.bind_claimed(&mut task, admission)?;
                task.bind_planning_input(admission.planning_input.clone())?;
                if let Some(checkpoint) = &admission.checkpoint {
                    task.bind_plan_checkpoint(checkpoint.clone());
                }
            }
            let flow_task = FlowTask {
                task,
                download_history,
                transfer_batch_id: Some(ctx.batch_id.to_owned()),
                meta_restored: false,
                terminal_settled: false,
            };
            let queued = if ctx.background {
                match Box::pin(self.put_to_queue_at(flow_task, ctx.cancel_epoch)).await {
                    Ok(queued) => queued,
                    Err(FlowError::Interrupted) => return Err(FlowError::Interrupted),
                    Err(error) => {
                        tracing::error!("{} 加入整理队列失败：{error}", display_name(&item));
                        self.forget_transfer_scan(
                            request.downloader.as_deref(),
                            request.download_hash.as_deref(),
                        );
                        let message =
                            if matches!(error, FlowError::Transfer(TransferError::Conflict(_))) {
                                error.to_string()
                            } else {
                                "未能加入整理队列，请稍后重试".to_owned()
                            };
                        built
                            .errors
                            .push(format!("{} {message}", display_name(&item)));
                        submission.record(
                            &item,
                            ReceiptState::Failed,
                            Some(&message),
                            request.target_path.as_deref(),
                        );
                        built.all_success = false;
                        continue;
                    }
                }
            } else {
                let mut flow_task = flow_task;
                let queued = self.put_to_jobview(&mut flow_task);
                if queued {
                    self.register_batch_task(&flow_task);
                    built.tasks.push(flow_task);
                } else {
                    tracing::debug!("{file_name} 已在整理列表中，跳过");
                }
                queued
            };
            if ctx.background {
                if queued {
                    submission.record(
                        &item,
                        ReceiptState::Accepted,
                        Some("已添加到整理队列"),
                        request.target_path.as_deref(),
                    );
                    tracing::info!("{file_name} 已添加到整理队列");
                } else {
                    tracing::debug!("{file_name} 已在整理队列中，跳过");
                }
            }
            if queued && cleanup_intent.is_some() {
                cleanup_assigned = true;
            }
            if !queued && request.manual {
                submission.record(
                    &item,
                    ReceiptState::Failed,
                    Some("已在整理队列中，请等待当前任务结束后重新整理"),
                    None,
                );
                built.all_success = false;
                built.errors.push(format!(
                    "{file_name} 已在整理队列中，请等待当前任务结束后重新整理"
                ));
            }
        }
        Ok(())
    }
}
