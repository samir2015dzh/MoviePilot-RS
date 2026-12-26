//! 整理失败通知的按钮与 `/redo`（Python `app/chain/transfer/{retry,history}.py` 的交互部分）。

use std::sync::Arc;

use mp_message::Message;
use mp_meta::MediaType;
use mp_recognize::identity::normalize_source;
use mp_runtime::event::BoxFuture;
use mp_transfer_exec::feedback::public_error_message;
use mp_transfer_followup::notifications::{FailedTransferAction, parse_failed_transfer_callback};

use crate::context::Context;
use crate::gateway::Gateway;
use crate::view::number;

/// `/redo` 指定的媒体身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedoIdentity {
    /// 媒体来源。
    pub source: String,
    /// 来源内的编号。
    pub media_id: String,
    /// 电影或电视剧。
    pub kind: MediaType,
}

/// 整理记录的操作。
pub trait TransferActions: Send + Sync {
    /// 重新整理一条记录（`_re_transfer`）；失败为原因，成功可以带说明。`regenerate` 要求重新识别并重新规划。
    fn redo(
        &self,
        history_id: i64,
        identity: Option<RedoIdentity>,
        regenerate: bool,
    ) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// 把失败记录加入 AI 队列：是否已在队列里与说明；服务不可用时为 `None`。
    fn enqueue(&self, history_id: i64) -> BoxFuture<'_, Result<Option<(bool, String)>, String>>;
    /// 整理历史页面的地址；没有配置外部地址时为 `None`。
    fn history_url(&self) -> Option<String>;
}

const REDO_FORMAT: &str = "请输入正确的命令格式：/redo [id] 或 /redo [id] [media_source]|[media_id]|[类型]，[id] 为整理记录编号";

/// 整理交互。
pub struct TransferInteraction {
    gateway: Arc<dyn Gateway>,
    actions: Arc<dyn TransferActions>,
}

impl std::fmt::Debug for TransferInteraction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferInteraction")
            .finish_non_exhaustive()
    }
}

/// `/redo` 的参数。
fn parse_redo(args: &str) -> Option<(i64, Option<RedoIdentity>)> {
    let words: Vec<&str> = args
        .split(mp_notify::py::is_py_space)
        .filter(|word| !word.is_empty())
        .collect();
    let (id, identity) = match words.as_slice() {
        [id] => (id, None),
        [id, identity] => (id, Some(identity)),
        _ => return None,
    };
    let id = number(id)?;
    let Some(identity) = identity else {
        return Some((id, None));
    };
    let parts: Vec<&str> = identity.split('|').collect();
    let [source, media_id, kind] = parts.as_slice() else {
        return None;
    };
    let kind =
        MediaType::from_zh(kind).filter(|kind| matches!(kind, MediaType::Movie | MediaType::Tv))?;
    let identity = RedoIdentity {
        source: normalize_source(source)?,
        media_id: (*media_id).to_owned(),
        kind,
    };
    Some((id, Some(identity)))
}

impl TransferInteraction {
    /// 创建。
    #[must_use]
    pub fn new(gateway: Arc<dyn Gateway>, actions: Arc<dyn TransferActions>) -> Self {
        Self { gateway, actions }
    }

    async fn report(&self, context: &Context, title: impl Into<String>, text: Option<String>) {
        let message = Message {
            text,
            link: self.actions.history_url(),
            ..context.reply(title)
        };
        self.gateway.post(message).await;
    }

    /// `/redo`。
    pub async fn redo(&self, context: &Context, args: &str) {
        let Some((id, identity)) = parse_redo(args) else {
            self.gateway.post(context.reply(REDO_FORMAT)).await;
            return;
        };
        let result = match &identity {
            Some(identity) if identity.media_id.is_empty() => {
                Err("媒体重新识别需要同时提供 media_source 和 media_id".to_owned())
            }
            _ => self.actions.redo(id, identity, false).await,
        };
        if let Err(error) = result {
            let text = public_error_message(Some(&error));
            self.report(context, "手动整理失败", Some(text)).await;
        }
    }

    /// 失败通知的按钮；其他回调返回 `false`。
    ///
    /// # Errors
    ///
    /// 业务处理出错。
    pub async fn callback(&self, context: &Context, data: &str) -> Result<bool, String> {
        let Some((action, id)) = parse_failed_transfer_callback(data) else {
            return Ok(false);
        };
        if action == FailedTransferAction::AiQueue {
            let (title, text) = match self.actions.enqueue(id).await? {
                Some((true, text)) => ("已进入 AI 队列", text),
                Some((false, text)) => ("未能加入 AI 队列", text),
                None => (
                    "AI 队列不可用",
                    "整理失败 AI 队列尚未装配，请稍后重试".to_owned(),
                ),
            };
            self.report(context, title, Some(text)).await;
            return Ok(true);
        }
        let title = format!("开始重新整理记录 #{id} ...");
        self.gateway.post(context.reply(title)).await;
        let regenerate = action == FailedTransferAction::Regenerate;
        match self.actions.redo(id, None, regenerate).await {
            Ok(message) => {
                let title = match message.filter(|message| !message.is_empty()) {
                    Some(message) => public_error_message(Some(&message)),
                    None => format!("整理记录 #{id} 已重新整理"),
                };
                self.report(context, title, None).await;
            }
            Err(error) => {
                let text = public_error_message(Some(&error));
                self.report(context, "重新整理失败", Some(text)).await;
            }
        }
        Ok(true)
    }
}
