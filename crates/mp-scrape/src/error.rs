//! 与 Python 异常对应的错误：异常类名与消息原样保留，供契约比较与日志使用。

use std::fmt;

use serde_json::Value;

/// Python 异常（类名 + `str(err)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyError {
    /// 异常类名，如 `ValueError`、`AttributeError`
    pub class: &'static str,
    /// `str(err)`
    pub message: String,
}

impl PyError {
    /// `ValueError(message)`。
    #[must_use]
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            class: "ValueError",
            message: message.into(),
        }
    }

    /// `AttributeError(message)`。
    #[must_use]
    pub fn attribute(message: impl Into<String>) -> Self {
        Self {
            class: "AttributeError",
            message: message.into(),
        }
    }

    /// `TypeError(message)`。
    #[must_use]
    pub fn type_error(message: impl Into<String>) -> Self {
        Self {
            class: "TypeError",
            message: message.into(),
        }
    }

    /// 对非字典值调用 `.get`：`'<类型>' object has no attribute 'get'`。
    #[must_use]
    pub fn no_get(value: &Value) -> Self {
        Self::attribute(format!(
            "'{}' object has no attribute 'get'",
            mp_media::text::py_type_name(value)
        ))
    }
}

impl fmt::Display for PyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for PyError {}
