//! 结算提交后的通知与 AI 接管（Python `__default_callback` 在 `transfer_result` 提交之后的
//! `_enqueue_failed_transfer_for_ai_queue`、`queue_failed_transfer_notification`、
//! `_send_transfer_failure_notifications`、`notify_successful_transfer`、
//! `queue_successful_transfer_notification` 与 `_send_transfer_success_notifications`）。
//!
//! [`TransferResultFollowup`] 实现 `mp-transfer-exec` 的 [`TransferFollowup`]：失败结算先按
//! [`maybe_take_over_failed_transfer`] 尝试自动加入 AI 队列（只处理本次新提交的结算），再按配置逐条发送
//! 或按媒体聚合失败通知；成功结算在开启成功通知聚合时登记到聚合器，关闭时
//! 由整理工作流在作业全部结束后触发一次汇总通知。通知经 [`TransferMessenger`] 交给消息服务。

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mp_history::aiqueue;
use mp_history::retry::clamp_max_failed_retries;
use mp_meta::MediaType;
use mp_runtime::event::BoxFuture;
use mp_storage::FileItem;
use mp_transfer_exec::executor::{JobSummary, SettledTask, TransferFollowup};
use mp_transfer_exec::transferinfo::item_json;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::aggregator::{
    DebounceLoop, NotificationCallback, SUCCESS_NOTIFICATION_DEBOUNCE_SECONDS,
    TransferNotificationAggregator,
};
use crate::execution::TransferExecutionPort;
use crate::feedback::{
    FailureFacts, FailureFile, FailureMedia, TransferFailureNotification,
    build_failure_notification,
};
use crate::notifications::{
    AiQueueEnqueue, FailureMessage, FileRef, GroupTask, MediaIdentity, SuccessMessage,
    TakeoverRequest, TransferSuccessNotification, build_failed_transfer_buttons,
    build_failure_message, build_transfer_failure_group_key, build_transfer_success_group_key,
    format_ranges, maybe_take_over_failed_transfer, merge_success_notifications,
};
use crate::results::{RestoredTask, planning_option};

/// 结算后续动作的运行配置快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // 与 Python 运行配置开关一一对应。
pub struct FollowupSettings {
    /// `TRANSFER_AI_QUEUE_ENABLE`。
    pub ai_queue_enabled: bool,
    /// `TRANSFER_MAX_FAILED_RETRIES` 原始值。
    pub max_failed_retries: i64,
    /// `TRANSFER_FAILURE_NOTIFICATION_AGGREGATION`。
    pub failure_aggregation: bool,
    /// `TRANSFER_SUCCESS_NOTIFICATION_AGGREGATION`。
    pub success_aggregation: bool,
    /// 整理历史页地址（`MP_DOMAIN("#/history")`，未配置访问域名时为空）。
    pub history_url: Option<String>,
}

impl FollowupSettings {
    /// 从运行配置读取；`history_url` 由宿主按访问域名生成。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, history_url: Option<String>) -> Self {
        Self {
            ai_queue_enabled: settings.transfer_ai_queue_enable,
            max_failed_retries: settings.transfer_max_failed_retries,
            failure_aggregation: settings.transfer_failure_notification_aggregation,
            success_aggregation: settings.transfer_success_notification_aggregation,
            history_url,
        }
    }
}

/// 运行配置来源。
pub type FollowupSettingsSource = Arc<dyn Fn() -> FollowupSettings + Send + Sync>;

/// 一条待合并的成功通知：合并用快照加上发送模板需要的对象快照。
#[derive(Debug, Clone, PartialEq)]
pub struct SuccessEntry {
    /// 合并用快照。
    pub notification: TransferSuccessNotification,
    /// `meta.to_dict()`。
    pub meta: Map<String, Value>,
    /// `mediainfo.to_dict()`。
    pub mediainfo: Map<String, Value>,
    /// `transferinfo.model_dump(mode="json")`。
    pub transferinfo: Value,
}

/// 合并后的成功通知及第一条的模板对象（`send_transfer_message` 的参数）。
#[derive(Debug, Clone, PartialEq)]
pub struct SuccessDelivery {
    /// 合并结果。
    pub message: SuccessMessage,
    /// 第一条的元数据。
    pub meta: Map<String, Value>,
    /// 第一条的媒体信息。
    pub mediainfo: Map<String, Value>,
    /// 第一条的整理结果，`file_list_new`、`file_count`、`total_size` 已替换为合并值。
    pub transferinfo: Value,
}

