//! 历史快照与接口 DTO（Python `project_transfer_history`、`_project_history` 与
//! `app/schemas/history.py` 的 `TransferHistory`、`DownloadHistory`）。

use mp_recognize::identity::normalize_source;
use serde_json::{Map, Value};

use crate::download_history::DownloadHistoryRow;
use crate::error::{HistoryError, HistoryResult};
use crate::feedback::{FailureStage, classify_transfer_failure, refused_existing_target};
use crate::py::{collapse_whitespace, strip};
use crate::retry::{FileFingerprint, RetryPolicy};
use crate::transfer_history::TransferHistoryRow;

/// 规范化媒体身份：来源无效、标识为空或为 `"0"` 时两者都为 `None`。
#[must_use]
pub fn normalize_identity(
    media_source: Option<&str>,
    media_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let source = media_source.and_then(normalize_source);
    let id = media_id.map(|id| strip(id).to_owned());
    match (source, id) {
        (Some(source), Some(id)) if !id.is_empty() && id != "0" => (Some(source), Some(id)),
        _ => (None, None),
    }
}

fn falsy(value: Option<&String>) -> bool {
    value.is_none_or(String::is_empty)
}

/// 脱离数据库的整理历史快照（`TransferHistorySnapshot`）。
///
/// `row` 中的媒体身份已规范化，`failure_stage`、`recovery_action`、`auto_paused` 是派生后的值。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferHistorySnapshot {
    /// 规范化后的行。
    pub row: TransferHistoryRow,
    /// 是否成功（`bool(status)`）。
    pub status: bool,
    /// 派生的连续失败次数。
    pub retry_count: i64,
    /// 是否已耗尽重试。
    pub retry_exhausted: bool,
}

impl TransferHistorySnapshot {
    /// 目标是否为整理前就已存在、本任务没有写入的媒体文件（[`refused_existing_target`]）。
    #[must_use]
    pub fn refused_existing_target(&self) -> bool {
        refused_existing_target(
            Some(self.status),
            self.row.failure_stage.as_deref(),
            self.row.errmsg.as_deref(),
        )
    }

    /// `without_refused_target`：去掉拒绝覆盖记录里的目标，清理旧历史时不会删除已有的媒体文件。
    #[must_use]
    pub fn without_refused_target(mut self) -> Self {
        if self.refused_existing_target() {
            self.row.dest_fileitem = None;
        }
        self
    }

    /// `project_transfer_history`。
    #[must_use]
    pub fn project(mut row: TransferHistoryRow, policy: &RetryPolicy<'_>) -> Self {
        let (source, id) = normalize_identity(row.media_source.as_deref(), row.media_id.as_deref());
        row.media_source = source;
        row.media_id = id;
        let status = row.status.unwrap_or(false);
        let retry_count = match row.retry_count {
            Some(persisted) => i64::from(persisted.max(0)),
            None if !status => policy.failed_retry_count(
                row.src.as_deref(),
                Some(row.src_storage.as_str()),
                &FileFingerprint::from_fileitem(row.src_fileitem.as_ref()),
            ),
            None => 0,
        };
        let retry_exhausted =
            row.auto_paused || (retry_count != 0 && retry_count >= policy.max_failed_retries);
        if row.cleanup_status.as_deref() == Some("failed") {
            let feedback = classify_transfer_failure(Some("下载器清理失败"), false);
            if falsy(row.failure_stage.as_ref()) {
                row.failure_stage = Some(feedback.stage.as_str().to_owned());
            }
            if falsy(row.recovery_action.as_ref()) {
                row.recovery_action = Some(feedback.action.to_owned());
            }
        } else if !status
            && (falsy(row.failure_stage.as_ref()) || falsy(row.recovery_action.as_ref()))
        {
            let feedback = classify_transfer_failure(row.errmsg.as_deref(), false);
            if falsy(row.failure_stage.as_ref()) {
                row.failure_stage = Some(feedback.stage.as_str().to_owned());
            }
            if falsy(row.recovery_action.as_ref()) {
                row.recovery_action = Some(feedback.action.to_owned());
            }
        } else if status {
            row.failure_stage = None;
            row.recovery_action = None;
        }
        row.auto_paused = row.auto_paused || retry_exhausted;
        Self {
            row,
            status,
            retry_count,
            retry_exhausted,
        }
    }

    /// 历史主键。
    #[must_use]
    pub fn id(&self) -> i32 {
        self.row.id
    }

    /// 派生失败阶段的枚举值（未知编码为 `None`）。
    #[must_use]
    pub fn failure_stage(&self) -> Option<FailureStage> {
        self.row
            .failure_stage
            .as_deref()
            .and_then(FailureStage::parse)
    }

