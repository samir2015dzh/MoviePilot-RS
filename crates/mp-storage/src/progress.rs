//! 传输进度（Python `app/modules/filemanager/storages/__init__.py` 的 `transfer_process`）与整理停止请求
//! （Python `app/runtime/stop.py` 的 `ProcessStopState` 中与整理相关的部分）。

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use md5::{Digest, Md5};
use mp_runtime::progress::{ProgressHelper, ProgressStore};
use tracing::debug;

/// 进度百分比：整数原样显示，浮点保留两位小数（Python 区分 `int` 与 `float`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Percent {
    /// 整数。
    Int(i64),
    /// 浮点。
    Float(f64),
}

/// Python `round(value, 2)`（按精确二进制值四舍六入五成双）。
#[must_use]
pub fn round2(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.2}").parse().unwrap_or(value)
}

/// 一次传输的进度回调（Python `transfer_process` 返回的 `update_progress`）。
#[derive(Debug, Clone)]
pub struct TransferProgress {
    helper: ProgressHelper,
    path: String,
}

/// 进度键：`md5(path)`（路径按 UTF-8 编码；非 UTF-8 字节按原样参与摘要）。
#[must_use]
pub fn progress_key(path: &OsStr) -> String {
    let digest = Md5::digest(path.as_encoded_bytes());
    digest.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// 启动进度展示（`ProgressHelper(md5(path)).start()`）并返回更新回调。
#[must_use]
pub fn transfer_process(store: &ProgressStore, path: &OsStr) -> TransferProgress {
    let helper = store.helper(progress_key(path));
    helper.start();
    let path = path.to_string_lossy().into_owned();
    debug!("{path} 开始传输");
    TransferProgress { helper, path }
}

impl TransferProgress {
    /// 更新一次进度；达到 100 时结束进度。
    pub fn update(&self, percent: Percent) {
        let (value, text) = match percent {
            Percent::Int(v) => {
                #[allow(clippy::cast_precision_loss)]
                let f = v as f64;
                (f, v.to_string())
            }
            Percent::Float(v) => {
                let rounded = round2(v);
                (rounded, mp_fsworker::json::py_float_str(rounded))
            }
        };
        self.helper.update(
            Some(value),
            Some(&format!("{} 进度：{text}%", self.path)),
            None,
        );
        if value >= 100.0 {
            self.helper.end("", None, Some(100.0));
            debug!("{} 传输完成", self.path);
        }
    }
}

#[derive(Debug, Default)]
struct StopInner {
    paths: Mutex<HashSet<OsString>>,
    /// 已按用户请求中止、等执行方确认的路径。
    aborted: Mutex<HashSet<OsString>>,
}

/// 整理停止请求：按源路径登记一次性停止。克隆后共享。
#[derive(Debug, Clone, Default)]
pub struct TransferStops {
    inner: Arc<StopInner>,
}

impl TransferStops {
    /// 新建。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记指定源路径的一次性停止请求。
    pub fn stop_transfer(&self, path: impl Into<OsString>) {
        self.inner
            .paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.into());
    }

    /// 消费指定路径的停止请求。
    #[must_use]
    pub fn consume(&self, path: &OsStr) -> bool {
        let requested = self
            .inner
            .paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        if requested {
            self.aborted().insert(path.to_owned());
        }
        requested
    }

    fn aborted(&self) -> MutexGuard<'_, HashSet<OsString>> {
        self.inner
            .aborted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// 这次失败是不是用户停止造成的（取出后清除）。
    #[must_use]
    pub fn take_aborted(&self, path: &OsStr) -> bool {
        self.aborted().remove(path)
    }

    /// 任务已经结束：清掉没用上的停止请求与标记。
    pub fn clear(&self, path: &OsStr) {
        self.inner
            .paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        self.aborted().remove(path);
    }

    /// 当前登记的路径。
    #[must_use]
    pub fn paths(&self) -> Vec<OsString> {
        self.inner
            .paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}
