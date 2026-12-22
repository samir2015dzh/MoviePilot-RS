//! 逐页调度（Python `app/chain/search/pagination.py`）。
//!
//! 各站点并发、同一站点串行翻页，同时请求数受线程池大小限制。丢弃 [`SitePages`] 即中止全部在途请求。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mp_torrent::transport::BoxFuture;
use tokio::sync::Semaphore;
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;

use crate::error::SearchError;
use crate::ports::StopFlag;

/// 等待请求完成时检查停止标志的间隔。
const STOP_POLL: Duration = Duration::from_millis(200);

/// 从 `page` 起连续 `pages` 页的页号；负数起始页按 0 处理，页数至少为 1。
#[must_use]
pub fn build_search_pages(page: i64, pages: i64) -> Vec<i64> {
    let start = page.max(0);
    (start..start.saturating_add(pages.max(1))).collect()
}

/// 请求一个来源的一页：来源下标、页号。
pub type PageSearch<T> =
    Arc<dyn Fn(usize, i64) -> BoxFuture<'static, Result<Vec<T>, SearchError>> + Send + Sync>;
/// 按本页结果判断来源是否还有下一页。
pub type PageContinue<T> = Box<dyn Fn(usize, &[T]) -> bool + Send + Sync>;

/// 一页的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct SitePage<T> {
    /// 来源下标
    pub source: usize,
    /// 页号
    pub page: i64,
    /// 本页资源
    pub items: Vec<T>,
    /// 是否继续请求下一页
    pub continued: bool,
    /// 请求耗时秒数，不含排队
    pub elapsed: f64,
}

struct Finished<T> {
    result: Result<Vec<T>, SearchError>,
    elapsed: f64,
}

/// 进行中的分页搜索。
pub struct SitePages<T> {
    tasks: JoinSet<Finished<T>>,
    /// 在途任务对应的来源与页序号
    pending: HashMap<Id, (usize, usize)>,
    permits: Arc<Semaphore>,
    labels: Vec<String>,
    pages: Vec<i64>,
    search: PageSearch<T>,
    should_continue: PageContinue<T>,
    stop: StopFlag,
}

impl<T> std::fmt::Debug for SitePages<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SitePages")
            .field("labels", &self.labels)
            .field("pages", &self.pages)
            .finish_non_exhaustive()
    }
}

impl<T: Send + 'static> SitePages<T> {
    /// 提交每个来源的第一页。`labels` 为各来源在日志中的名称，`concurrency` 为 0 时不限制并发。
    ///
    /// 必须在 tokio 运行时内调用。
    #[must_use]
    pub fn start(
        labels: Vec<String>,
        pages: Vec<i64>,
        concurrency: usize,
        search: PageSearch<T>,
        should_continue: PageContinue<T>,
        stop: StopFlag,
    ) -> Self {
        let limit = if concurrency == 0 {
            (labels.len() * pages.len()).max(1)
        } else {
            concurrency.min(Semaphore::MAX_PERMITS)
        };
        let mut this = Self {
            tasks: JoinSet::new(),
            pending: HashMap::new(),
            permits: Arc::new(Semaphore::new(limit)),
            labels,
            pages,
            search,
            should_continue,
            stop,
        };
        if !this.pages.is_empty() {
            for source in 0..this.labels.len() {
                this.submit(source, 0);
            }
        }
        this
    }

    fn submit(&mut self, source: usize, index: usize) {
        let permits = Arc::clone(&self.permits);
        let request = (self.search)(source, self.pages[index]);
        let handle = self.tasks.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let started = Instant::now();
            let result = request.await;
            Finished {
                result,
                elapsed: started.elapsed().as_secs_f64(),
            }
        });
        self.pending.insert(handle.id(), (source, index));
    }

    /// 下一个完成的页；全部完成或服务停止时为 `None`。
    ///
    /// 首页失败结束整次搜索；续页失败按没有更多结果收口，保留该来源已取到的资源。
    ///
    /// # Errors
    ///
    /// 首页失败、搜索被取消或预算状态不可用。返回前已中止并等待全部在途请求。
    pub async fn next(&mut self) -> Result<Option<SitePage<T>>, SearchError> {
        let (id, finished) = loop {
            if self.stop.is_stopped() {
                self.tasks.shutdown().await;
                return Ok(None);
            }
            match tokio::time::timeout(STOP_POLL, self.tasks.join_next_with_id()).await {
                Err(_) => {}
                Ok(None) => return Ok(None),
                Ok(Some(Ok((id, finished)))) => break (id, finished),
                // 请求内部崩溃只算这一页没有结果，不影响其他来源。
                Ok(Some(Err(error))) => {
                    tracing::error!("站点搜索任务异常退出：{error}");
                    let finished = Finished {
                        result: Ok(Vec::new()),
                        elapsed: 0.0,
                    };
                    break (error.id(), finished);
                }
            }
        };
        let (source, index) = self
            .pending
            .remove(&id)
            .ok_or_else(|| SearchError::Task("未登记的分页任务".to_owned()))?;
        let page = self.pages[index];
        let (items, ended) = match finished.result {
            Ok(items) => (items, false),
            Err(SearchError::Page(error)) if index > 0 => {
                tracing::warn!(
                    "站点 {} 第 {} 页请求失败，按没有更多结果结束本批分页：{error}",
                    self.labels[source],
                    page + 1
                );
                (Vec::new(), true)
            }
            Err(error) => {
                self.tasks.shutdown().await;
                return Err(error);
            }
        };
        let continued =
            !ended && (self.should_continue)(source, &items) && index + 1 < self.pages.len();
        if continued {
            self.submit(source, index + 1);
        }
        Ok(Some(SitePage {
            source,
            page,
            items,
            continued,
            elapsed: finished.elapsed,
        }))
    }
}