    /// 接口 DTO（`schemas.TransferHistory`，不含任务映射字段与下载器名称）。
    pub fn to_api(&self) -> HistoryResult<Value> {
        let row = &self.row;
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        let int = |value: Option<i32>| value.map_or(Value::Null, Value::from);
        let origin = match row.origin.as_deref() {
            None => Value::Null,
            Some("external") => Value::String("external".to_owned()),
            Some(other) => {
                return Err(HistoryError::invalid(format!(
                    "整理历史 #{} 的来源无效：{other}",
                    row.id
                )));
            }
        };
        let registration = match &row.registration {
            None => Value::Null,
            Some(value) => registration_audit(value).ok_or_else(|| {
                HistoryError::invalid(format!("整理历史 #{} 的登记审计无效", row.id))
            })?,
        };
        let errmsg = row
            .errmsg
            .as_deref()
            .filter(|message| !strip(message).is_empty())
            .map_or(Value::Null, |message| {
                Value::String(collapse_whitespace(message))
            });
        let mut out = Map::new();
        out.insert("id".into(), Value::from(row.id));
        out.insert("origin".into(), origin);
        out.insert("registration".into(), registration);
        out.insert("src_storage".into(), Value::String(row.src_storage.clone()));
        out.insert("dest_storage".into(), text(&row.dest_storage));
        out.insert(
            "src_fileitem".into(),
            row.src_fileitem.clone().unwrap_or(Value::Null),
        );
        out.insert(
            "dest_fileitem".into(),
            row.dest_fileitem.clone().unwrap_or(Value::Null),
        );
        out.insert("src".into(), text(&row.src));
        out.insert("dest".into(), text(&row.dest));
        out.insert("mode".into(), text(&row.mode));
        out.insert("type".into(), text(&row.media_type));
        out.insert("media_category_id".into(), text(&row.media_category_id));
        out.insert("category".into(), text(&row.category));
        out.insert(
            "classification_rule_id".into(),
            text(&row.classification_rule_id),
        );
        out.insert(
            "classification_policy_revision".into(),
            int(row.classification_policy_revision),
        );
        out.insert(
            "classification_source".into(),
            text(&row.classification_source),
        );
        out.insert("title".into(), text(&row.title));
        out.insert("year".into(), text(&row.year));
        out.insert("media_source".into(), text(&row.media_source));
        out.insert("media_id".into(), text(&row.media_id));
        out.insert("seasons".into(), text(&row.seasons));
        out.insert("episodes".into(), text(&row.episodes));
        out.insert("image".into(), text(&row.image));
        out.insert("download_hash".into(), text(&row.download_hash));
        out.insert("episode_group".into(), text(&row.episode_group));
        out.insert("status".into(), Value::Bool(self.status));
        out.insert("errmsg".into(), errmsg);
        out.insert("failure_stage".into(), text(&row.failure_stage));
        out.insert("recovery_action".into(), text(&row.recovery_action));
        out.insert("retry_count".into(), Value::from(self.retry_count));
        out.insert("retry_exhausted".into(), Value::Bool(self.retry_exhausted));
        out.insert("auto_paused".into(), Value::Bool(row.auto_paused));
        out.insert("cleanup_status".into(), text(&row.cleanup_status));
        out.insert("cleanup_error".into(), text(&row.cleanup_error));
        out.insert("date".into(), text(&row.date));
        out.insert("files".into(), row.files.clone().unwrap_or(Value::Null));
        Ok(Value::Object(out))
    }
}

/// 按 `TransferRegistrationAudit` 校验并按字段顺序重建登记审计；不符合模型时为 `None`。
#[must_use]
pub fn registration_audit(value: &Value) -> Option<Value> {
    const KEYS: [&str; 5] = [
        "actor_id",
        "actor_name",
        "registered_at",
        "verification",
        "source_state",
    ];
    let map = value.as_object()?;
    if map.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return None;
    }
    let actor_id = match map.get("actor_id")? {
        Value::Number(number) => number.as_i64().filter(|id| *id >= 1)?,
        _ => return None,
    };
    let actor_name = map.get("actor_name")?.as_str()?;
    let name_len = actor_name.chars().count();
    if !(1..=128).contains(&name_len) {
        return None;
    }
    let registered_at = map.get("registered_at")?.as_str()?;
    if registered_at.chars().count() > 40 {
        return None;
    }
    let verification = map.get("verification")?.as_str()?;
    if !["matching_sizes", "native_hardlink", "destination_only"].contains(&verification) {
        return None;
    }
    let source_state = map.get("source_state")?.as_str()?;
    if !["present", "absent"].contains(&source_state) {
        return None;
    }
    let mut out = Map::new();
    out.insert("actor_id".into(), Value::from(actor_id));
    out.insert("actor_name".into(), Value::String(actor_name.to_owned()));
    out.insert(
        "registered_at".into(),
        Value::String(registered_at.to_owned()),
    );
    out.insert(
        "verification".into(),
        Value::String(verification.to_owned()),
    );
    out.insert(
        "source_state".into(),
        Value::String(source_state.to_owned()),
    );
    Some(Value::Object(out))
}

