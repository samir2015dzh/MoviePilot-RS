//! 按历史记录重新整理（Python `FailedRetryMixin._re_transfer`），供聊天里的 `/redo` 与整理失败通知的按钮使用。
//!
//! 没有给出媒体身份时，新历史沿用原持久计划，只登记重试意图；给出身份或点了「重新生成计划」表示要求重新规划：先放弃旧任务并清理旧目标
//! 与历史，再前台整理一次。没有持久任务的历史（含已成功的）两种情况都前台整理。

use std::path::Path;
use std::sync::Arc;

use mp_history::{TransferHistorySnapshot, transfer_history};
use mp_meta::{MediaType, parse_metainfo_path};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value};

use crate::error::FlowResult;
use crate::recognizer::{IdQuery, MetaQuery};
use crate::workflow::{FlowEnv, TransferFlow, TransferRequest, truthy};

/// 用户指定的媒体身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedoIdentity {
    /// 媒体来源。
    pub source: String,
    /// 来源原生编号。
    pub media_id: String,
    /// 媒体类型。
    pub mtype: Option<MediaType>,
}

impl TransferFlow {
    /// 重新整理一条历史；返回 `(是否成功, 说明)`，说明是可以直接回复用户的文字。`regenerate` 要求重新识别并重新规划，
    /// 不沿用原计划。
    ///
    /// # Errors
    ///
    /// 配置读取、数据库或整理流程出错（Python 中以异常抛出）。
    pub async fn redo(
        self: &Arc<Self>,
        history_id: i64,
        identity: Option<RedoIdentity>,
        regenerate: bool,
    ) -> FlowResult<(bool, String)> {
        let flow = Arc::clone(self);
        crate::detach::detached(move || async move {
            Box::pin(flow.redo_local(history_id, identity, regenerate)).await
        })
        .await
    }

    async fn redo_local(
        &self,
        history_id: i64,
        identity: Option<RedoIdentity>,
        regenerate: bool,
    ) -> FlowResult<(bool, String)> {
        let failed = |message: &str| Ok((false, message.to_owned()));
        let env = self.load_env().await?;
        let policy = self.policy(&env);
        let row = {
            let mut conn = self.pool().acquire().await?;
            transfer_history::get_i64(&mut conn, history_id).await?
        };
        let Some(row) = row else {
            tracing::error!("整理记录不存在，ID：{history_id}");
            return failed("整理记录不存在");
        };
        let history = TransferHistorySnapshot::project(row, &policy);
        if identity.is_none()
            && !regenerate
            && let Some(result) = self.request_durable_retry(&history, "history_redo").await
        {
            return Ok(result);
        }
        let src = history.row.src.clone().unwrap_or_default();
        if !tokio::fs::try_exists(&src).await.unwrap_or(false) {
            return Ok((false, format!("源目录不存在：{src}")));
        }
        let (media, mtype) = self.redo_media(&env, &history, identity.as_ref()).await;
        let Some(media) = media else {
            return failed("未识别到媒体信息，请检查媒体来源和媒体 ID 后重试");
        };
        let name = Path::new(&src).file_name().unwrap_or_default();
        let title = mp_media::text::py_str(&media.title_year());
        tracing::info!("{} 识别为：{title}", name.display());

        // 有意差异：Python 先删旧目标再看源文件数据，数据缺失时文件已删、整理没做，还回报成功。
        let Some(source) = present(history.row.src_fileitem.as_ref()).and_then(file_item) else {
            return failed("源文件历史数据无效");
        };
        // 拒绝覆盖所指向的已有文件来自其他任务，不随本次重新整理清理；工作流里也不能再按「重新整理」删它。
        let refused = history.refused_existing_target();
        let history = history.without_refused_target();
        let task = history.row.transfer_task_id.as_deref();
        if task.is_some_and(|task| !task.is_empty()) {
            let (deleted, message) = self
                .delete_manual_history(&env, &policy, &history, None)
                .await?;
            if !deleted {
                return Ok((false, message));
            }
        } else if let Some(dest) = present(history.row.dest_fileitem.as_ref()) {
            let Some(dest) = file_item(dest) else {
                return failed("目标文件历史数据无效");
            };
            if !self.target_taken_over(&env, &history).await? {
                self.storage().delete(&dest).await;
            }
        }
        let (media_source, media_id) = identity
            .map(|identity| (identity.source, identity.media_id))
            .unzip();
        let request = TransferRequest {
            // 有意差异：Python 不传，重新整理成功的记录时旧目标已删除，整理却因「已整理过」跳过，媒体库丢失文件。
            reorganize: !refused,
            mediainfo: Some(media),
            mtype,
            media_source,
            media_id,
            download_hash: history.row.download_hash.clone(),
            force: true,
            background: false,
            manual: true,
            ..TransferRequest::new(source)
        };
        let result = Box::pin(self.run_workflow(&env, request, None)).await?;
        if result.success {
            return Ok((true, String::new()));
        }
        Ok((false, mp_media::text::py_str(&result.payload)))
    }

    /// 依次按用户指定的身份、历史里的身份与源路径识别；同时返回整理请求的类型提示。
    async fn redo_media(
        &self,
        env: &FlowEnv,
        history: &TransferHistorySnapshot,
        identity: Option<&RedoIdentity>,
    ) -> (Option<MediaInfo>, Option<MediaType>) {
        let row = &history.row;
        let recorded = || {
            let source = row.media_source.clone().filter(|text| !text.is_empty())?;
            let media_id = row.media_id.clone().filter(|text| !text.is_empty())?;
            let mtype = row.media_type.as_deref().and_then(MediaType::from_zh);
            Some(RedoIdentity {
                source,
                media_id,
                mtype,
            })
        };
        let episode_group = row.episode_group.clone();
        if let Some(identity) = identity.cloned().or_else(recorded) {
            let query = IdQuery {
                mtype: identity.mtype,
                media_source: identity.source,
                media_id: identity.media_id,
                episode_group,
            };
            let media = match self.recognizer().recognize_media(query).await {
                Some(media) => Some(self.recognizer().obtain_images(media).await),
                None => None,
            };
            return (media, identity.mtype);
        }
        let src = row.src.as_deref().unwrap_or_default();
        let mut meta = parse_metainfo_path(src, None, &env.parse_options);
        let query = MetaQuery {
            episode_group,
            ..MetaQuery::default()
        };
        let media = self.recognizer().recognize_by_meta(&mut meta, query).await;
        (media, None)
    }
}

/// 有内容的历史文件项。
fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| truthy(Some(value)))
}

fn file_item(value: &Value) -> Option<mp_storage::FileItem> {
    let payload: &Map<String, Value> = value.as_object()?;
    mp_transfer::snapshot::fileitem_from_payload(payload).ok()
}
