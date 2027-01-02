//! 执行已登记的整理任务：识别、规划、执行与失败收口（`_execute_transfer_tasks`、`__perform_transfer`）。

use mp_history::transfer_history;
use mp_meta::{MediaType, MetaInfo};
use mp_naming::{DirQuery, Namer, NoRenameHooks};
use mp_recognize::MediaInfo;
use mp_transfer::error::TransferError;
use mp_transfer::planner::{LocalSources, PlanningContext, TransferPlanner, build_planning_input};
use mp_transfer_exec::executor::{
    FAILURE_MESSAGE, JobSummary, MANUAL_REVIEW_MESSAGE, TaskExecutor, TransferFollowup,
};
use mp_transfer_exec::handler::HandlerEnv;
use mp_transfer_exec::transferinfo::TransferInfo;
use serde_json::{Map, Value};

use super::{
    Cleanup, FlowEnv, FlowTask, ForegroundManual, Performed, TransferFlow,
    apply_history_classification, bind_directory, history_media_type, validation_error,
};
use crate::candidates::ContinueCallback;
use crate::error::{FlowError, FlowResult, SOURCE_OFFLINE_MESSAGE};
use crate::files::path_text;
use crate::recognizer::{IdQuery, MetaQuery};
use crate::submission::{ExecutionReceipt, SubmissionCollector, build_preview_item};

impl TransferFlow {
    /// `__put_to_jobview`：固定存储身份；手动整理先清掉已退出执行的旧终态视图。
    pub(crate) fn put_to_jobview(&self, task: &mut FlowTask) -> bool {
        if task.task.manual == Some(true) {
            self.jobs.remove_task(&task.task.fileitem, true);
        }
        self.jobs.add_task(&task.job_ref(), "waiting")
    }

    /// `_cancel_unexecuted_tasks`。
    pub(super) fn cancel_unexecuted(&self, tasks: &[FlowTask]) {
        for task in tasks {
            self.jobs.fail_unfinished_task(&task.task.fileitem);
            self.jobs.try_remove_job(&task.job_ref());
            self.finish_batch_task(task);
        }
    }

