//! 详情页按需查找 TMDB 关系的进程内协调（Python `app/application/server/lookup.py`）。
//!
//! 顺序：共享关系 → 本地结论记录 → 合并到同条目的在途查找或启动新的后台匹配。后台查找不随请求断开而取消，
//! 只在停机时取消；状态只在本进程内有效。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};

use super::tasks::BackgroundTasks;
use super::{BoxFuture, MappingKind, MediaMapping, MediaMappingPort, MediaMappingQuery};

/// 本地结论的有效期，与共享客户端的未命中缓存一致。
pub const RECORD_TTL: Duration = Duration::from_mins(10);
/// 本地结论的条数上限。
pub const RECORD_LIMIT: usize = 1024;
/// 同时执行的后台查找条目上限；请求已断开但仍在运行的也计入。
pub const MATCH_LIMIT: usize = 4;
/// 单次后台查找的总时限；超时按失败处理。
pub const MATCH_TIMEOUT: Duration = Duration::from_mins(3);

/// 共享关系未命中时执行的匹配。
pub type MappingMatcher = Arc<
    dyn Fn(MediaMappingQuery) -> BoxFuture<'static, Result<Option<MediaMapping>, String>>
        + Send
        + Sync,
>;

/// 本次查找没有结论的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LookupError {
    /// 同时查找的条目已达上限
    #[error("同时查找的条目已达上限")]
    Busy,
    /// 后台任务无法创建或已被停机取消
    #[error("后台查找不可用")]
    Unavailable,
    /// 后台查找超时或出错
    #[error("后台查找失败")]
    Failed,
}

/// 后台查找的终态。
#[derive(Debug, Clone)]
enum Outcome {
    Concluded(Option<MediaMapping>),
    Failed,
}

/// 在途查找；发送端丢弃（任务被取消）时等待方得到 [`LookupError::Unavailable`]。
type Flight = watch::Receiver<Option<Outcome>>;

#[derive(Debug, Default)]
struct State {
    records: IndexMap<String, (Instant, Option<MediaMapping>)>,
    flights: HashMap<String, Flight>,
}

/// 任务结束或被取消时移出在途表；有结论时先写记录，等待方与后来的请求看到同一结论。
struct Settle {
    state: Arc<Mutex<State>>,
    key: String,
    outcome: Option<Outcome>,
}

impl Drop for Settle {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.flights.remove(&self.key);
        if let Some(Outcome::Concluded(mapping)) = self.outcome.take() {
            let key = std::mem::take(&mut self.key);
            state.records.shift_remove(&key);
            state
                .records
                .insert(key, (Instant::now() + RECORD_TTL, mapping));
            while state.records.len() > RECORD_LIMIT {
                state.records.shift_remove_index(0);
            }
        }
    }
}

/// 详情页查找协调：同一条目同一时间只匹配一次。
#[derive(Clone)]
pub struct MediaMappingLookup {
    port: Option<Arc<dyn MediaMappingPort>>,
    matcher: MappingMatcher,
    tasks: BackgroundTasks,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for MediaMappingLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaMappingLookup")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// 日志用的条目描述，如 `douban:123（电视剧 第2季）`。
fn describe(query: &MediaMappingQuery) -> String {
    let kind = if query.kind() == Some(MappingKind::Movie) {
        "电影"
    } else {
        "电视剧"
    };
    let season = query
        .season()
        .map_or_else(String::new, |season| format!(" 第{season}季"));
    format!(
        "{}:{}（{kind}{season}）",
        query.media_source(),
        query.media_id()
    )
}

impl MediaMappingLookup {
    /// 由共享关系端口、匹配实现与后台任务登记构造。
    #[must_use]
    pub fn new(
        port: Option<Arc<dyn MediaMappingPort>>,
        matcher: MappingMatcher,
        tasks: BackgroundTasks,
    ) -> Self {
        Self {
            port,
            matcher,
            tasks,
            state: Arc::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 查找条目的 TMDB 关系；查找完成但没有找到时为 `Ok(None)`。
    ///
    /// # Errors
    ///
    /// 同时查找已满、查找失败或后台任务不可用，见 [`LookupError`]；都不写入本地记录。
    pub async fn lookup(
        &self,
        query: &MediaMappingQuery,
    ) -> Result<Option<MediaMapping>, LookupError> {
        if let Some(port) = &self.port
            && let Some(shared) = port.query(query).await
        {
            return Ok(Some(shared));
        }
        let key = query.cache_key();
        let mut flight = {
            let mut state = self.state();
            if let Some(index) = state.records.get_index_of(&key)
                && state.records[index].0 > Instant::now()
            {
                let last = state.records.len() - 1;
                state.records.move_index(index, last);
                return Ok(state.records[last].1.clone());
            }
            if let Some(flight) = state.flights.get(&key) {
                flight.clone()
            } else {
                if state.flights.len() >= MATCH_LIMIT {
                    tracing::info!(
                        "详情页查找 TMDB 链接：{} → 同时查找已达 {MATCH_LIMIT} 个，拒绝",
                        describe(query)
                    );
                    return Err(LookupError::Busy);
                }
                let (sender, receiver) = watch::channel(None);
                state.flights.insert(key.clone(), receiver.clone());
                drop(state);
                self.start(key, query.clone(), sender)?;
                receiver
            }
        };
        let outcome = flight
            .wait_for(Option::is_some)
            .await
            .map_err(|_| LookupError::Unavailable)?
            .clone();
        match outcome {
            Some(Outcome::Concluded(mapping)) => Ok(mapping),
            Some(Outcome::Failed) => Err(LookupError::Failed),
            None => Err(LookupError::Unavailable),
        }
    }

    fn start(
        &self,
        key: String,
        query: MediaMappingQuery,
        sender: watch::Sender<Option<Outcome>>,
    ) -> Result<(), LookupError> {
        // 收口对象在任务外创建：任务在首次调度前被取消时也会移出在途表。
        let mut settle = Settle {
            state: Arc::clone(&self.state),
            key,
            outcome: None,
        };
        let matcher = Arc::clone(&self.matcher);
        let spawned = self.tasks.spawn(async move {
            let outcome = run(&matcher, query).await;
            settle.outcome = Some(outcome.clone());
            drop(settle);
            let _ = sender.send(Some(outcome));
        });
        if spawned {
            Ok(())
        } else {
            Err(LookupError::Unavailable)
        }
    }
}

/// 在总时限内执行匹配并记录结论。
async fn run(matcher: &MappingMatcher, query: MediaMappingQuery) -> Outcome {
    let label = describe(&query);
    let result = match timeout(MATCH_TIMEOUT, matcher(query)).await {
        Err(_) => {
            tracing::warn!(
                "详情页查找 TMDB 链接：{label} → 超时（{} 秒）",
                MATCH_TIMEOUT.as_secs()
            );
            return Outcome::Failed;
        }
        Ok(Err(error)) => {
            tracing::error!("详情页查找 TMDB 链接：{label} → 失败：{error}");
            return Outcome::Failed;
        }
        Ok(Ok(result)) => result,
    };
    match &result {
        None => tracing::info!("详情页查找 TMDB 链接：{label} → 未找到"),
        Some(mapping) => {
            let season = mapping
                .tmdb_season()
                .map_or_else(String::new, |season| format!(" 第{season}季"));
            tracing::info!(
                "详情页查找 TMDB 链接：{label} → 找到 TMDB {}/{}{season}",
                mapping.tmdb_kind().as_str(),
                mapping.tmdb_id()
            );
        }
    }
    Outcome::Concluded(result)
}
