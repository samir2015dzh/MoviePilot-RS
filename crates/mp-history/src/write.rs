//! 整理成功、失败历史的写入投影与写入口（Python `app/application/transfer/history.py` 的
//! `success_fields`、`failure_fields` 与 `app/application/history/__init__.py` 的
//! `add_transfer_success`、`add_transfer_fail`）。
//!
//! 投影的输入是已从识别元数据、媒体信息与整理结果中取出的标量事实（[`MetaFacts`]、[`MediaFacts`]、
//! [`TransferFacts`]）；由 `MetaInfo`/`MediaInfo`/`TransferInfo` 提取事实的步骤随整理链（#46/#47）接入。

use serde_json::Value;
use sqlx::PgConnection;

use crate::error::{HistoryError, HistoryResult};
use crate::feedback::classify_transfer_failure;
use crate::transfer_history::{self, TransferHistoryRow, TransferHistoryWrite};

/// 源文件项事实。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceFacts {
    /// `fileitem.path`。
    pub path: Option<String>,
    /// `fileitem.storage`。
    pub storage: Option<String>,
    /// `fileitem.model_dump()`。
    pub fileitem: Value,
}

/// 文件名识别结果（`MetaBase`）中写入历史的字段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetaFacts {
    /// `meta.name`。
    pub name: Option<String>,
    /// `meta.season`（`Sxx`）。
    pub season: Option<String>,
    /// `meta.episode`（`Exx`）。
    pub episode: Option<String>,
    /// `str(meta.year)`。
    pub year: Option<String>,
    /// `meta.type.value`。
    pub media_type: Option<String>,
    /// `resolve_media_identity(media=meta)` 的来源。
    pub media_source: Option<String>,
    /// `resolve_media_identity(media=meta)` 的原生标识。
    pub media_id: Option<String>,
}

/// 媒体识别结果（`MediaInfo`）中写入历史的字段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaFacts {
    /// `mediainfo.type.value`（没有类型时为空串）。
    pub media_type: String,
    /// 最终分类稳定标识。
    pub media_category_id: Option<String>,
    /// 最终分类兼容路径快照。
    pub category: Option<String>,
    /// 命中的分类规则。
    pub classification_rule_id: Option<String>,
    /// 分类策略版本。
    pub classification_policy_revision: Option<i32>,
    /// 最终分类来源。
    pub classification_source: Option<String>,
    /// `mediainfo.title`。
    pub title: Option<String>,
    /// `str(mediainfo.year)`（年份为空值时为 `None`）。
    pub year: Option<String>,
    /// 媒体来源。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
    /// `get_poster_image()`。
    pub image: Option<String>,
    /// 剧集组。
    pub episode_group: Option<String>,
}

/// 整理结果（`TransferInfo`）中写入历史的字段。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TransferFacts {
    /// 目标文件项 `model_dump()`；没有目标项时为 `None`。
    pub target_item: Option<Value>,
    /// 目标文件路径。
    pub target_path: Option<String>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 失败原因。
    pub message: Option<String>,
    /// 是否因覆盖策略跳过。
    pub overwrite_skipped: bool,
    /// 整理结果给出的失败阶段。
    pub failure_stage: Option<String>,
    /// 整理结果给出的恢复动作。
    pub recovery_action: Option<String>,
    /// 下载器清理状态。
    pub cleanup_status: Option<String>,
    /// 下载器清理错误。
    pub cleanup_error: Option<String>,
    /// `file_list`。
    pub file_list: Value,
}

/// 写入口的公共参数。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryContext {
    /// 整理方式。
    pub mode: String,
    /// 下载器。
    pub downloader: Option<String>,
    /// 种子 hash。
    pub download_hash: Option<String>,
}

fn source_path(source: &SourceFacts) -> HistoryResult<String> {
    source
        .path
        .clone()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| HistoryError::invalid("整理历史缺少源文件路径"))
}

fn nonempty(value: Option<&String>) -> Option<String> {
    value.filter(|s| !s.is_empty()).cloned()
}

fn history_title(meta: Option<&MetaFacts>, media: Option<&MediaFacts>) -> Option<String> {
    media
        .and_then(|m| nonempty(m.title.as_ref()))
        .or_else(|| meta.and_then(|m| nonempty(m.name.as_ref())))
}

