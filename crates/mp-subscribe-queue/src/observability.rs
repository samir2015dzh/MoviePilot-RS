//! 搜索与匹配轮次的日志、进度文案与任务收口（Python `app/application/subscription/observability.py`）。
//!
//! 主日志每轮只有开始与结束两条汇总，单个订阅的过程写入它自己的日志
//! （[`mp_subscribe::scope::subscription_log_scope`]）。轮次由 #82 的消费者与 RSS 匹配驱动，耗时由调用方给出。

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::budget::BudgetMetrics;
use crate::error::QueueResult;
use crate::model::{BatchSnapshot, TaskOutcome};
use crate::queue::SearchQueue;

fn search_source_name(source: &str) -> &'static str {
    match source {
        "manual" => "手动订阅搜索",
        "targeted" => "指定订阅搜索",
        "new" => "新订阅自动搜索",
        "fallback" => "订阅定时检查",
        "resume" => "等待中的订阅搜索",
        _ => "订阅搜索",
    }
}

fn search_state_name(state: &str) -> &'static str {
    match state {
        "completed" => "已完成",
        "failed" => "部分订阅没有完成",
        "cancelled" => "已停止",
        "skipped" => "部分订阅这次未搜索",
        "queued" | "stopped" => "部分订阅稍后继续",
        "running" => "仍在处理中",
        "cancelling" => "正在停止",
        _ => "已结束",
    }
}

fn match_state_name(state: &str) -> &'static str {
    match state {
        "completed" => "检查完成",
        "failed" => "部分订阅没有完成",
        "cancelled" => "已停止",
        "skipped" => "部分订阅这次未检查",
        "stopped" => "已停止，部分订阅这次未检查",
        _ => "已结束",
    }
}

/// 批次聚合状态对应的进度文案。
#[must_use]
pub fn batch_progress_text(batch: Option<&BatchSnapshot>) -> &'static str {
    let Some(batch) = batch else {
        return "搜索已安排";
    };
    match batch.state.as_str() {
        "failed" => "搜索结束，部分订阅没有完成",
        "cancelled" => "搜索已停止",
        "queued" | "running" | "cancelling" => "搜索已安排，系统正在依次处理",
        state if state == "skipped" || batch.skipped_count != 0 => "搜索结束，部分订阅这次未搜索",
        _ => "搜索完成",
    }
}

/// 不经队列的搜索结束时的文案；计数由调用方给出。
#[must_use]
pub const fn inline_search_text(total: usize, finished: usize) -> &'static str {
    if finished == total {
        "搜索完成"
    } else {
        "搜索结束，部分订阅这次没有完成"
    }
}

/// 批次内已到终态的任务数；批次读不到时使用本轮实际完成数。
#[must_use]
pub fn batch_finished_count(batch: Option<&BatchSnapshot>, fallback: i64) -> i64 {
    batch.map_or(fallback, |batch| {
        batch.finished_count + batch.failed_count + batch.cancelled_count + batch.skipped_count
    })
}

/// 一个任务在本轮的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundOutcome {
    /// 正常完成
    Completed,
    /// 本轮无需执行
    Skipped,
    /// 失败
    Failed,
    /// 已取消
    Cancelled,
    /// 退回队列
    Requeued,
}

/// 搜索返回时遇到的停止条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// 超过协作执行时限
    Expired,
    /// 正在停机
    SystemStopped,
    /// 用户取消
    CancelRequested,
}

impl StopCause {
    /// 停机优先于取消，两者都没有时才看时限。
    #[must_use]
    pub const fn decide(
        expired: bool,
        system_stopped: bool,
        cancel_requested: bool,
    ) -> Option<Self> {
        if system_stopped {
            Some(Self::SystemStopped)
        } else if cancel_requested {
            Some(Self::CancelRequested)
        } else if expired {
            Some(Self::Expired)
        } else {
            None
        }
    }

    /// 汇总与日志使用的原因标识。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "ttl_timeout",
            Self::SystemStopped => "system_stop",
            Self::CancelRequested => "cancelled",
        }
    }
}

/// 下载提交的进展：分页搜索要扫描完才算提交成立。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DownloadProgress {
    /// 已开始提交下载
    pub started: bool,
    /// 以分页方式推进
    pub incremental: bool,
    /// 候选已扫描完
    pub scan_finished: bool,
}

impl DownloadProgress {
    const fn committed(self) -> bool {
        self.started && (!self.incremental || self.scan_finished)
    }
}

/// 正常返回、等待收口的搜索任务。
#[derive(Debug, Clone, Copy)]
pub struct ReturnedTask<'a> {
    /// 任务
    pub task_id: &'a str,
    /// 任务租约令牌
    pub lease_token: &'a str,
    /// 下载提交的进展
    pub download: DownloadProgress,
    /// 停止条件，见 [`StopCause::decide`]
    pub stop: Option<StopCause>,
    /// 正常结束的补充说明
    pub result_message: Option<&'a str>,
}