/// 消息发送端口（`post_message`）；渠道与 `OrganizeSuccess` 模板由宿主实现。
pub trait TransferMessenger: Send + Sync {
    /// 发送整理失败通知。
    fn post_failure(&self, message: FailureMessage) -> BoxFuture<'_, ()>;
    /// 发送合并后的整理成功通知。
    fn post_success(&self, delivery: SuccessDelivery) -> BoxFuture<'_, ()>;
}

struct Inner {
    pool: PgPool,
    port: Arc<dyn TransferExecutionPort>,
    ai_queue: Option<Arc<dyn AiQueueEnqueue>>,
    messenger: Arc<dyn TransferMessenger>,
    settings: FollowupSettingsSource,
    failures: TransferNotificationAggregator<TransferFailureNotification>,
    successes: TransferNotificationAggregator<SuccessEntry>,
    debounce_loop: Option<Arc<dyn DebounceLoop>>,
    /// 正在发送的聚合通知；每次发送持有一个接收端，全部释放后 [`TransferResultFollowup::flush`] 返回。
    sending: tokio::sync::watch::Sender<()>,
}

/// 结算提交后的通知聚合与 AI 接管；克隆共享同一聚合器。
#[derive(Clone)]
pub struct TransferResultFollowup {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TransferResultFollowup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferResultFollowup")
            .finish_non_exhaustive()
    }
}

impl TransferResultFollowup {
    /// 装配后续动作；`ai_queue` 为空表示 AI 队列尚未装配，`debounce_loop` 为空时聚合通知立即发送。
    #[must_use]
    pub fn new(
        pool: PgPool,
        port: Arc<dyn TransferExecutionPort>,
        ai_queue: Option<Arc<dyn AiQueueEnqueue>>,
        messenger: Arc<dyn TransferMessenger>,
        settings: FollowupSettingsSource,
        debounce_loop: Option<Arc<dyn DebounceLoop>>,
    ) -> Self {
        Self::with_aggregators(
            pool,
            port,
            ai_queue,
            messenger,
            settings,
            debounce_loop,
            TransferNotificationAggregator::new(),
            TransferNotificationAggregator::with_debounce(Duration::from_secs(
                SUCCESS_NOTIFICATION_DEBOUNCE_SECONDS,
            )),
        )
    }

