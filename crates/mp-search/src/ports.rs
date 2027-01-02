//! 搜索依赖的端口：站点、媒体识别、配置、进度、站点预算（由 `mp-subscribe-queue` 实现），以及由后续工单实现的
//! 活动记录和插件资源源。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_download::submission::TorrentInfo;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_runtime::progress::ProgressHelper;
use mp_site_access::{SearchOutcome, SearchReport, SiteAccess};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::rules::RuleRejection;

/// 站点目录与单页搜索；单个站点的失败体现在 [`SearchReport`] 里，不影响其他站点。
pub trait SearchSites: Send + Sync {
    /// 全部可用站点的索引配置。
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, String>>;

    /// 请求一页站点资源。
    fn search<'a>(
        &'a self,
        site: &'a Value,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, SearchReport>;

    /// 单页容量；`None` 表示搜索入口不支持可靠翻页。
    fn page_size(&self, site: &Value, keyword: &str) -> Option<i64>;

    /// 站点远端冷却的剩余秒数。
    fn cooldown(&self, site: &Value) -> f64;

    /// 由检查点保存的公开字段重建候选（`restore_search_torrent(allow_missing=True)`）；站点已不可用时为 `None`。
    ///
    /// 需要临时票据的资源没有下载地址，提交前须重取原页。
    fn restore(&self, site: &Value, record: &Map<String, Value>) -> Option<TorrentInfo> {
        let _ = site;
        Some(TorrentInfo::from_dict(record))
    }
}

impl SearchSites for SiteAccess {
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move { self.sites()?.indexers().await.map_err(|e| e.to_string()) })
    }

    fn search<'a>(
        &'a self,
        site: &'a Value,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, SearchReport> {
        Box::pin(self.search_torrents(site, Some(keyword), mtype, None, page))
    }

    fn page_size(&self, site: &Value, keyword: &str) -> Option<i64> {
        self.search_page_size(site, Some(keyword))
    }

    fn cooldown(&self, site: &Value) -> f64 {
        self.site_cooldown(site)
    }

    fn restore(&self, site: &Value, record: &Map<String, Value>) -> Option<TorrentInfo> {
        self.restore_search_torrent(site, record, true)
            .map(|torrent| TorrentInfo::from_dict(&torrent))
    }
}

/// 媒体识别与详情补全（Python `MediaChain`）。
pub trait MediaRecognizer: Send + Sync {
    /// 解析标题用的识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;

    /// `recognize_media(mtype=…, media_source=…, media_id=…)`。
    fn recognize_media(
        &self,
        mtype: Option<MediaType>,
        identity: Option<(String, String)>,
    ) -> BoxFuture<'_, Result<Option<MediaInfo>, String>>;

    /// `supplement_media_info(mediainfo)`；`None` 表示沿用原信息。
    fn supplement<'a>(
        &'a self,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;

    /// `recognize_by_meta(meta, obtain_images=False)`：同名消歧时按名称再识别一次。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;
}

/// 一个站点的累计上传量。
#[derive(Debug, Clone, PartialEq)]
pub struct SiteUpload {
    /// 站点名称
    pub name: Option<String>,
    /// 上传量（字节）
    pub upload: Option<f64>,
}

/// 搜索读取的系统配置。
pub trait SearchConfig: Send + Sync {
    /// 一项系统配置；不存在时为 `null`。
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Value, String>>;

    /// 各站点最近一次用户数据中的上传量，参与资源排序。
    fn site_uploads(&self) -> BoxFuture<'_, Result<Vec<SiteUpload>, String>>;
}

/// 从数据库读取配置。
#[derive(Debug, Clone)]
pub struct PgSearchConfig(pub PgPool);

impl SearchConfig for PgSearchConfig {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let text: Option<Option<String>> = sqlx::query_scalar(
                "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
            )
            .bind(key)
            .fetch_optional(&self.0)
            .await
            .map_err(|e| e.to_string())?;
            Ok(text
                .flatten()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default())
        })
    }

    fn site_uploads(&self) -> BoxFuture<'_, Result<Vec<SiteUpload>, String>> {
        Box::pin(async move {
            let mut conn = self.0.acquire().await.map_err(|e| e.to_string())?;
            let rows = mp_site::repository::userdata_latest(&mut conn, None)
                .await
                .map_err(|e| e.to_string())?;
            Ok(rows
                .into_iter()
                .map(|row| SiteUpload {
                    name: row.name,
                    upload: row.upload,
                })
                .collect())
        })
    }
}

