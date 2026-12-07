//! 配置错误。

use std::fmt;
use std::io;
use std::path::PathBuf;

/// 加载或使用配置时的错误。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// 旧配置仍选择 PostgreSQL 以外的数据库（Python `UnsupportedDatabaseTypeError`）。
    #[error(
        "MoviePilot 已不再支持 DB_TYPE={value}，数据库只支持 PostgreSQL。请按 docs/postgresql-setup.md 准备 PostgreSQL 并迁移数据，配置 DB_POSTGRESQL_* 连接参数后，删除 app.env 或环境变量中的 DB_TYPE（或改为 postgresql）再启动。"
    )]
    UnsupportedDatabaseType {
        /// `DB_TYPE` 去掉两端空白后的值
        value: String,
    },
    /// 列表、字典字段的值不是合法 JSON（Python `SettingsError`）。
    #[error("配置项 {field} 的值无法按 JSON 解析（来源：{origin}）")]
    Source {
        /// 字段名
        field: &'static str,
        /// 来源
        origin: SourceKind,
    },
    /// 字段值不符合类型或约束（Python `ValidationError`）。
    #[error("配置校验失败：{}", format_field_errors(.errors))]
    Validation {
        /// 各字段的错误，按字段声明顺序
        errors: Vec<FieldError>,
    },
    /// 读写配置文件或目录失败。
    #[error("读写 {} 失败：{source}", .path.display())]
    Io {
        /// 出错的路径
        path: PathBuf,
        /// 底层错误
        #[source]
        source: io::Error,
    },
    /// `PORT` 不在 0–65535 之间，无法监听。
    #[error("配置项 PORT 的值 {0} 不是有效端口")]
    InvalidPort(i64),
}

impl ConfigError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// 配置来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// 进程环境变量
    Env,
    /// `app.env`
    DotEnv,
}

impl SourceKind {
    /// Python 版对应的来源类名。
    #[must_use]
    pub fn python_name(self) -> &'static str {
        match self {
            Self::Env => "EnvSettingsSource",
            Self::DotEnv => "DotEnvSettingsSource",
        }
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Env => "环境变量",
            Self::DotEnv => "app.env",
        })
    }
}

/// 单个字段的校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// 字段名
    pub field: &'static str,
    /// 说明
    pub message: String,
}

fn format_field_errors(errors: &[FieldError]) -> String {
    errors
        .iter()
        .map(|e| format!("{}：{}", e.field, e.message))
        .collect::<Vec<_>>()
        .join("；")
}