    /// 指定失败与成功通知聚合器（测试缩短静默窗口）。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn with_aggregators(
        pool: PgPool,
        port: Arc<dyn TransferExecutionPort>,
        ai_queue: Option<Arc<dyn AiQueueEnqueue>>,
        messenger: Arc<dyn TransferMessenger>,
        settings: FollowupSettingsSource,
        debounce_loop: Option<Arc<dyn DebounceLoop>>,
        failures: TransferNotificationAggregator<TransferFailureNotification>,
        successes: TransferNotificationAggregator<SuccessEntry>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                pool,
                port,
                ai_queue,
                messenger,
                settings,
                failures,
                successes,
                debounce_loop,
                sending: tokio::sync::watch::Sender::new(()),
            }),
        }
    }

    /// 停止聚合并同步发送全部已缓冲通知（宿主关闭时调用）。
    pub fn close(&self) {
        self.inner.failures.close();
        self.inner.successes.close();
    }

    /// [`Self::close`] 之后等待已触发的聚合通知全部交给消息服务。
    pub async fn flush(&self) {
        self.inner.sending.closed().await;
    }

    /// 失败结算：先尝试自动加入 AI 队列，再登记或发送失败通知。
    async fn failed(&self, task_id: &str, settled: &SettledTask, restored: &RestoredTask) {
        let settings = (self.inner.settings)();
        let max_retries = clamp_max_failed_retries(settings.max_failed_retries);
        let info = &settled.transferinfo;
        let history_id = i64::from(settled.settlement.history_id);
        // 只为本次新提交的结算入队，避免重复结算重复入队（`_enqueue_failed_transfer_for_ai_queue`）。
        if !settled.settlement.already_settled {
            let request = TakeoverRequest {
                history_id,
                task_id: Some(task_id.to_owned()),
                error: info.message.clone().unwrap_or_default(),
                failure_stage: info.failure_stage.clone(),
                retry_count: settled.retry_count,
            };
            if let Err(error) = maybe_take_over_failed_transfer(
                &request,
                settings.ai_queue_enabled,
                max_retries,
                self.inner.port.as_ref(),
                self.inner.ai_queue.as_deref(),
            )
            .await
            {
                tracing::error!("整理失败加入 AI 队列失败：{error}");
            }
        }
        let facts = failure_facts(task_id, settled, restored);
        let notification = build_failure_notification(
            &facts,
            Some(history_id),
            false,
            Some(settled.retry_count),
            settled.auto_paused,
            max_retries,
        );
        if !settings.failure_aggregation {
            self.send_failures(vec![notification]).await;
            return;
        }
        let group_key = build_transfer_failure_group_key(&group_task(settled, restored));
        let callback = self.failure_callback();
        let scheduled = self.inner.failures.schedule(
            &group_key,
            notification.clone(),
            &callback,
            self.inner.debounce_loop.as_ref(),
            None,
        );
        if let Err(error) = scheduled {
            tracing::error!("加入整理失败通知聚合缓冲失败，将立即发送：{error}");
            self.send_failures(vec![notification]).await;
        }
    }

    /// 成功结算：目录关闭通知或前台手动整理保持静默，开启聚合时登记成功通知（`notify_successful_transfer`）。
    async fn succeeded(&self, settled: &SettledTask, restored: &RestoredTask) {
        let info = &settled.transferinfo;
        // 结算执行器只服务后台持久任务（`task.background`），前台手动整理的静默规则由入口处理。
        if info.target_item.is_none() || info.need_notify != Some(true) {
            return;
        }
        let (Some(meta), Some(media)) = (restored.meta.as_ref(), restored.mediainfo.as_ref())
        else {
            tracing::error!("整理成功通知缺少已识别元数据或媒体信息");
            return;
        };
        let settings = (self.inner.settings)();
        if !settings.success_aggregation {
            return;
        }
        let entry = SuccessEntry {
            notification: TransferSuccessNotification {
                episodes: meta.episode_list(),
                season: meta.season(),
                is_tv: media.media_type() == Some(MediaType::Tv),
                file_list_new: info.file_list_new.clone(),
                target_path: info
                    .target_item
                    .as_ref()
                    .filter(|item| item.has_path())
                    .map(|item| item.path_os().to_string_lossy().into_owned()),
                total_size: info.total_size,
                episodes_info: Some(Value::Array(
                    restored
                        .episodes_info
                        .iter()
                        .cloned()
                        .map(Value::Object)
                        .collect(),
                )),
                username: option_text(&planning_option(&settled.plan, "username")),
            },
            meta: restored.meta_dict().unwrap_or_default(),
            mediainfo: mp_transfer::snapshot::media_to_dict(media),
            transferinfo: info.to_json(),
        };
        let target_dir = info.target_diritem.as_ref().map(file_ref);
        let group_key =
            build_transfer_success_group_key(&group_task(settled, restored), target_dir.as_ref());
        let callback = self.success_callback();
        // 批次内的任务等批次结束后再发，没有批次的（恢复回放）走静默窗口。
        let batch = settled.transfer_batch_id.as_deref();
        let scheduled = self.inner.successes.schedule(
            &group_key,
            entry.clone(),
            &callback,
            self.inner
                .debounce_loop
                .as_ref()
                .filter(|_| batch.is_none()),
            batch,
        );
        if let Err(error) = scheduled {
            tracing::error!("加入整理成功通知聚合缓冲失败，将立即发送：{error}");
            self.send_successes(vec![entry]).await;
        }
    }

    /// 关闭成功通知聚合时，作业全部结束后发送一次汇总通知（`__default_callback` 的 `__notify`）。
    async fn job_done(&self, settled: &SettledTask, job: JobSummary) {
        let info = &settled.transferinfo;
        if info.need_notify != Some(true) || (self.inner.settings)().success_aggregation {
            return;
        }
        let restored = match RestoredTask::restore(&settled.plan) {
            Ok(restored) => restored,
            Err(error) => {
                tracing::error!("整理成功通知无法恢复冻结计划：{error}");
                return;
            }
        };
        let (Some(meta), Some(media)) = (restored.meta.as_ref(), restored.mediainfo.as_ref())
        else {
            return;
        };
        let file_count = job.count.max(1);
        let total_size = [Some(job.size), info.total_size, settled.fileitem.size]
            .into_iter()
            .flatten()
            .find(|size| *size != 0)
            .unwrap_or_default();
        let season_episode = (media.media_type() == Some(MediaType::Tv)).then(|| {
            if job.episodes.is_empty() {
                meta.season()
            } else {
                format!("{} {}", meta.season(), format_ranges(&job.episodes))
            }
        });
        let mut transferinfo = info.to_json();
        if let Value::Object(map) = &mut transferinfo {
            map.insert(
                "file_list_new".into(),
                Value::from(job.target_files.clone()),
            );
            map.insert("file_count".into(), Value::from(file_count));
            map.insert("total_size".into(), Value::from(total_size));
        }
        let episodes_info = restored.episodes_info.iter().cloned().map(Value::Object);
        let delivery = SuccessDelivery {
            message: SuccessMessage {
                file_list_new: job.target_files,
                file_count,
                total_size,
                season_episode,
                episodes_info: Some(Value::Array(episodes_info.collect())),
                username: option_text(&planning_option(&settled.plan, "username")),
                buttons: None,
            },
            meta: restored.meta_dict().unwrap_or_default(),
            mediainfo: mp_transfer::snapshot::media_to_dict(media),
            transferinfo,
        };
        self.inner.messenger.post_success(delivery).await;
    }

    /// 聚合器回调在定时器或关闭路径上同步触发，发送在运行时上异步完成。
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> Result<(), String> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|error| format!("没有可用的运行时：{error}"))?;
        let sending = self.inner.sending.subscribe();
        handle.spawn(async move {
            task.await;
            drop(sending);
        });
        Ok(())
    }

    fn failure_callback(&self) -> NotificationCallback<TransferFailureNotification> {
        let this = self.clone();
        Arc::new(move |notifications| {
            let sender = this.clone();
            this.spawn(async move { sender.send_failures(notifications).await })
        })
    }

    fn success_callback(&self) -> NotificationCallback<SuccessEntry> {
        let this = self.clone();
        Arc::new(move |entries| {
            let sender = this.clone();
            this.spawn(async move { sender.send_successes(entries).await })
        })
    }

    /// `build_failed_transfer_buttons`：读取 AI 队列状态，读取失败按未入队处理。
    async fn failure_buttons(
        &self,
        history_id: Option<i64>,
        ai_queue_enabled: bool,
    ) -> Option<Value> {
        let id = history_id.filter(|id| *id != 0)?;
        let status = match i32::try_from(id) {
            Ok(id) => match self.inner.pool.acquire().await {
                Ok(mut conn) => match aiqueue::get_by_history(&mut conn, id).await {
                    Ok(item) => item.map(|item| item.status),
                    Err(error) => {
                        tracing::debug!("读取 AI 队列状态失败：{error}");
                        None
                    }
                },
                Err(error) => {
                    tracing::debug!("读取 AI 队列状态失败：{error}");
                    None
                }
            },
            Err(_) => None,
        };
        build_failed_transfer_buttons(Some(id), status.as_deref(), ai_queue_enabled)
    }

    /// `_send_transfer_failure_notifications`：单条带失败按钮，多条带“批量处理”链接。
    pub async fn send_failures(&self, notifications: Vec<TransferFailureNotification>) {
        let Some(first) = notifications.first() else {
            return;
        };
        let settings = (self.inner.settings)();
        let buttons = if notifications.len() == 1 {
            self.failure_buttons(first.history_id, settings.ai_queue_enabled)
                .await
        } else {
            None
        };
        if let Some(message) =
            build_failure_message(&notifications, buttons, settings.history_url.as_deref())
        {
            self.inner.messenger.post_failure(message).await;
        }
    }

    /// `_send_transfer_success_notifications`：合并目标文件与季集后以第一条为模板主体发送。
    pub async fn send_successes(&self, entries: Vec<SuccessEntry>) {
        let Some(first) = entries.first() else {
            return;
        };
        let settings = (self.inner.settings)();
        let notifications: Vec<TransferSuccessNotification> =
            entries.iter().map(|e| e.notification.clone()).collect();
        let Some(message) =
            merge_success_notifications(&notifications, settings.history_url.as_deref())
        else {
            return;
        };
        let mut transferinfo = first.transferinfo.clone();
        if let Value::Object(map) = &mut transferinfo {
            map.insert(
                "file_list_new".into(),
                Value::from(message.file_list_new.clone()),
            );
            map.insert("file_count".into(), Value::from(message.file_count));
            map.insert("total_size".into(), Value::from(message.total_size));
        }
        let delivery = SuccessDelivery {
            meta: first.meta.clone(),
            mediainfo: first.mediainfo.clone(),
            transferinfo,
            message,
        };
        self.inner.messenger.post_success(delivery).await;
    }
}