/// 搜索进度（Python `ProgressHelper(ProgressKey.Search)`）。
pub trait SearchProgress: Send + Sync {
    /// 开始一轮进度。
    fn start(&self);
    /// 更新进度值与文案。
    fn update(&self, value: f64, text: &str);
    /// 结束本轮进度。
    fn end(&self);
}

impl SearchProgress for ProgressHelper {
    fn start(&self) {
        Self::start(self);
    }

    fn update(&self, value: f64, text: &str) {
        Self::update(self, Some(value), Some(text), None);
    }

    fn end(&self) {
        Self::end(self, "", None, Some(100.0));
    }
}

/// 插件提供的资源源；插件系统接入前没有来源。
pub trait PluginResources: Send + Sync {
    /// 搜索插件资源源；自行处理失败。
    fn search<'a>(
        &'a self,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, Vec<TorrentInfo>>;
}

/// 没有插件资源源。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPluginResources;

impl PluginResources for NoPluginResources {
    fn search<'a>(
        &'a self,
        _keyword: &'a str,
        _mtype: Option<MediaType>,
        _page: i64,
    ) -> BoxFuture<'a, Vec<TorrentInfo>> {
        Box::pin(async { Vec::new() })
    }
}

/// 一次站点请求的观察事实（Python `SiteSearchObservation`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// 是否实际请求了站点
    pub attempted: bool,
    /// 结论
    pub outcome: SearchOutcome,
    /// 失败或推迟的原因
    pub error: Option<String>,
    /// 过滤前的种子数量；没有请求时为 `None`
    pub raw_count: Option<usize>,
    /// 站点是否明确报告仍有下一页；`None` 表示未知
    pub has_more: Option<bool>,
}

impl Observation {
    /// 没有发出请求。
    #[must_use]
    pub const fn skipped(error: Option<String>) -> Self {
        Self {
            attempted: false,
            outcome: SearchOutcome::Skipped,
            error,
            raw_count: None,
            has_more: None,
        }
    }

    /// 把搜索结果拆成资源与观察事实。
    #[must_use]
    pub fn split(report: SearchReport) -> (Vec<TorrentInfo>, Self) {
        (
            report.torrents.iter().map(TorrentInfo::from_dict).collect(),
            Self {
                attempted: report.attempted,
                outcome: report.outcome,
                error: report.error,
                raw_count: report.raw_count,
                has_more: report.has_more,
            },
        )
    }
}

/// 站点预算的等待原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// 其他订阅正在用该站
    Busy,
    /// 两次请求之间的间隔
    Cooldown,
    /// 站点设置的访问次数已用完
    RateLimit,
    /// 站点最近搜索出错，暂停访问中
    Failing,
}

impl WaitReason {
    /// Python 取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Cooldown => "cooldown",
            Self::RateLimit => "rate_limit",
            Self::Failing => "failing",
        }
    }
}

/// 站点暂时不可用（Python `SubscriptionSiteBudgetUnavailable`），记为等待而不是失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetUnavailable {
    /// 站点
    pub site_id: i64,
    /// 最早可再次尝试的时间文本
    pub retry_at: String,
    /// 等待原因
    pub wait_reason: Option<WaitReason>,
    /// 连续失败次数
    pub consecutive_failures: i64,
    /// 最近一次失败的原因
    pub last_error: Option<String>,
}

impl std::fmt::Display for BudgetUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.wait_reason {
            Some(WaitReason::Busy) => f.write_str("站点正在被其他订阅搜索"),
            Some(WaitReason::RateLimit) => f.write_str("站点设置的访问次数已用完"),
            Some(WaitReason::Failing) => match self.last_error.as_deref() {
                Some(error) if !error.is_empty() => write!(f, "站点最近搜索出错：{error}"),
                _ => f.write_str("站点最近搜索出错"),
            },
            Some(WaitReason::Cooldown) | None => f.write_str("两次搜索之间需要间隔一会儿"),
        }
    }
}