    /// `_execute_transfer_tasks`：同步消费已登记的任务。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_tasks(
        &self,
        env: &FlowEnv,
        tasks: Vec<FlowTask>,
        preview: bool,
        continue_callback: ContinueCallback<'_>,
        all_success: &mut bool,
        errors: &mut Vec<String>,
        submission: &mut SubmissionCollector,
    ) -> Vec<Map<String, Value>> {
        let mut preview_items: Vec<Map<String, Value>> = Vec::new();
        let total = tasks.len();
        if total == 0 {
            return preview_items;
        }
        if !preview {
            tracing::info!("开始整理，共 {total} 个文件 ...");
        }
        let mut tasks = tasks;
        for index in 0..tasks.len() {
            let cancelled = self.stopped.load(std::sync::atomic::Ordering::SeqCst)
                || continue_callback.is_some_and(|callback| !callback());
            if cancelled {
                self.cancel_unexecuted(&tasks[index..]);
                *all_success = false;
                errors.push("整理已取消，剩余文件未执行".into());
                break;
            }
            let task = &mut tasks[index];
            let (status, message, terminal, durable_settled, info) =
                Box::pin(self.run_one(env, task)).await;
            let mut status = status;
            let mut message = message;
            if let Some(info) = &info {
                submission.capture(index, info);
                if preview {
                    preview_items.push(build_preview_item(task.preview_source(), info));
                }
            }
            if terminal && !durable_settled {
                status = false;
                message = "整理任务结果暂未确认，后台将自动重试".into();
            }
            let durable_state = if submission.enabled && !task.terminal_settled {
                self.durable_state(task).await
            } else {
                None
            };
            submission.execution(ExecutionReceipt {
                task_index: index,
                source: task.preview_source(),
                terminal_settled: task.terminal_settled,
                success: status,
                message: &message,
                durable_state: durable_state.as_deref(),
                target_dir: task.task.target_path.as_deref(),
            });
            let source = path_text(&task.task.fileitem);
            if status {
                if preview {
                    self.jobs.finish_task(&task.job_ref());
                    self.jobs.try_remove_job(&task.job_ref());
                }
            } else {
                *all_success = false;
                if !message.starts_with("整理任务已转入人工复核") {
                    tracing::warn!("{} {message}", task.name());
                }
                errors.push(format!("{} {message}", task.name()));
                if preview {
                    self.jobs.fail_task(&task.job_ref());
                    self.jobs.try_remove_job(&task.job_ref());
                    let last_source = preview_items
                        .last()
                        .and_then(|item| item.get("source"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if preview_items.is_empty() || last_source != source {
                        let failure = TransferInfo {
                            success: false,
                            message: Some(message.clone()),
                            ..TransferInfo::default()
                        };
                        preview_items.push(build_preview_item(task.preview_source(), &failure));
                    }
                }
            }
        }
        preview_items
    }

    /// `_submission_execution_state`。
    pub(super) async fn durable_state(&self, task: &FlowTask) -> Option<String> {
        let task_id = task.task.admission_task_id().filter(|t| !t.is_empty())?;
        match self.execution.get_snapshot(task_id).await {
            Ok(snapshot) => snapshot.map(|s| s.state.as_str().to_owned()),
            Err(error) => {
                tracing::error!("读取整理提交回执状态失败：{task_id} - {error}");
                Some("unknown".into())
            }
        }
    }

    /// 执行一个已登记任务：认领、执行、收口与结束执行（同步路径与队列 worker 共用）。
    ///
    /// 返回 `(状态, 提示, 是否终态, 终态是否已确认, 整理结果)`。
    pub(crate) async fn run_one(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
    ) -> (bool, String, bool, bool, Option<TransferInfo>) {
        let preview = task.preview();
        let mut terminal = false;
        let result: FlowResult<Performed> = async {
            if !preview {
                self.leases
                    .claim_for_execution(&mut task.task, None, |t| build_planning_input(t, None))
                    .await?;
            }
            self.jobs.start_execution(&task.task.fileitem);
            Box::pin(self.handle_transfer(env, task)).await
        }
        .await;
        let (status, message, info) = match result {
            Ok(performed) => {
                terminal = preview || task.task.plan_checkpoint().is_some();
                (performed.status, performed.message, performed.info)
            }
            Err(error) => {
                if task.terminal_settled {
                    terminal = true;
                }
                let (status, message) = self.handle_execution_error(task, &error).await;
                (status, message, None)
            }
        };
        let durable_settled = self.finish_job_execution(task, terminal).await;
        (status, message, terminal, durable_settled, info)
    }

    /// `__finish_job_execution`。
    pub(super) async fn finish_job_execution(&self, task: &FlowTask, terminal: bool) -> bool {
        self.jobs.finish_execution(&task.task.fileitem);
        if task.preview() {
            return true;
        }
        if terminal {
            if task.terminal_settled {
                if let (Some(task_id), Some(token)) =
                    (task.task.admission_task_id(), task.task.lease_token())
                {
                    self.leases.forget(task_id, token);
                }
                return true;
            }
            self.leases
                .release_task(&task.task, Some("整理终态未完成 durable 原子结算"))
                .await;
            return false;
        }
        self.leases.release_task(&task.task, None).await;
        true
    }

    /// `__handle_transfer_execution_error`。
    pub(super) async fn handle_execution_error(
        &self,
        task: &FlowTask,
        error: &FlowError,
    ) -> (bool, String) {
        let preview = task.preview();
        let excluded = matches!(
            error,
            FlowError::Transfer(
                TransferError::Conflict(_)
                    | TransferError::LeaseLost(_)
                    | TransferError::ExecutionConflict(_)
            )
        );
        let mut manual_review = false;
        if !preview
            && !task.terminal_settled
            && !excluded
            && let (Some(task_id), Some(token)) =
                (task.task.admission_task_id(), task.task.lease_token())
        {
            match self
                .execution
                .isolate_unhandled_failure(task_id, token, &error.to_string())
                .await
            {
                Ok(isolated) => manual_review = isolated,
                Err(record_error) => tracing::error!("记录整理执行异常失败：{record_error}"),
            }
        }
        let message = if manual_review {
            tracing::warn!(
                "{} 已转入人工复核，未自动重放；请打开整理队列查看详情，确认外部操作状态后再决定是否重试：{error}",
                task.name()
            );
            MANUAL_REVIEW_MESSAGE.to_owned()
        } else {
            tracing::error!("{} 整理任务处理出现错误：{error}", task.name());
            if matches!(
                error,
                FlowError::Transfer(TransferError::Conflict(_)) | FlowError::SourceOffline
            ) {
                error.to_string()
            } else {
                FAILURE_MESSAGE.to_owned()
            }
        };
        if !preview {
            if let FlowError::Transfer(TransferError::ExecutionConflict(text)) = error
                && let (Some(task_id), Some(token)) =
                    (task.task.admission_task_id(), task.task.lease_token())
                && let Err(cleanup) = self
                    .execution
                    .discard_conflict(
                        task_id,
                        token,
                        &mp_transfer_exec::ExecError::Conflict(text.clone()),
                    )
                    .await
            {
                tracing::error!("清理损坏整理任务 durable 证据失败：{task_id} - {cleanup}");
            }
            self.jobs.fail_unfinished_task(&task.task.fileitem);
            self.jobs.try_remove_job(&task.job_ref());
        }
        // 没有取得租约时还没进入 `perform_transfer`，批次任务在这里结束。
        self.finish_batch_task(task);
        (false, message)
    }

    /// `__handle_transfer`：执行并记录检查点前的失败。
    pub(super) async fn handle_transfer(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
    ) -> FlowResult<Performed> {
        let result = self.perform_transfer(env, task).await;
        let failure = match &result {
            Err(error) => Some(error.to_string()),
            Ok(performed) if !performed.status && task.task.plan_checkpoint().is_none() => {
                Some(performed.message.clone())
            }
            Ok(_) => None,
        };
        if let Some(failure) = failure {
            self.record_uncheckpointed_failure(task, &failure).await;
        }
        result
    }

    /// `__record_uncheckpointed_failure`。
    pub(super) async fn record_uncheckpointed_failure(&self, task: &FlowTask, error: &str) {
        if task.preview() || task.task.plan_checkpoint().is_some() {
            return;
        }
        let (Some(task_id), Some(token)) = (task.task.admission_task_id(), task.task.lease_token())
        else {
            return;
        };
        if let Err(record_error) = self
            .leases
            .admissions()
            .record_planning_failure(task_id, token, error)
            .await
        {
            tracing::error!("记录整理规划前失败原因出错：{record_error}");
        }
    }

    pub(super) fn planner<'a>(
        &'a self,
        env: &'a FlowEnv,
        sources: &'a LocalSources,
    ) -> TransferPlanner<'a> {
        TransferPlanner {
            leases: &self.leases,
            context: PlanningContext {
                namer: Namer {
                    settings: &env.naming,
                    resolver: env.directories.resolver(),
                    hooks: &NoRenameHooks,
                },
                directories: &env.directories,
                sources,
            },
        }
    }

    /// 执行已冻结计划并结算（`__handle_planned_transfer` → 执行器）。
    pub(super) async fn execute_planned(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
    ) -> FlowResult<Performed> {
        let task_id = task
            .task
            .admission_task_id()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| FlowError::Runtime("整理任务缺少持久任务身份".into()))?
            .to_owned();
        let token = task
            .task
            .lease_token()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| FlowError::Runtime("整理任务缺少执行租约".into()))?
            .to_owned();
        let rules = self.deps.rules.current();
        let deleter = mp_history::MediaFileDeleter::new(
            &self.deps.storage,
            &env.storages,
            &env.directories,
            &rules.media_exts,
        )
        .keeping(&rules.unfinished_exts);
        let cleanup = Cleanup { deleter };
        let handler_env = HandlerEnv {
            storage: &self.deps.storage,
            parse_options: &env.parse_options,
            subtitle_exts: &rules.subtitle_exts,
            audio_exts: &rules.audio_exts,
            media_exts: &rules.media_exts,
            cleanup: Some(&cleanup),
        };
        let foreground = self
            .deps
            .followup
            .as_deref()
            .filter(|_| task.task.manual == Some(true) && task.task.background != Some(true))
            .map(ForegroundManual);
        let followup = match &foreground {
            Some(foreground) => Some(foreground as &dyn TransferFollowup),
            None => self.deps.followup.as_deref(),
        };
        let executor = TaskExecutor {
            repository: &self.execution,
            env: &handler_env,
            retry: self.policy(env),
            fault: None,
            effects: self.deps.effects.as_deref(),
            followup,
            transfer_batch_id: task.transfer_batch_id.as_deref(),
        };
        let outcome = executor.execute(&task_id, &token).await;
        let info = outcome.settled.as_ref().map(|s| s.transferinfo.clone());
        if let Some(settled) = &outcome.settled {
            task.terminal_settled = true;
            if settled.transferinfo.success {
                self.jobs.finish_task(&task.job_ref());
                self.record_scrape_target(task, &settled.transferinfo).await;
            } else {
                self.jobs.fail_task(&task.job_ref());
            }
            if let Some(job) = self.job_summary(task, &settled.transferinfo) {
                let files = job.target_files.clone();
                // 前台手动整理的结果由页面直接给出，不发通知（`task.background or not task.manual`）。
                if let (None, Some(followup)) = (&foreground, &self.deps.followup) {
                    followup.job_finished(settled, job).await;
                }
                if task.transfer_batch_id.is_none() {
                    self.send_job_scrape(task, &settled.transferinfo, &files)
                        .await;
                }
            }
            if !task.preview() {
                self.downloader_settled(
                    env,
                    &task.job_ref(),
                    settled.transferinfo.transfer_type.as_deref(),
                    settled.settlement.history_id,
                )
                .await;
            }
        } else if outcome.error.is_some() {
            self.jobs.fail_unfinished_task(&task.task.fileitem);
            self.jobs.try_remove_job(&task.job_ref());
        }
        Ok(Performed {
            status: outcome.status,
            message: outcome.message,
            info,
        })
    }

    /// 登记本次成功整理的目标文件；任务所属作业全部到达终态时返回作业汇总。
    ///
    /// 没有大小的源文件（目录）按 0 计，汇总为 0 时由通知方改用整理结果累计的字节数；Python 会统计本地源目录，
    /// 移动整理后同样为 0。
    pub(super) fn job_summary(&self, task: &FlowTask, info: &TransferInfo) -> Option<JobSummary> {
        let job = task.job_ref();
        let id = crate::jobs::job_id(&job);
        let files = info.file_list_new.clone().unwrap_or_default();
        let mut pending = self
            .target_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if info.success && !files.is_empty() {
            pending.entry(id.clone()).or_default().extend(files.clone());
        }
        let season = job.meta?.begin_season;
        if !self.jobs.is_finished(&job) {
            return None;
        }
        let mut target_files = pending.remove(&id).unwrap_or(files);
        drop(pending);
        let mut seen = std::collections::HashSet::new();
        target_files.retain(|file| seen.insert(file.clone()));
        let done = self.jobs.success_tasks(job.media, season);
        Some(JobSummary {
            count: done.len(),
            size: done.iter().filter_map(|task| task.fileitem.size).sum(),
            episodes: self.jobs.season_episodes(job.media, season),
            target_files,
        })
    }

    /// 把确定性规划拒绝冻结并结算（`__checkpoint_planning_rejection`）。
    pub(super) async fn reject(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
        error: &str,
    ) -> FlowResult<Performed> {
        if task.preview() {
            let info = TransferInfo {
                fail_list: Some(path_text(&task.task.fileitem).into_iter().collect()),
                ..TransferInfo::failure(
                    error,
                    &task.task.fileitem,
                    task.task.transfer_type.as_deref().unwrap_or_default(),
                    false,
                )
            };
            return Ok(Performed {
                status: false,
                message: error.to_owned(),
                info: Some(info),
            });
        }
        let sources = LocalSources(self.deps.storage.clone());
        self.planner(env, &sources)
            .checkpoint_rejection(&mut task.task, error)
            .await?;
        self.execute_planned(env, task).await
    }

    /// `_recognize_task_meta`。
    pub(super) async fn recognize_task_meta(&self, task: &mut FlowTask) -> Option<MediaInfo> {
        let query = MetaQuery {
            mtype: task.task.mtype,
            media_source: task.task.media_source.clone(),
            media_id: task
                .task
                .media_source
                .as_ref()
                .and(task.task.media_id.clone()),
            episode_group: None,
        };
        let meta = task.task.meta.as_mut()?;
        let info = self.deps.recognizer.recognize_by_meta(meta, query).await?;
        Some(match &task.download_history {
            Some(history) => apply_history_classification(&info, history),
            None => info,
        })
    }

    /// 识别任务的媒体：下载记录带编号时按编号，否则按文件名元数据。
    pub(super) async fn identify(&self, task: &mut FlowTask) -> Option<MediaInfo> {
        let mut media;
        let mut need_images = false;
        if let Some(history) = task.download_history.clone() {
            let conflict = task.task.meta.as_ref().is_some_and(|meta| {
                crate::files::is_movie_year_conflict(
                    meta,
                    history.year.clone().map(Value::String).as_ref(),
                    Some(history.media_type.as_str()),
                )
            });
            let has_identity = history
                .media_source
                .as_deref()
                .is_some_and(|s| !s.is_empty())
                && history.media_id.as_deref().is_some_and(|s| !s.is_empty());
            if has_identity && !conflict {
                media = self
                    .deps
                    .recognizer
                    .recognize_media(IdQuery {
                        mtype: history_media_type(&history.media_type, task.task.mtype),
                        media_source: history.media_source.clone().unwrap_or_default(),
                        media_id: history.media_id.clone().unwrap_or_default(),
                        episode_group: history.episode_group.clone(),
                    })
                    .await;
                need_images = true;
                media = media.map(|m| apply_history_classification(&m, &history));
            } else {
                if conflict {
                    tracing::info!(
                        "{} 文件年份 {} 与下载记录年份 {} 不一致，按文件名重新识别",
                        task.name(),
                        task.task
                            .meta
                            .as_ref()
                            .and_then(|m| m.year.clone())
                            .unwrap_or_else(|| "None".into()),
                        history.year.clone().unwrap_or_else(|| "None".into())
                    );
                }
                media = self.recognize_task_meta(task).await;
            }
        } else {
            media = self.recognize_task_meta(task).await;
        }
        if need_images && let Some(found) = media.take() {
            media = Some(self.deps.recognizer.obtain_images(found).await);
        }
        if let (Some(found), Some(source)) = (media.as_mut(), task.task.media_source.clone()) {
            found.set("scrape_source", Value::String(source));
        }
        media
    }

    /// 数据源连不上时把任务留到稍后重试，不记失败：否则断网期间下完的文件失败几次后就停掉自动整理了。
    pub(super) async fn defer_offline(&self, task: &FlowTask) -> FlowError {
        if let Some(task_id) = task.task.admission_task_id() {
            self.leases.postpone(task_id);
        }
        self.leases
            .release_task(&task.task, Some(SOURCE_OFFLINE_MESSAGE))
            .await;
        FlowError::SourceOffline
    }

    /// `__perform_transfer`：执行冻结计划，或识别、规划并执行新任务。
    #[allow(clippy::too_many_lines)]
    pub(super) async fn perform_transfer(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
    ) -> FlowResult<Performed> {
        let result = self.perform_inner(env, task).await;
        self.jobs.try_remove_job(&task.job_ref());
        self.finish_batch_task(task);
        result
    }

    #[allow(clippy::too_many_lines)]
    pub(super) async fn perform_inner(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
    ) -> FlowResult<Performed> {
        // 用户归属与识别路径无关：下载器轮询可能已预载媒体信息，入库通知仍要回到发起下载的用户。
        if task.task.username.as_deref().is_none_or(str::is_empty)
            && let Some(history) = &task.download_history
        {
            task.task.username.clone_from(&history.username);
        }
        if task.task.plan_checkpoint().is_some() && !task.preview() {
            return self.execute_planned(env, task).await;
        }
        if task.task.meta.is_none() {
            return self
                .reject(
                    env,
                    task,
                    "整理规划输入缺少文件名元数据，请重新预览并确认季集信息后重新整理",
                )
                .await;
        }
        let mut media = task.task.mediainfo.clone();
        let mut changed = false;
        if media.is_none() {
            let (found, offline) = mp_media::outage::watch(self.identify(task)).await;
            media = found;
            if media.is_none() {
                if task.preview() {
                    return Ok(Performed::plain(false, "未识别到媒体信息"));
                }
                if offline {
                    return Err(self.defer_offline(task).await);
                }
                return self.reject(env, task, "未识别到媒体信息").await;
            }
            changed = true;
        }
        let mut media = media.unwrap_or_default();
        if !task.task.planning_context_restored()
            && let Some(meta) = task.task.meta.clone()
        {
            media = self
                .deps
                .recognizer
                .supplement_tmdb_info(media, &meta)
                .await;
        }
        task.task.mediainfo = Some(media.clone());
        if !env.scrape_follow_tmdb && media.media_source() == Some("themoviedb") {
            let mut conn = self.deps.pool.acquire().await?;
            let kind = media
                .media_type()
                .map(MediaType::as_str)
                .unwrap_or_default();
            let history = transfer_history::get_by_media_identity(
                &mut conn,
                "themoviedb",
                media.media_id().unwrap_or_default(),
                Some(kind),
            )
            .await?;
            if let Some(history) = history {
                let current = media.get("title").cloned().unwrap_or(Value::Null);
                let title = history.title.map_or(Value::Null, Value::String);
                if current != title {
                    media.set("title", title);
                    changed = true;
                }
            }
        }
        if changed {
            task.task.mediainfo = Some(media.clone());
            if !self.jobs.migrate_task(&task.job_ref()) {
                tracing::info!("{} 已存在整理任务，跳过重复处理", task.name());
                return Ok(Performed::plain(
                    false,
                    format!("{} 已在整理队列中", task.name()),
                ));
            }
        }
        let tmdb_id = media
            .get("tmdb_id")
            .and_then(Value::as_i64)
            .filter(|id| *id != 0);
        if media.media_type() == Some(MediaType::Tv)
            && let Some(tmdb_id) = tmdb_id
            && task.task.episodes_info.as_ref().is_none_or(Vec::is_empty)
            && !task.task.planning_context_restored()
        {
            let season = if let Some(season) = media.season().and_then(Value::as_i64) {
                season
            } else {
                let seq = task
                    .task
                    .meta
                    .as_ref()
                    .map(MetaInfo::season_seq)
                    .unwrap_or_default();
                if !seq.is_empty() && seq.chars().all(|c| c.is_ascii_digit()) {
                    seq.parse().unwrap_or(1)
                } else {
                    1
                }
            };
            let group = media
                .get("episode_group")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let episodes = self
                .deps
                .recognizer
                .tmdb_episodes(tmdb_id, season, group.as_deref())
                .await;
            task.task.episodes_info = Some(
                episodes
                    .into_iter()
                    .filter_map(|e| match e {
                        Value::Object(map) => Some(map),
                        _ => None,
                    })
                    .collect(),
            );
        }
        if task.task.target_directory.is_none() {
            let src_path = path_text(&task.task.fileitem).unwrap_or_default();
            let query = match task.task.target_path.as_deref() {
                Some(dest) => DirQuery {
                    include_unsorted: false,
                    storage: None,
                    src_path: None,
                    target_storage: task.task.target_storage.as_deref(),
                    dest_path: Some(dest),
                },
                None => DirQuery {
                    include_unsorted: false,
                    storage: task.task.fileitem.storage.as_deref(),
                    src_path: Some(&src_path),
                    target_storage: task.task.target_storage.as_deref(),
                    dest_path: None,
                },
            };
            let found = env
                .directories
                .get_dir(Some(&media), &query)
                .and_then(|d| env.directory_payload(d));
            task.task.target_directory = found.map(|mut payload| {
                if let Some(snapshot) = task.task.storage_snapshot() {
                    bind_directory(snapshot, &mut payload);
                }
                payload
            });
        }
        if task
            .task
            .target_storage
            .as_deref()
            .is_none_or(str::is_empty)
            && let Some(directory) = &task.task.target_directory
        {
            task.task.target_storage = directory
                .get("library_storage")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if let Some(error) = validation_error(&task.task) {
            tracing::error!("{} {error}", task.name());
            if task.preview() {
                return Ok(Performed::plain(false, error));
            }
            return self.reject(env, task, &error).await;
        }
        self.jobs.running_task(&task.job_ref());
        let sources = LocalSources(self.deps.storage.clone());
        let checkpoint = self
            .planner(env, &sources)
            .plan_and_checkpoint(&mut task.task)
            .await?;
        if task.preview() {
            let payload = Value::Object(checkpoint.to_payload());
            let plan = mp_transfer_exec::plan::PlanView::parse(&payload)
                .map_err(|()| FlowError::Runtime("整理计划检查点无效".into()))?;
            let info = mp_transfer_exec::handler::frozen_result(&plan)
                .map_err(|error| FlowError::Runtime(error.to_string()))?
                .ok_or_else(|| FlowError::Runtime("预览计划没有返回结果".into()))?;
            return Ok(Performed {
                status: info.success,
                message: info.message.clone().unwrap_or_default(),
                info: Some(info),
            });
        }
        self.execute_planned(env, task).await
    }
}