/// 下载历史快照（`DownloadHistorySnapshot`）：媒体身份已规范化。
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadHistorySnapshot {
    /// 规范化后的行。
    pub row: DownloadHistoryRow,
}

impl DownloadHistorySnapshot {
    /// `_project_history`。
    #[must_use]
    pub fn project(mut row: DownloadHistoryRow) -> Self {
        let (source, id) = normalize_identity(row.media_source.as_deref(), row.media_id.as_deref());
        row.media_source = source;
        row.media_id = id;
        Self { row }
    }

    /// 接口 DTO（`schemas.DownloadHistory`）。
    #[must_use]
    pub fn to_api(&self) -> Value {
        let row = &self.row;
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        let mut out = Map::new();
        out.insert("id".into(), Value::from(row.id));
        out.insert("path".into(), Value::String(row.path.clone()));
        out.insert("type".into(), Value::String(row.media_type.clone()));
        out.insert("title".into(), Value::String(row.title.clone()));
        out.insert("year".into(), text(&row.year));
        out.insert("media_source".into(), text(&row.media_source));
        out.insert("media_id".into(), text(&row.media_id));
        out.insert("seasons".into(), text(&row.seasons));
        out.insert("episodes".into(), text(&row.episodes));
        out.insert("image".into(), text(&row.image));
        out.insert("poster".into(), text(&row.poster));
        out.insert("download_hash".into(), text(&row.download_hash));
        out.insert("torrent_name".into(), text(&row.torrent_name));
        out.insert("torrent_description".into(), text(&row.torrent_description));
        out.insert("torrent_site".into(), text(&row.torrent_site));
        out.insert("userid".into(), text(&row.userid));
        out.insert("username".into(), text(&row.username));
        out.insert("channel".into(), text(&row.channel));
        out.insert("date".into(), text(&row.date));
        out.insert("note".into(), row.note.clone().unwrap_or(Value::Null));
        out.insert("media_category_id".into(), text(&row.media_category_id));
        out.insert("media_category".into(), text(&row.media_category));
        out.insert(
            "classification_rule_id".into(),
            text(&row.classification_rule_id),
        );
        out.insert(
            "classification_policy_revision".into(),
            row.classification_policy_revision
                .map_or(Value::Null, Value::from),
        );
        out.insert(
            "classification_source".into(),
            text(&row.classification_source),
        );
        out.insert("episode_group".into(), text(&row.episode_group));
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::FailedRetryCache;

    #[test]
    fn identity_is_normalized_in_pairs() {
        assert_eq!(
            normalize_identity(Some("TMDB"), Some(" 12 ")),
            (Some("themoviedb".into()), Some("12".into()))
        );
        assert_eq!(normalize_identity(Some("tmdb"), Some("0")), (None, None));
        assert_eq!(normalize_identity(None, Some("1")), (None, None));
        assert_eq!(
            normalize_identity(Some("bad source"), Some("1")),
            (None, None)
        );
    }

    #[test]
    fn projection_derives_feedback() {
        let cache = FailedRetryCache::new();
        let policy = RetryPolicy::new(&cache, 3);
        let row = TransferHistoryRow {
            id: 1,
            status: Some(false),
            errmsg: Some("未识别到媒体信息".into()),
            src_storage: "local".into(),
            retry_count: Some(3),
            ..TransferHistoryRow::default()
        };
        let snapshot = TransferHistorySnapshot::project(row, &policy);
        assert_eq!(snapshot.row.failure_stage.as_deref(), Some("recognition"));
        assert!(snapshot.retry_exhausted);
        assert!(snapshot.row.auto_paused);
        let success = TransferHistoryRow {
            id: 2,
            status: Some(true),
            failure_stage: Some("transfer".into()),
            src_storage: "local".into(),
            ..TransferHistoryRow::default()
        };
        let snapshot = TransferHistorySnapshot::project(success, &policy);
        assert_eq!(snapshot.row.failure_stage, None);
        assert_eq!(snapshot.retry_count, 0);
    }
}
