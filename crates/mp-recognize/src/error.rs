//! 错误类型。

use mp_media::{DoubanError, TmdbError};

use crate::projection::ProjectionError;

/// 识别模块抛出的异常（Python 由模块调度器的 `system_error_handler` 隔离，记录后继续下一个模块）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class}: {message}")]
pub struct ModuleError {
    /// Python 异常类名
    pub class: String,
    /// `str(err)`
    pub message: String,
}

impl ModuleError {
    /// 由类名与消息构造。
    #[must_use]
    pub fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            class: class.into(),
            message: message.into(),
        }
    }
}

impl From<TmdbError> for ModuleError {
    fn from(err: TmdbError) -> Self {
        Self::new(err.python_class(), err.to_string())
    }
}

impl From<DoubanError> for ModuleError {
    fn from(err: DoubanError) -> Self {
        Self::new(err.python_class(), err.to_string())
    }
}

impl From<ProjectionError> for ModuleError {
    fn from(err: ProjectionError) -> Self {
        Self::new("ValueError", err.0)
    }
}

/// 模块调用失败的记录（交给 [`crate::RecognitionHooks::module_error`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleFailure {
    /// 模块标识（Python 类名，如 `TheMovieDbModule`）
    pub module: &'static str,
    /// 调用的方法（Python 异步方法名，如 `async_recognize_media`）
    pub method: &'static str,
    /// 异常
    pub error: ModuleError,
}

/// 识别链向调用方抛出的异常。
///
/// 只有共享识别查询会穿出识别链：Python 解析共享服务响应时，JSON 顶层或 `data` 字段不是对象会抛
/// `AttributeError`（没有被捕获）。其他失败都在链内被吸收（模块异常隔离、网络错误视为无结果）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class}: {message}")]
pub struct RecognizeError {
    /// Python 异常类名
    pub class: &'static str,
    /// `str(err)`
    pub message: String,
}
