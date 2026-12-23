//! 单个下载提交链（工单 #56；Python `app/chain/download/{submission,history,processing,directory}.py`、
//! `app/application/download/admission.py`）。
//!
//! - [`context`]：`TorrentInfo` 与 `Context`（`to_dict` 快照）；
//! - [`identity`]：非 TMDB 下载身份转 TMDB（`convert_download_identity_to_tmdb`）；
//! - [`message`]：下载链发送的通知消息（`Message.model_dump(mode="json")`）；
//! - [`chain`]：`download_single` 全流程——补全媒体、`ResourceDownload`/`ResourceSubmit` 钩子、下载目录解析、
//!   获取种子、调用 #55 的提交编排、成功结算（#54 的原子写入）、受理未确认写待确认、拒绝写失败记录与退避；
//! - [`outbox`]：`download.added`（展开事件处理器子投递）、`download.added.notification`（经消息端口投递）、
//!   `download.added.module`（Python 已无模块实现，登记为空处理以认领遗留消息）。
//!
//! # 端口
//!
//! 宿主注入：媒体补全与跨来源投影（[`SubmissionRecognizer`]）、提交前钩子（[`SubmissionHooks`]，插件可取消
//! 或替换保存目录；默认放行）、消息发送（[`DownloadMessenger`]，正式服务由 `mp-api` 的 `messaging` 接入
//! `mp-message`）、下载目录配置（[`DirectorySource`]）、订阅治理（[`SubscriptionGovernance`]，由 `mp-subscribe` 的
//! `policy` 实现）。
//!
//! # 与 Python 的有意差异
//!
//! - 跨来源投影（`convert_media_identity`）与 `supplement_tmdb_info` 由宿主实现；Rust 尚未移植投影，生产装配返回
//!   “无法投影”，非 TMDB 身份保持原样。
//! - 下载器模块健康诊断（`_missing_downloader_diagnostic`，读取模块初始化错误）未移植，实例缺失提示不带诊断后缀。
//! - 待确认记录写库失败时只记错误日志，不使用 Python 的进程内兜底缓存（核对见 [`crate::pending`]，同样不用）。
//! - 结算事务失败时返回错误（Python 抛出异常，接口返回 500）；提交后立即投递 `download.added` 的错误只记日志
//!   （Python 抛出 `PostCommitEffectError`）。
//! - 添加失败的日志写站点与种子名称，不写下载地址；失败原因里的磁力链接在日志里只留开头。两者都可能带有 passkey，
//!   Python 原样写出。

pub mod chain;
pub mod context;
pub mod identity;
pub mod message;
pub mod outbox;

use std::future::Future;
use std::pin::Pin;

use mp_meta::MetaInfo;
use mp_naming::DirectoryHelper;
use mp_recognize::MediaInfo;
use serde_json::{Map, Value};

pub use chain::{
    DownloadSubmitter, SubmissionError, SubmissionSettings, SubmitArgs, SubmitOutcome,
};
pub use context::{DownloadContext, TorrentInfo};
pub use identity::{
    ConvertOptions, ConvertedIdentity, IdentityConverter, convert_download_identity_to_tmdb,
};
pub use message::NotificationMessage;
pub use outbox::DownloadOutboxHandlers;

/// 装箱的 `Send` 异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 媒体补全与身份转换端口（Python `MediaChain`）。
pub trait SubmissionRecognizer: IdentityConverter {
    /// `supplement_tmdb_info(media, meta)`：为非 TMDB 主源补充 TMDB 辅助信息；补全失败为 `None`
    /// （Python 返回非 `MediaInfo`，下载链报“媒体信息补全失败”）。
    fn supplement_tmdb_info<'a>(
        &'a self,
        media: MediaInfo,
        meta: &'a MetaInfo,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        let _ = meta;
        Box::pin(async move { Some(media) })
    }
}