/// 按时限、停机与取消收口正常返回的搜索任务（Python `finish_returned_search_task`）。
///
/// 下载已提交的一律算完成；否则超时算失败，停机退回队列，取消收口为已取消。结果为 `Completed` 时订阅算作
/// 本轮已处理。
///
/// # Errors
///
/// 队列写入失败。
pub async fn finish_returned_task(
    queue: &SearchQueue,
    task: &ReturnedTask<'_>,
) -> QueueResult<RoundOutcome> {
    let finish =
        |outcome, message| queue.finish_task(task.task_id, task.lease_token, outcome, message);
    let release = |cancelled| queue.release_task(task.task_id, task.lease_token, cancelled);
    let message = match (task.stop, task.download.committed()) {
        (None, _) => task.result_message,
        (Some(StopCause::Expired), true) => Some("下载已经提交，虽然搜索用时较长，结果仍然有效"),
        (Some(StopCause::SystemStopped), true) => Some("下载已经提交，系统停止后仍保留这次结果"),
        (Some(StopCause::CancelRequested), true) => Some("下载已经提交，无法撤回，已保留这次结果"),
        (Some(StopCause::Expired), false) => {
            finish(
                TaskOutcome::Failed,
                Some("这次搜索用时过长，已停止，可稍后重试"),
            )
            .await?;
            return Ok(RoundOutcome::Failed);
        }
        (Some(StopCause::SystemStopped), false) => {
            release(false).await?;
            return Ok(RoundOutcome::Requeued);
        }
        (Some(StopCause::CancelRequested), false) => {
            release(true).await?;
            return Ok(RoundOutcome::Cancelled);
        }
    };
    finish(TaskOutcome::Completed, message).await?;
    Ok(RoundOutcome::Completed)
}

/// 一次匹配批次的结果汇总（Python `MatchExecutionSummary`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MatchSummary {
    /// 计划检查的订阅数
    pub total: usize,
    /// 候选资源数
    pub candidate_count: usize,
    /// 涉及的站点数
    pub site_count: usize,
    /// 完成的订阅数
    pub completed: usize,
    /// 跳过的订阅数
    pub skipped: usize,
    /// 失败的订阅数
    pub failed: usize,
    /// 因同一订阅正在处理而跳过的次数
    pub admission_conflicts: usize,
    /// 取消的订阅数
    pub cancelled: usize,
    /// 超过执行时限的次数
    pub ttl_timeouts: usize,
    /// 释放执行权失败的次数
    pub release_failures: usize,
}

impl MatchSummary {
    /// 按站点分组的候选数初始化。
    #[must_use]
    pub fn from_candidates(per_site: impl IntoIterator<Item = usize>) -> Self {
        let mut summary = Self::default();
        for candidates in per_site {
            summary.candidate_count += candidates;
            summary.site_count += 1;
        }
        summary
    }

    /// 已收口的订阅数。
    #[must_use]
    pub const fn finished(&self) -> usize {
        self.completed + self.skipped + self.failed
    }

    /// 归入一个订阅的结果；`reason` 为 `admission_conflict`、`cancelled` 或 `ttl_timeout` 时另行计数。
    pub fn record(&mut self, outcome: Option<RoundOutcome>, reason: Option<&str>) {
        match outcome {
            Some(RoundOutcome::Completed) => self.completed += 1,
            Some(RoundOutcome::Skipped) => self.skipped += 1,
            _ => self.failed += 1,
        }
        match reason {
            Some("admission_conflict") => self.admission_conflicts += 1,
            Some("cancelled") => self.cancelled += 1,
            Some("ttl_timeout") => self.ttl_timeouts += 1,
            _ => {}
        }
    }

    /// 轮次状态。
    #[must_use]
    pub const fn state(&self) -> &'static str {
        if self.finished() < self.total {
            "stopped"
        } else if self.failed != 0 {
            "failed"
        } else if self.skipped != 0 {
            "skipped"
        } else {
            "completed"
        }
    }

    /// 开始日志。
    #[must_use]
    pub fn start_log(&self) -> String {
        format!(
            "开始检查订阅资源，共 {} 个订阅、{} 个资源，来自 {} 个站点。",
            self.total, self.candidate_count, self.site_count
        )
    }

    /// 结束日志。
    #[must_use]
    pub fn finish_log(&self, elapsed: Duration) -> String {
        let mut message = format!(
            "订阅资源检查结束：{}。本次检查 {}/{} 个订阅，完成 {} 个，这次未检查 {} 个，失败 {} 个；\
             共检查 {} 个资源，来自 {} 个站点，用时 {:.1} 秒。",
            match_state_name(self.state()),
            self.finished(),
            self.total,
            self.completed,
            self.skipped,
            self.failed,
            self.candidate_count,
            self.site_count,
            elapsed.as_secs_f64(),
        );
        for (count, prefix, suffix) in [
            (
                self.admission_conflicts,
                "其中",
                "个订阅正在处理中，本次没有重复检查。",
            ),
            (self.cancelled, "另有", "个订阅已停止。"),
            (self.ttl_timeouts, "另有", "个订阅检查时间过长，已停止。"),
            (
                self.release_failures,
                "另有",
                "个订阅的搜索状态没有正常恢复，系统稍后会继续检查。",
            ),
        ] {
            if count != 0 {
                let _ = write!(message, "{prefix} {count} {suffix}");
            }
        }
        message
    }

    /// 供进度消费者读取的计数。
    #[must_use]
    pub fn as_data(&self, current: Option<i64>) -> Map<String, Value> {
        let mut data: Map<String, Value> = [
            ("total", self.total),
            ("finished", self.finished()),
            ("completed", self.completed),
            ("skipped", self.skipped),
            ("failed", self.failed),
        ]
        .into_iter()
        .map(|(name, count)| (name.to_owned(), count.into()))
        .collect();
        if let Some(current) = current {
            data.insert("current".into(), current.into());
        }
        data
    }
}

