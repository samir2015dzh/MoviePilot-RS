//! 搜索链的组成与订阅搜索的预算状态。

use std::sync::{Arc, Mutex, PoisonError};

use jiff::tz::TimeZone;
use mp_classify::execution::PolicySource;
use mp_torrent::helper::{Sleeper, TokioSleeper};

use crate::ports::{
    BudgetDeferral, Clock, MediaRecognizer, NoPluginResources, PluginResources, SearchActivity,
    SearchConfig, SearchProgress, SearchSites, SiteBudget, StopFlag, SystemClock,
};

/// 搜索使用的部署配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchSettings {
    /// 每次搜索请求的页数（`SEARCH_RESOURCE_PAGES`）
    pub resource_pages: i64,
    /// 名称查询上限，0 表示不限（`MAX_SEARCH_NAME_LIMIT`）
    pub max_name_limit: i64,
    /// 命中后继续用其他名称搜索（`SEARCH_MULTIPLE_NAME`）
    pub multiple_name: bool,
    /// 同时请求数，0 表示不限（`conf().threadpool`）
    pub threadpool: usize,
}

impl SearchSettings {
    /// 取自部署配置。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            resource_pages: settings.search_resource_pages,
            max_name_limit: settings.max_search_name_limit,
            multiple_name: settings.search_multiple_name,
            threadpool: usize::try_from(settings.conf().threadpool).unwrap_or(0),
        }
    }
}

/// 读取当前部署配置。
pub type SettingsSource = Arc<dyn Fn() -> SearchSettings + Send + Sync>;

/// [`SearchChain`] 的部件。
#[derive(Clone)]
pub struct SearchDeps {
    /// 站点目录与单页搜索
    pub sites: Arc<dyn SearchSites>,
    /// 媒体识别
    pub recognizer: Arc<dyn MediaRecognizer>,
    /// 系统配置
    pub config: Arc<dyn SearchConfig>,
    /// 分类策略，供规则组按分类名称匹配；`None` 时只比较目录路径
    pub policy: Option<Arc<dyn PolicySource>>,
    /// 插件资源源
    pub plugins: Arc<dyn PluginResources>,
    /// 搜索进度
    pub progress: Arc<dyn SearchProgress>,
    /// 部署配置
    pub settings: SettingsSource,
    /// 换词等待
    pub sleeper: Arc<dyn Sleeper>,
    /// 时钟
    pub clock: Arc<dyn Clock>,
    /// 停止标志
    pub stop: StopFlag,
}

impl SearchDeps {
    /// 必需部件，其余取默认：没有分类策略和插件资源源，使用系统时钟与宿主时区。
    #[must_use]
    pub fn new(
        sites: Arc<dyn SearchSites>,
        recognizer: Arc<dyn MediaRecognizer>,
        config: Arc<dyn SearchConfig>,
        progress: Arc<dyn SearchProgress>,
        settings: SettingsSource,
    ) -> Self {
        Self {
            sites,
            recognizer,
            config,
            policy: None,
            plugins: Arc::new(NoPluginResources),
            progress,
            settings,
            sleeper: Arc::new(TokioSleeper),
            clock: Arc::new(SystemClock(TimeZone::system())),
            stop: StopFlag::default(),
        }
    }
}

/// 一次订阅搜索的站点预算与其间记录的失败、等待。
pub(crate) struct BudgetRun {
    pub(crate) budget: Arc<dyn SiteBudget>,
    failures: Mutex<Vec<String>>,
    deferrals: Mutex<Vec<BudgetDeferral>>,
}

impl BudgetRun {
    pub(crate) fn record_failure(&self, message: String) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message);
    }

    pub(crate) fn record_deferral(&self, deferral: BudgetDeferral) {
        self.deferrals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(deferral);
    }
}

/// 多站点搜索（Python `SearchChain` 的搜索核心）。克隆共享部件与预算状态。
#[derive(Clone)]
pub struct SearchChain {
    pub(crate) deps: SearchDeps,
    pub(crate) budget: Option<Arc<BudgetRun>>,
    pub(crate) activity: Option<Arc<dyn SearchActivity>>,
}

impl std::fmt::Debug for SearchChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchChain")
            .field("budget", &self.budget.is_some())
            .field("activity", &self.activity.is_some())
            .finish_non_exhaustive()
    }
}

impl SearchChain {
    /// 普通搜索：没有站点预算，也不写活动记录。
    #[must_use]
    pub const fn new(deps: SearchDeps) -> Self {
        Self {
            deps,
            budget: None,
            activity: None,
        }
    }

    /// 订阅搜索：每次站点请求先认领预算。
    #[must_use]
    pub fn with_budget(mut self, budget: Arc<dyn SiteBudget>) -> Self {
        self.budget = Some(Arc::new(BudgetRun {
            budget,
            failures: Mutex::default(),
            deferrals: Mutex::default(),
        }));
        self
    }

    /// 搜索依赖。
    #[must_use]
    pub const fn deps(&self) -> &SearchDeps {
        &self.deps
    }

    /// 写入订阅活动记录。
    #[must_use]
    pub fn with_activity(mut self, activity: Arc<dyn SearchActivity>) -> Self {
        self.activity = Some(activity);
        self
    }

    /// 取出本轮的站点失败；已有搜索结果或任一站点成功时为空。
    #[must_use]
    pub fn take_budget_failures(&self, has_results: bool) -> Vec<String> {
        let Some(run) = &self.budget else {
            return Vec::new();
        };
        let failures =
            std::mem::take(&mut *run.failures.lock().unwrap_or_else(PoisonError::into_inner));
        if has_results || run.budget.has_successful_site() {
            Vec::new()
        } else {
            failures
        }
    }

    /// 取出本轮因预算推迟的站点。
    #[must_use]
    pub fn take_budget_deferrals(&self) -> Vec<BudgetDeferral> {
        self.budget.as_ref().map_or_else(Vec::new, |run| {
            std::mem::take(&mut *run.deferrals.lock().unwrap_or_else(PoisonError::into_inner))
        })
    }
}

/// 在搜索结束、出错或被丢弃时结束进度。
pub(crate) struct ProgressGuard(Arc<dyn SearchProgress>);

impl ProgressGuard {
    pub(crate) fn start(progress: &Arc<dyn SearchProgress>) -> Self {
        progress.start();
        Self(Arc::clone(progress))
    }

    pub(crate) fn update(&self, value: f64, text: &str) {
        self.0.update(value, text);
    }
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}