/// `ResourceDownload` 事件的输入（`ResourceDownloadEventData`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ResourceDownloadEvent {
    /// 本次目标集数（请求集数或标题元数据的集数）。
    pub episodes: Vec<i64>,
    /// 通知渠道。
    pub channel: Option<String>,
    /// 下载来源。
    pub origin: Option<String>,
    /// 调用方指定的下载器。
    pub downloader: Option<String>,
    /// 保存目录（空白视为未指定，为 `None`）。
    pub save_path: Option<String>,
    /// 用户 ID。
    pub userid: Value,
    /// 用户名。
    pub username: Option<String>,
    /// 媒体分类。
    pub media_category: Option<String>,
}

/// `ResourceDownload` 事件处理结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResourceDownloadDecision {
    /// 被取消时的说明（`event_data.reason`）。
    pub cancel: Option<String>,
    /// 处理器改写的保存目录（`options["save_path"]`）；`None` 表示未改写。
    pub save_path: Option<Option<String>>,
}

/// `ResourceSubmit` 事件的输入（`ResourceSubmitEventData`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ResourceSubmitEvent {
    /// 种子真实 `info_hash`（排序）。
    pub hashes: Vec<String>,
    /// 本次目标集数。
    pub episodes: Vec<i64>,
    /// 通知渠道。
    pub channel: Option<String>,
    /// 下载来源。
    pub origin: Option<String>,
    /// 下载器（调用方指定或站点配置）。
    pub downloader: Option<String>,
    /// 最终下载保存地址。
    pub save_path: String,
    /// 种子顶层目录。
    pub folder_name: String,
    /// 种子文件清单。
    pub file_list: Vec<String>,
    /// 是否用户明确指定。
    pub user_specified: bool,
    /// 用户 ID。
    pub userid: Value,
    /// 用户名。
    pub username: Option<String>,
    /// 媒体分类。
    pub media_category: Option<String>,
    /// 下载任务标签。
    pub label: Option<String>,
}

/// 提交前钩子（Python `ChainEventType.ResourceDownload`/`ResourceSubmit` 链式事件）。默认放行。
pub trait SubmissionHooks: Send + Sync {
    /// `ResourceDownload`：可取消、改写保存目录或替换上下文中的媒体、元数据与种子。
    fn resource_download<'a>(
        &'a self,
        context: &'a mut DownloadContext,
        event: &'a ResourceDownloadEvent,
    ) -> BoxFuture<'a, ResourceDownloadDecision> {
        let _ = (context, event);
        Box::pin(async { ResourceDownloadDecision::default() })
    }

    /// `ResourceSubmit`：返回取消说明表示不提交下载器。
    fn resource_submit<'a>(
        &'a self,
        context: &'a DownloadContext,
        event: &'a ResourceSubmitEvent,
    ) -> BoxFuture<'a, Option<String>> {
        let _ = (context, event);
        Box::pin(async { None })
    }
}

/// 不处理任何事件的钩子（插件系统接入前的默认实现）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSubmissionHooks;

impl SubmissionHooks for NoSubmissionHooks {}

/// 渲染通知模板所用的业务对象（`MessageTemplateHelper.render` 的关键字参数）。
#[derive(Debug, Clone, Default)]
pub struct NotificationContext {
    /// 元数据。
    pub meta: Option<MetaInfo>,
    /// 媒体信息。
    pub media: Option<MediaInfo>,
    /// 种子信息（`TorrentInfo.to_dict()`）。
    pub torrent: Option<Map<String, Value>>,
    /// 其余模板变量，如 `username`、`download_episodes`。
    pub extra: Map<String, Value>,
}

/// 消息发送端口（Python `post_message`、`post_message_strict` 与 `messagehelper.put`）。
///
/// 需要与业务数据一起提交的通知先用 [`Self::snapshot`] 渲染并冻结，之后用 [`Self::post_snapshot`] 即时发送，或由
/// Outbox 用 [`Self::deliver`] 投递；其余通知直接 [`Self::post_message`]。
pub trait DownloadMessenger: Send + Sync {
    /// 发送通知（`post_message`）：交出后即返回，发送失败不影响业务。
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()>;

