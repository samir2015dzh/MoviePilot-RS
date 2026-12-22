//! 整理批次的刮削事件聚合（Python `app/chain/transfer/scrape.py` 的 `ScrapeBatchMixin`）。
//!
//! 同一批次的整理任务先登记；每个任务整理成功后按目标媒体根目录（存储 + 路径）记录产生的文件；批次关闭且
//! 所有任务都结束后，按记录顺序为每个目标发出一个元数据刮削事件（文件清单去重，`overwrite` 为假）。
//! 不属于批次的任务可直接发出单个事件。
//!
//! 本模块只负责聚合与产出事件载荷；登记与结束的时机、事件投递和批次成功通知的释放由整理工作流
//! （`mp-transfer-flow`，#113）接入。

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use indexmap::IndexMap;
use mp_storage::FileItem;

/// 参与聚合的整理任务。
#[derive(Debug, Clone, Copy)]
pub struct BatchTask<'a, M, I> {
    /// 批次标识（`transfer_batch_id`）
    pub batch_id: Option<&'a str>,
    /// 源文件路径（`task.fileitem.path`），用于跟踪未完成任务
    pub path: &'a str,
    /// 元数据
    pub meta: Option<&'a M>,
    /// 媒体信息
    pub mediainfo: Option<&'a I>,
    /// 源文件是否媒体文件（`_is_media_file`）
    pub is_media_file: bool,
}

/// 任务的整理结果中与刮削有关的部分（`TransferInfo`）。
#[derive(Debug, Clone, Copy)]
pub struct BatchOutcome<'a> {
    /// `need_scrape`
    pub need_scrape: bool,
    /// `target_diritem`：目标媒体根目录
    pub target_diritem: Option<&'a FileItem>,
    /// `file_list_new`：整理产生的文件
    pub files: &'a [String],
}

/// 元数据刮削事件载荷（`EventType.MetadataScrape` 的数据）。
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeEventPayload<M, I> {
    /// 元数据
    pub meta: Option<M>,
    /// 媒体信息
    pub mediainfo: Option<I>,
    /// 刮削根目录
    pub fileitem: FileItem,
    /// 文件清单（已去重）
    pub file_list: Vec<String>,
    /// 是否覆盖
    pub overwrite: bool,
}

/// 刚结束的批次：先释放该批次的成功通知等待，再依次发出刮削事件。
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedBatch<M, I> {
    /// 成功通知是否仍走静默窗口（目录监控逐文件调用，没有完整的批次边界）
    pub notification_debounce: bool,
    /// 按目标聚合的刮削事件，没有需要刮削的目标时为空
    pub events: Vec<ScrapeEventPayload<M, I>>,
}

#[derive(Debug)]
struct Target<M, I> {
    fileitem: FileItem,
    meta: Option<M>,
    mediainfo: Option<I>,
    files: Vec<String>,
}

#[derive(Debug)]
struct Batch<M, I> {
    pending: HashSet<String>,
    targets: IndexMap<(Option<String>, Option<String>), Target<M, I>>,
    closed: bool,
    notification_debounce: bool,
}

impl<M, I> Default for Batch<M, I> {
    fn default() -> Self {
        Self {
            pending: HashSet::new(),
            targets: IndexMap::new(),
            closed: false,
            notification_debounce: false,
        }
    }
}

fn dedup(files: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(files.len());
    for file in files {
        if !out.contains(file) {
            out.push(file.clone());
        }
    }
    out
}

fn target_key(item: &FileItem) -> (Option<String>, Option<String>) {
    (
        item.storage.clone(),
        item.path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    )
}

/// 批次聚合状态（线程安全）。
#[derive(Debug)]
pub struct ScrapeBatches<M, I> {
    batches: Mutex<IndexMap<String, Batch<M, I>>>,
}

impl<M, I> Default for ScrapeBatches<M, I> {
    fn default() -> Self {
        Self {
            batches: Mutex::new(IndexMap::new()),
        }
    }
}