/// 认领站点预算没有成功的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// 站点暂时不可用
    Unavailable(BudgetUnavailable),
    /// 订阅搜索已取消或服务正在停止；结束整次搜索
    Cancelled,
    /// 预算状态无法读写；结束整次搜索
    Failed(String),
}

/// 站点预算的认领结果（Python `SiteBudgetClaim`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetClaim {
    /// 站点
    pub site_id: i64,
    /// 本次认领后最早可再次请求的时间文本
    pub retry_at: String,
    /// 认领时的连续失败次数
    pub consecutive_failures: i64,
    /// 租约令牌
    pub lease_token: Option<String>,
}

/// 一次站点预算冲突（Python `SubscriptionSiteBudgetDeferral`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetDeferral {
    /// 站点
    pub site_id: i64,
    /// 最早可再次尝试的时间文本
    pub retry_at: String,
    /// 等待原因
    pub wait_reason: Option<WaitReason>,
}

/// 订阅搜索的站点预算（由 `mp-subscribe-queue` 实现）；普通搜索不带预算。
pub trait SiteBudget: Send + Sync {
    /// 恢复搜索时仍待查询的站点；首次搜索为 `None`。
    fn pending_site_ids(&self) -> Option<Vec<i64>>;

    /// 认领站点的唯一在途租约；`minimum_interval` 为两次请求的最小间隔秒数，`0` 不加额外间隔。
    fn acquire(
        &self,
        site_id: i64,
        minimum_interval: f64,
    ) -> BoxFuture<'_, Result<BudgetClaim, AcquireError>>;

    /// 记录一次请求及其返回的候选数。
    fn record_request(&self, site_id: i64, candidates: usize);

    /// 记录一个正常完成真实请求的站点。
    fn record_success(&self, site_id: i64);

    /// 本轮是否至少有一个站点正常完成真实请求。
    fn has_successful_site(&self) -> bool;

    /// 释放租约；`deferral_seconds` 为本地流控拒绝后的剩余等待秒数。返回租约是否仍匹配并已释放。
    fn finish<'a>(
        &'a self,
        claim: &'a BudgetClaim,
        observation: &'a Observation,
        deferral_seconds: f64,
    ) -> BoxFuture<'a, Result<bool, String>>;

    /// 记录未能正常收口的租约。
    fn record_release_failure(&self);

    /// 请求途中搜索被取消：不等待地归还租约，不记为站点失败。
    fn abandon(&self, claim: BudgetClaim);
}

/// 一次站点请求的活动记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteActivity {
    /// 站点
    pub site_id: i64,
    /// 站点名称
    pub name: String,
    /// 本次返回的候选数
    pub candidates: usize,
    /// 状态：请求结论、`received`、`waiting` 或 `failed`
    pub status: String,
    /// 是否实际请求了站点；`None` 按状态推断
    pub attempted: Option<bool>,
}

/// 订阅活动记录，由 `mp-subscribe-queue` 的 `RoundActivity` 实现。
pub trait SearchActivity: Send + Sync {
    /// 本轮实际计划过的站点。
    fn plan_sites(&self, site_ids: &[i64]);
    /// 已发现的候选数。
    fn discovered(&self) -> i64;
    /// 改写已发现的候选数。
    fn set_discovered(&self, count: i64);
    /// 累计插件等额外来源返回的候选数。
    fn discover(&self, candidates: usize);
    /// 累计一次站点请求。
    fn site(&self, activity: SiteActivity);
    /// 记录一条资源的处理结论（`related` 或 `rejected`）与原因。
    fn resource(&self, torrent: &TorrentInfo, decision: &str, reason: Option<&str>);
    /// 记录一条资源没通过优先级规则，以及规则组逐档的结论。
    fn rejected_by_rules(&self, torrent: &TorrentInfo, rejection: &RuleRejection);
}

/// 当前时刻。
pub trait Clock: Send + Sync {
    /// 当前时刻。
    fn now(&self) -> Timestamp;
    /// 宿主本地时区。
    fn tz(&self) -> TimeZone;
}

/// 系统时钟与指定的本地时区。
#[derive(Debug, Clone)]
pub struct SystemClock(pub TimeZone);

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn tz(&self) -> TimeZone {
        self.0.clone()
    }
}

/// 进程停止标志。
#[derive(Debug, Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    /// 通知停止。
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// 是否已停止。
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}