    /// 按通知模板渲染，返回可以保存的消息快照（`Message.model_dump(mode="json")`）。默认不渲染。
    fn snapshot(
        &self,
        message: NotificationMessage,
        context: NotificationContext,
    ) -> BoxFuture<'_, Map<String, Value>> {
        let _ = context;
        Box::pin(async move { message.model_dump() })
    }

    /// 发送已冻结的通知（`post_message(Message.model_validate(snapshot))`），等渠道处理完再返回：返回后它的持久记录就
    /// 标为完成了。
    fn post_snapshot<'a>(&'a self, snapshot: &'a Map<String, Value>) -> BoxFuture<'a, ()> {
        self.post_message(NotificationMessage::from_snapshot(snapshot))
    }

    /// 投递 Outbox 中的通知（`post_message_strict(message, event_key=...)`）；返回错误时稍后重试。
    fn deliver<'a>(
        &'a self,
        snapshot: &'a Map<String, Value>,
        event_key: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        let _ = event_key;
        Box::pin(async move {
            self.post_snapshot(snapshot).await;
            Ok(())
        })
    }

    /// 系统消息（`messagehelper.put(text, title=..., role="system", level="error")`）。
    fn system_message<'a>(&'a self, text: &'a str, title: &'a str) -> BoxFuture<'a, ()>;
}

/// 只写日志的消息端口：没有装配消息服务时使用。
#[derive(Debug, Clone, Copy, Default)]
pub struct LogMessenger;

impl DownloadMessenger for LogMessenger {
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            tracing::info!(
                "【{}】{}\n{}",
                message.mtype.as_deref().unwrap_or_default(),
                message.title.as_deref().unwrap_or_default(),
                message.text.as_deref().unwrap_or_default()
            );
        })
    }

    fn system_message<'a>(&'a self, text: &'a str, title: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            tracing::error!("【{title}】{text}");
        })
    }
}

/// 下载目录配置来源（每次提交读取当前的 `Directories`、`Storages` 与分类策略）。
pub trait DirectorySource: Send + Sync {
    /// 当前目录规则。
    fn directory_helper(&self) -> BoxFuture<'_, Result<DirectoryHelper, String>>;
}

/// 订阅下载治理（Python `SubscriptionDownloadGovernance`；实现在 `mp-subscribe` 的 `policy`）。
pub trait SubscriptionGovernance: Send + Sync {
    /// 上报结果：`rejected`、`submitted` 或 `failed`。
    fn report(&self, context: &DownloadContext, decision: &str, reason: Option<&str>);
    /// 订阅执行是否已停止。
    fn cancelled(&self) -> bool {
        false
    }
    /// 冻结订阅提交快照（写 `context.subscription_download`）。
    fn prepare_submission(&self, context: &mut DownloadContext) {
        let _ = context;
    }
    /// 持有下载器任务锁、即将添加任务前的最后一次核验；返回 `false` 时不提交（默认总是允许）。
    ///
    /// 订阅搜索在这里确认任务租约仍然有效、订阅没有被取消、暂停、删除或修改（#82）。
    fn authorize(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
    /// 标记开始产生下载副作用。
    fn mark_started(&self) {}
}

/// `subscription_download_label`：订阅提交快照的日志标签。
#[must_use]
pub fn subscription_download_label(
    submission: Option<&serde_json::Map<String, Value>>,
) -> Option<String> {
    let submission = submission.filter(|map| !map.is_empty())?;
    match submission.get("submission_type").and_then(Value::as_str) {
        Some("initial") => Some("首次订阅".to_owned()),
        Some("upgrade") => Some(
            if mp_media::text::truthy(submission.get("best_version_full")) {
                "全集洗版"
            } else {
                "洗版升级"
            }
            .to_owned(),
        ),
        _ => None,
    }
}