impl TransferFollowup for TransferResultFollowup {
    fn settled<'a>(
        &'a self,
        task_id: &'a str,
        settled: &'a SettledTask,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if !settled.transferinfo.success && settled.overwrite_declined {
                return;
            }
            let restored = match RestoredTask::restore(&settled.plan) {
                Ok(restored) => restored,
                Err(error) => {
                    tracing::error!("整理结算后续处理无法恢复冻结计划：{task_id} - {error}");
                    return;
                }
            };
            if settled.transferinfo.success {
                self.succeeded(settled, &restored).await;
            } else {
                self.failed(task_id, settled, &restored).await;
            }
        })
    }

    fn job_finished<'a>(
        &'a self,
        settled: &'a SettledTask,
        job: JobSummary,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(self.job_done(settled, job))
    }

    fn release_batch(&self, batch_id: &str, notification_debounce: bool) {
        let debounce_loop = self
            .inner
            .debounce_loop
            .as_ref()
            .filter(|_| notification_debounce);
        self.inner.successes.release_batch(batch_id, debounce_loop);
    }
}

fn option_text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn file_ref(item: &FileItem) -> FileRef {
    FileRef {
        storage: item.storage.clone(),
        path: item
            .has_path()
            .then(|| item.path_os().to_string_lossy().into_owned()),
    }
}