/// 一次搜索消费轮次的汇总（Python `SearchExecutionSummary`）。
#[derive(Debug, Clone, Default)]
pub struct SearchSummary {
    /// 触发入口
    pub source: String,
    /// 请求涉及的订阅数
    pub requested: usize,
    /// 与已有任务合并的请求数
    pub coalesced: usize,
    /// 完成的订阅数
    pub completed: usize,
    /// 跳过的订阅数
    pub skipped: usize,
    /// 失败的订阅数
    pub failed: usize,
    /// 取消的订阅数
    pub cancelled: usize,
    /// 退回队列的任务数
    pub requeued: usize,
    /// 因同一订阅正在处理而跳过的次数
    pub admission_conflicts: usize,
    /// 超过执行时限的次数
    pub ttl_timeouts: usize,
    /// 释放执行权失败的次数
    pub release_failures: usize,
    /// 已有消费者在运行、本轮没有取得消费权的次数
    pub consumer_conflicts: usize,
    /// 本轮因停机提前结束
    pub stopped: bool,
    /// 本轮整体失败
    pub round_failed: bool,
    /// 本轮共用的站点统计
    pub site_metrics: Arc<BudgetMetrics>,
}

impl SearchSummary {
    /// 一轮新的搜索。
    #[must_use]
    pub fn new(source: &str, requested: usize) -> Self {
        Self {
            source: source.to_owned(),
            requested,
            ..Self::default()
        }
    }

    /// 本轮取得并收口或退回的任务数。
    #[must_use]
    pub const fn processed(&self) -> usize {
        self.completed + self.skipped + self.failed + self.cancelled + self.requeued
    }

    /// 归入一个任务的结果；`reason` 为 `admission_conflict` 或 `ttl_timeout` 时另行计数。
    pub fn record(&mut self, outcome: RoundOutcome, reason: Option<&str>) {
        match outcome {
            RoundOutcome::Completed => self.completed += 1,
            RoundOutcome::Skipped => self.skipped += 1,
            RoundOutcome::Failed => self.failed += 1,
            RoundOutcome::Cancelled => self.cancelled += 1,
            RoundOutcome::Requeued => self.requeued += 1,
        }
        match reason {
            Some("admission_conflict") => self.admission_conflicts += 1,
            Some("ttl_timeout") => self.ttl_timeouts += 1,
            _ => {}
        }
    }

    /// 开始日志。
    #[must_use]
    pub fn start_log(&self) -> String {
        let name = search_source_name(&self.source);
        let mut message = format!("开始{name}，共 {} 个订阅", self.requested);
        if self.coalesced != 0 {
            let _ = write!(message, "，其中 {} 个已经在处理中", self.coalesced);
        }
        message.push('。');
        message
    }

    fn state<'a>(&self, batch: Option<&'a BatchSnapshot>) -> &'a str {
        if self.round_failed {
            "failed"
        } else if let Some(batch) = batch {
            &batch.state
        } else if self.consumer_conflicts != 0 {
            "skipped"
        } else if self.requeued != 0 || self.stopped {
            "stopped"
        } else if self.failed != 0 {
            "failed"
        } else if self.cancelled != 0 {
            "cancelled"
        } else if self.skipped != 0 {
            "skipped"
        } else {
            "completed"
        }
    }

    /// 结束日志；给出批次时以批次的聚合状态为准。
    #[must_use]
    pub fn finish_log(&self, batch: Option<&BatchSnapshot>, elapsed: Duration) -> String {
        let sites = self.site_metrics.snapshot();
        let mut message = format!(
            "{}结束：{}。本次处理 {}/{} 个，完成 {} 个，这次未搜索 {} 个，失败 {} 个，稍后继续 {} 个，\
             已停止 {} 个；访问 {} 个站点，发出 {} 次请求，找到 {} 个资源，用时 {:.1} 秒。",
            search_source_name(&self.source),
            search_state_name(self.state(batch)),
            self.processed(),
            self.requested,
            self.completed,
            self.skipped,
            self.failed,
            self.requeued,
            self.cancelled,
            sites.site_count,
            sites.request_count,
            sites.candidate_count,
            elapsed.as_secs_f64(),
        );
        let unfinished = self.release_failures + sites.release_failure_count;
        if unfinished != 0 {
            let _ = write!(
                message,
                "另有 {unfinished} 个搜索状态没有正常恢复，系统稍后会继续处理。"
            );
        }
        message
    }
}
