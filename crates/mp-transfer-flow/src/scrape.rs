//! 整理批次的刮削事件与成功通知等待（Python `app/chain/transfer/scrape.py` 及其调用点，工单 #113）。
//!
//! 每次整理请求是一个批次：开始构建任务时建立，任务入队或登记作业视图时登记，任务结束（成功、失败、取消、
//! 入队失败、没有取得租约）时移除，请求的任务都已提交后关闭。批次关闭且任务全部结束时，先释放等待该批次的
//! 成功通知，再为每个需要刮削的目标目录发出一个 `metadata.scrape` 事件。
//!
//! 恢复回放的任务不属于任何批次：所属作业全部结束时按最后一个任务的结果直接发出一个事件。
//!
//! 批次只存在内存里，与 Python 相同：停机时未结束的批次连同已记录的目标一起丢弃，不发出事件；已持久登记、尚未
//! 执行的任务由下次启动回放，走直接发出的路径。

use std::sync::Arc;

use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use mp_scrape::{
    BatchOutcome, BatchTask, FinishedBatch, MetadataScrapeEvent, ScrapeBatches, ScrapeEventPayload,
};
use mp_transfer::snapshot::{media_to_dict, meta_to_dict, restore_media, restore_meta};
use mp_transfer_exec::transferinfo::{TransferInfo, fileitem_from_json, item_json};
use serde_json::{Value, json};

use crate::files::path_text;
use crate::workflow::{FlowTask, TransferFlow};

/// 待发出的刮削事件。
pub type ScrapeEvent = ScrapeEventPayload<MetaInfo, MediaInfo>;

/// 刮削事件的发送端（生产为事件总线），收到 [`event_payload`] 的载荷；只负责投递，不能阻塞。
pub type ScrapeSink = Arc<dyn Fn(Value) + Send + Sync>;

/// 批次状态。
pub(crate) type Batches = ScrapeBatches<MetaInfo, MediaInfo>;

/// `metadata.scrape` 的事件载荷（`MetadataScrapeContractData`）：元数据与媒体信息为 `to_dict()` 快照。
///
/// `restored` 表示元数据由持久快照恢复：Python 恢复时逐字段赋值，`_explicit_episodes` 为空也会出现在快照里。
#[must_use]
pub fn event_payload(event: &ScrapeEvent, restored: bool) -> Value {
    let meta = event.meta.as_ref().map(|meta| {
        let mut fields = meta_to_dict(meta);
        if restored {
            fields.entry("_explicit_episodes").or_insert(Value::Null);
        }
        fields
    });
    json!({
        "meta": meta,
        "mediainfo": event.mediainfo.as_ref().map(media_to_dict),
        "fileitem": item_json(&event.fileitem),
        "file_list": event.file_list,
        "overwrite": event.overwrite,
    })
}

/// 由事件载荷还原刮削请求。事件可以由插件发出：缺少或无效的媒体信息按没有处理，由刮削链按路径识别。
#[must_use]
pub fn event_from_payload(payload: &Value) -> MetadataScrapeEvent {
    let snapshot = |name: &str| payload.get(name).and_then(Value::as_object);
    let ignored = |name: &str, error: mp_transfer::error::TransferError| {
        tracing::warn!("刮削事件的 {name} 无效，已忽略：{error}");
    };
    MetadataScrapeEvent {
        fileitem: payload.get("fileitem").and_then(fileitem_from_json),
        file_list: payload
            .get("file_list")
            .and_then(Value::as_array)
            .map(|files| {
                files
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        meta: snapshot("meta").and_then(|meta| {
            restore_meta(Some(meta), None)
                .map_err(|error| ignored("meta", error))
                .ok()
        }),
        mediainfo: snapshot("mediainfo").and_then(|media| {
            restore_media(Some(media))
                .map_err(|error| ignored("mediainfo", error))
                .ok()
        }),
        overwrite: payload.get("overwrite").and_then(Value::as_bool) == Some(true),
    }
}

/// 批次聚合使用的任务视图。
fn batch_task<'a>(
    task: &'a FlowTask,
    path: &'a str,
    is_media_file: bool,
) -> BatchTask<'a, MetaInfo, MediaInfo> {
    BatchTask {
        batch_id: task.transfer_batch_id.as_deref(),
        path,
        meta: task.task.meta.as_ref(),
        mediainfo: task.task.mediainfo.as_ref(),
        is_media_file,
    }
}