impl<M: Clone, I: Clone> ScrapeBatches<M, I> {
    /// 空状态。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, f: impl FnOnce(&mut IndexMap<String, Batch<M, I>>) -> R) -> R {
        let mut guard = self.batches.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut guard)
    }

    /// 尚未发出事件的批次标识（按创建顺序）。
    #[must_use]
    pub fn remaining(&self) -> Vec<String> {
        self.with(|batches| batches.keys().cloned().collect())
    }

    /// 丢弃所有未结束的批次并返回其标识（按创建顺序）；停机时使用。
    pub fn discard(&self) -> Vec<String> {
        self.with(|batches| batches.drain(..).map(|(id, _)| id).collect())
    }

    /// `_build_transfer_tasks` 开始时建立批次。
    pub fn open(&self, batch_id: &str, notification_debounce: bool) {
        self.with(|batches| {
            let batch = Batch {
                notification_debounce,
                ..Batch::default()
            };
            batches.insert(batch_id.to_owned(), batch);
        });
    }

    /// `_send_metadata_scrape_event`：不属于批次时直接构造单个事件。
    #[must_use]
    pub fn direct_event(
        task: &BatchTask<'_, M, I>,
        outcome: &BatchOutcome<'_>,
    ) -> Option<ScrapeEventPayload<M, I>> {
        if !outcome.need_scrape || !task.is_media_file {
            return None;
        }
        let fileitem = outcome.target_diritem?;
        Some(ScrapeEventPayload {
            meta: task.meta.cloned(),
            mediainfo: task.mediainfo.cloned(),
            fileitem: fileitem.clone(),
            file_list: dedup(outcome.files),
            overwrite: false,
        })
    }

    /// `_register_scrape_batch_task`：登记批次内的任务。
    pub fn register(&self, task: &BatchTask<'_, M, I>) {
        let Some(batch_id) = task.batch_id.filter(|id| !id.is_empty()) else {
            return;
        };
        self.with(|batches| {
            batches
                .entry(batch_id.to_owned())
                .or_default()
                .pending
                .insert(task.path.to_owned());
        });
    }

    /// `_close_scrape_batch`：批次不再接收新任务；任务已全部结束时返回该批次的聚合结果。
    pub fn close(&self, batch_id: Option<&str>) -> Option<FinishedBatch<M, I>> {
        let batch_id = batch_id.filter(|id| !id.is_empty())?;
        self.with(|batches| batches.entry(batch_id.to_owned()).or_default().closed = true);
        self.flush(batch_id)
    }

    /// `_record_scrape_target`：记录任务整理产生的文件（按目标根目录聚合，保留首次出现顺序）。
    pub fn record(&self, task: &BatchTask<'_, M, I>, outcome: &BatchOutcome<'_>) {
        let Some(batch_id) = task.batch_id.filter(|id| !id.is_empty()) else {
            return;
        };
        if !outcome.need_scrape || !task.is_media_file {
            return;
        }
        let Some(fileitem) = outcome.target_diritem else {
            return;
        };
        self.with(|batches| {
            let batch = batches.entry(batch_id.to_owned()).or_default();
            let target = batch
                .targets
                .entry(target_key(fileitem))
                .or_insert_with(|| Target {
                    fileitem: fileitem.clone(),
                    meta: task.meta.cloned(),
                    mediainfo: task.mediainfo.cloned(),
                    files: Vec::new(),
                });
            if target.meta.is_none() {
                target.meta = task.meta.cloned();
            }
            if target.mediainfo.is_none() {
                target.mediainfo = task.mediainfo.cloned();
            }
            for file in outcome.files {
                if !file.is_empty() && !target.files.contains(file) {
                    target.files.push(file.clone());
                }
            }
        });
    }

    /// `_finish_scrape_batch_task`：任务结束（可重复调用）；批次已关闭且任务全部结束时返回该批次的聚合结果。
    pub fn finish(&self, task: &BatchTask<'_, M, I>) -> Option<FinishedBatch<M, I>> {
        let batch_id = task.batch_id.filter(|id| !id.is_empty())?;
        self.with(|batches| {
            batches
                .get_mut(batch_id)
                .map(|batch| batch.pending.remove(task.path))
        })?;
        self.flush(batch_id)
    }

    /// `_flush_scrape_batch_if_ready`。
    fn flush(&self, batch_id: &str) -> Option<FinishedBatch<M, I>> {
        let batch = self.with(|batches| {
            let ready = batches
                .get(batch_id)
                .is_some_and(|batch| batch.closed && batch.pending.is_empty());
            ready.then(|| batches.shift_remove(batch_id)).flatten()
        })?;
        let events = batch
            .targets
            .into_values()
            .map(|target| ScrapeEventPayload {
                meta: target.meta,
                mediainfo: target.mediainfo,
                fileitem: target.fileitem,
                file_list: dedup(&target.files),
                overwrite: false,
            })
            .collect();
        Some(FinishedBatch {
            notification_debounce: batch.notification_debounce,
            events,
        })
    }
}