fn base_write(
    source: &SourceFacts,
    context: &HistoryContext,
    media: &MediaFacts,
    transfer: &TransferFacts,
) -> HistoryResult<TransferHistoryWrite> {
    Ok(TransferHistoryWrite {
        src: source_path(source)?,
        src_storage: source.storage.clone(),
        src_fileitem: Some(source.fileitem.clone()),
        dest: transfer
            .target_item
            .as_ref()
            .and(transfer.target_path.clone()),
        dest_storage: transfer
            .target_item
            .as_ref()
            .and(transfer.target_storage.clone()),
        dest_fileitem: transfer.target_item.clone(),
        mode: Some(context.mode.clone()),
        media_type: Some(media.media_type.clone()),
        media_category_id: media.media_category_id.clone(),
        category: media.category.clone(),
        classification_rule_id: media.classification_rule_id.clone(),
        classification_policy_revision: media.classification_policy_revision,
        classification_source: media.classification_source.clone(),
        media_source: media.media_source.clone(),
        media_id: media.media_id.clone(),
        image: media.image.clone(),
        downloader: context.downloader.clone(),
        download_hash: context.download_hash.clone(),
        episode_group: media.episode_group.clone(),
        files: Some(transfer.file_list.clone()),
        ..TransferHistoryWrite::default()
    })
}

/// `success_fields`：整理成功记录的写入命令。
pub fn success_fields(
    source: &SourceFacts,
    context: &HistoryContext,
    meta: &MetaFacts,
    media: &MediaFacts,
    transfer: &TransferFacts,
) -> HistoryResult<TransferHistoryWrite> {
    let mut write = base_write(source, context, media, transfer)?;
    write.title = history_title(Some(meta), Some(media));
    write.year.clone_from(&media.year);
    write.seasons.clone_from(&meta.season);
    write.episodes.clone_from(&meta.episode);
    write.status = true;
    write.retry_count = Some(0);
    write.auto_paused = false;
    Ok(write)
}

/// 失败写入的计数参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FailureCounters {
    /// 当前文件版本累计失败次数。
    pub retry_count: Option<i32>,
    /// 是否已达到自动整理暂停阈值。
    pub auto_paused: bool,
}

/// `failure_fields`：整理失败记录的写入命令。识别结果与整理结果齐备时写完整字段，否则只保存
/// 文件名元数据与失败原因（不写目标路径）。
pub fn failure_fields(
    source: &SourceFacts,
    context: &HistoryContext,
    meta: Option<&MetaFacts>,
    media: Option<&MediaFacts>,
    transfer: Option<&TransferFacts>,
    counters: FailureCounters,
) -> HistoryResult<TransferHistoryWrite> {
    let raw_error = match transfer {
        Some(transfer) => transfer.message.clone(),
        None => Some("未识别到媒体信息".to_owned()),
    };
    let feedback = classify_transfer_failure(
        raw_error.as_deref(),
        transfer.is_some_and(|t| t.overwrite_skipped),
    );
    let public_error = nonempty(raw_error.as_ref()).unwrap_or_else(|| "未知错误".to_owned());
    let mut write = if let (Some(media), Some(transfer)) = (media, transfer) {
        let mut write = base_write(source, context, media, transfer)?;
        write.title = history_title(meta, Some(media));
        write.year = media
            .year
            .clone()
            .or_else(|| meta.and_then(|m| m.year.clone()));
        write.failure_stage = nonempty(transfer.failure_stage.as_ref())
            .or_else(|| Some(feedback.stage.as_str().to_owned()));
        write.recovery_action = nonempty(transfer.recovery_action.as_ref())
            .or_else(|| Some(feedback.action.to_owned()));
        write.cleanup_status.clone_from(&transfer.cleanup_status);
        write.cleanup_error.clone_from(&transfer.cleanup_error);
        write
    } else {
        TransferHistoryWrite {
            src: source_path(source)?,
            src_storage: source.storage.clone(),
            src_fileitem: Some(source.fileitem.clone()),
            mode: Some(context.mode.clone()),
            media_type: meta.and_then(|m| m.media_type.clone()),
            title: history_title(meta, None),
            year: meta.and_then(|m| m.year.clone()),
            media_source: meta.and_then(|m| m.media_source.clone()),
            media_id: meta.and_then(|m| m.media_id.clone()),
            downloader: context.downloader.clone(),
            download_hash: context.download_hash.clone(),
            failure_stage: Some(feedback.stage.as_str().to_owned()),
            recovery_action: Some(feedback.action.to_owned()),
            ..TransferHistoryWrite::default()
        }
    };
    write.seasons = meta.and_then(|m| m.season.clone());
    write.episodes = meta.and_then(|m| m.episode.clone());
    write.status = false;
    write.errmsg = Some(public_error);
    write.retry_count = counters.retry_count;
    write.auto_paused = counters.auto_paused;
    Ok(write)
}

/// `add_transfer_success` / `add_transfer_fail` 的持久化：按源路径替换旧的非持久历史。
pub async fn add_transfer_history(
    conn: &mut PgConnection,
    write: &TransferHistoryWrite,
    date: &str,
) -> HistoryResult<TransferHistoryRow> {
    transfer_history::replace_by_src(conn, write, date).await
}