impl TransferFlow {
    /// 尚未结束的整理批次。
    #[must_use]
    pub fn open_batches(&self) -> Vec<String> {
        self.batches.remaining()
    }

    /// `_register_scrape_batch_task`。
    pub(crate) fn register_batch_task(&self, task: &FlowTask) {
        let path = path_text(&task.task.fileitem).unwrap_or_default();
        self.batches.register(&batch_task(task, &path, false));
    }

    /// `_finish_scrape_batch_task`：可重复调用。
    pub(crate) fn finish_batch_task(&self, task: &FlowTask) {
        let path = path_text(&task.task.fileitem).unwrap_or_default();
        let finished = self.batches.finish(&batch_task(task, &path, false));
        self.batch_finished(task.transfer_batch_id.as_deref(), finished);
    }

    /// `_close_scrape_batch`。
    pub(crate) fn close_batch(&self, batch_id: &str) {
        let finished = self.batches.close(Some(batch_id));
        self.batch_finished(Some(batch_id), finished);
    }

    /// 停机时丢弃未结束的批次。
    pub(crate) fn discard_batches(&self) {
        let discarded = self.batches.discard();
        if !discarded.is_empty() {
            tracing::warn!(
                "整理服务停止，{} 个未完成批次的刮削已取消，未执行的文件下次启动后继续整理",
                discarded.len()
            );
        }
    }

    /// 释放该批次的成功通知等待，再发出刮削事件。
    fn batch_finished(
        &self,
        batch_id: Option<&str>,
        finished: Option<FinishedBatch<MetaInfo, MediaInfo>>,
    ) {
        let (Some(batch_id), Some(finished)) = (batch_id, finished) else {
            return;
        };
        if let Some(followup) = &self.deps.followup {
            followup.release_batch(batch_id, finished.notification_debounce);
        }
        for event in finished.events {
            self.send_scrape(&event, false);
        }
    }

    fn send_scrape(&self, event: &ScrapeEvent, restored: bool) {
        if let Some(sink) = &self.deps.scrape {
            sink(event_payload(event, restored));
        }
    }

    /// `_record_scrape_target`：把成功结果并入批次。
    pub(crate) async fn record_scrape_target(&self, task: &FlowTask, info: &TransferInfo) {
        if task.transfer_batch_id.is_none() || !self.scrapes(task, info).await {
            return;
        }
        let path = path_text(&task.task.fileitem).unwrap_or_default();
        let files = info.file_list_new.as_deref().unwrap_or_default();
        self.batches
            .record(&batch_task(task, &path, true), &outcome(info, files));
    }

    /// `_send_metadata_scrape_event`：没有批次的任务在作业结束时直接发出事件；`files` 为作业的全部目标文件。
    pub(crate) async fn send_job_scrape(
        &self,
        task: &FlowTask,
        info: &TransferInfo,
        files: &[String],
    ) {
        if !self.scrapes(task, info).await {
            return;
        }
        let path = path_text(&task.task.fileitem).unwrap_or_default();
        if let Some(event) =
            Batches::direct_event(&batch_task(task, &path, true), &outcome(info, files))
        {
            self.send_scrape(&event, task.meta_restored);
        }
    }

    /// 整理结果需要刮削，且源文件是主要媒体文件。
    async fn scrapes(&self, task: &FlowTask, info: &TransferInfo) -> bool {
        info.need_scrape == Some(true)
            && info.target_diritem.is_some()
            && self
                .deps
                .rules
                .current()
                .is_media(&task.task.fileitem, &self.deps.storage)
                .await
    }
}

fn outcome<'a>(info: &'a TransferInfo, files: &'a [String]) -> BatchOutcome<'a> {
    BatchOutcome {
        need_scrape: info.need_scrape == Some(true),
        target_diritem: info.target_diritem.as_ref(),
        files,
    }
}