fn media_identity(media: &mp_recognize::MediaInfo) -> MediaIdentity {
    MediaIdentity {
        media_source: media.media_source().map(str::to_owned),
        media_id: media.media_id().map(str::to_owned),
    }
}

/// 分组键所需的任务事实；结算回放路径的任务没有显式媒体身份。
fn group_task(settled: &SettledTask, restored: &RestoredTask) -> GroupTask {
    GroupTask {
        mediainfo: restored.mediainfo.as_ref().map(media_identity),
        task_media: MediaIdentity::default(),
        begin_season: restored.meta.as_ref().and_then(|meta| meta.begin_season),
        username: option_text(&planning_option(&settled.plan, "username")),
        downloader: option_text(&planning_option(&settled.plan, "downloader")),
        download_hash: option_text(&planning_option(&settled.plan, "download_hash")),
        fileitem: Some(file_ref(&settled.fileitem)),
        target_storage: restored.target_storage.clone(),
        target_path: restored.target_path.clone(),
    }
}

/// `build_failure_notification` 读取的任务与结果事实。
fn failure_facts(task_id: &str, settled: &SettledTask, restored: &RestoredTask) -> FailureFacts {
    let info = &settled.transferinfo;
    let fileitem = &settled.fileitem;
    let source = item_json(fileitem);
    FailureFacts {
        media: restored.mediainfo.as_ref().map(|media| FailureMedia {
            title_year: match media.title_year() {
                Value::String(text) => Some(text),
                Value::Null => None,
                other => Some(other.to_string()),
            },
            image: Some(message_image(media)),
        }),
        fileitem: Some(FailureFile {
            name: source
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            path: source
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        season_episode: restored
            .meta
            .as_ref()
            .map(mp_meta::MetaInfo::season_episode),
        username: option_text(&planning_option(&settled.plan, "username")),
        task_id: Some(task_id.to_owned()),
        message: info.message.clone(),
        target_path: info.target_item.as_ref().and_then(|item| {
            item_json(item)
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        failure_stage: info.failure_stage.clone(),
        recovery_action: info.recovery_action.clone(),
        cleanup_status: info.cleanup_status.clone(),
        cleanup_error: info.cleanup_error.clone(),
    }
}

/// `MediaInfo.get_message_image()`：优先背景图，再回退海报（`original` 换成 `w500`），都没有时为空串。
fn message_image(media: &mp_recognize::MediaInfo) -> String {
    let path = |key: &str| {
        media
            .get(key)
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(|p| p.replace("original", "w500"))
    };
    path("backdrop_path")
        .or_else(|| path("poster_path"))
        .unwrap_or_default()
}
