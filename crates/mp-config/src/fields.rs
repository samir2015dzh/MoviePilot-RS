//! 配置字段全集：与 Python `Settings.model_fields` 同名、同序、同类型、同默认值。
//!
//! 字段表由 `contracts/config/fields.json`（Python 导出）生成后手工维护，
//! 测试 `tests/contract.rs` 逐项核对名称、顺序、类型、默认值、约束与策略。

use std::fmt;

use indexmap::IndexMap;

use crate::env::Environment;
use crate::value::{PyValue, parse_lax_float, parse_lax_int};

/// `Dict[str, bool]` 字段的类型，保持键顺序。
pub type BoolMap = IndexMap<String, bool>;

/// `dict[str, Any]` 字段的类型，保持键顺序。
pub type JsonMap = serde_json::Map<String, serde_json::Value>;

/// 字段的 Python 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// `str`
    Str,
    /// `Optional[str]`
    OptStr,
    /// `bool`
    Bool,
    /// `Optional[bool]`
    OptBool,
    /// `int`
    Int,
    /// `Optional[int]`
    OptInt,
    /// `float`
    Float,
    /// `list[str]`
    StrList,
    /// `list[int]`
    IntList,
    /// `dict[str, bool]`
    BoolMap,
    /// `dict[str, Any]`
    AnyMap,
}

impl FieldKind {
    /// 与 Python 注解对应的类型名，和 `fields.json` 的 `type` 一致。
    #[must_use]
    pub fn python_type(self) -> &'static str {
        match self {
            Self::Str => "str",
            Self::OptStr => "Optional[str]",
            Self::Bool => "bool",
            Self::OptBool => "Optional[bool]",
            Self::Int => "int",
            Self::OptInt => "Optional[int]",
            Self::Float => "float",
            Self::StrList => "list[str]",
            Self::IntList => "list[int]",
            Self::BoolMap => "dict[str, bool]",
            Self::AnyMap => "dict[str, Any]",
        }
    }

    /// 是否为 `Optional[...]`。
    #[must_use]
    pub fn is_optional(self) -> bool {
        matches!(self, Self::OptStr | Self::OptBool | Self::OptInt)
    }

    /// 是否为复杂类型（列表、字典）：环境变量与 `app.env` 中按 JSON 解析。
    #[must_use]
    pub fn is_complex(self) -> bool {
        matches!(
            self,
            Self::StrList | Self::IntList | Self::BoolMap | Self::AnyMap
        )
    }
}

/// 字段专用的转换函数（Python `SettingPolicy.converter`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Converter {
    /// `_normalize_api_token`
    ApiToken,
    /// `_drop_removed_media_sources`
    MediaSources,
}

/// 字段专用的校验函数（Python `SettingPolicy.validate`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validator {
    /// `_validate_rust_accel`
    RustAccel,
    /// `_validate_site_user_agent`
    SiteUserAgent,
}

/// 字段处理策略（Python `SettingPolicy`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// 替代通用转换的专用函数
    pub converter: Option<Converter>,
    /// 更新时的额外校验
    pub validate: Option<Validator>,
    /// 变更提示里是否隐藏原值
    pub sensitive: bool,
}

impl Policy {
    const NONE: Self = Self {
        converter: None,
        validate: None,
        sensitive: false,
    };
    const API_TOKEN: Self = Self {
        converter: Some(Converter::ApiToken),
        validate: None,
        sensitive: true,
    };
    const MEDIA_SOURCES: Self = Self {
        converter: Some(Converter::MediaSources),
        validate: None,
        sensitive: false,
    };
    const SITE_USER_AGENT: Self = Self {
        converter: None,
        validate: Some(Validator::SiteUserAgent),
        sensitive: false,
    };
    const RUST_ACCEL: Self = Self {
        converter: None,
        validate: Some(Validator::RustAccel),
        sensitive: false,
    };
    const SENSITIVE: Self = Self {
        converter: None,
        validate: None,
        sensitive: true,
    };
}

/// 值可能是密钥或带凭据的地址、但 Python `SettingPolicy` 没有标记为敏感的字段。
const HIDDEN_NAMES: [&str; 6] = [
    "SECRET_KEY",
    "RESOURCE_SECRET_KEY",
    "PROXY_HOST",
    "COOKIECLOUD_KEY",
    "COOKIECLOUD_AUTH_HEADER",
    "TRANSFER_WEBHOOK_URL",
];

/// 一个配置字段的声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    /// 字段名（环境变量、`app.env` 键与 secret 文件名）
    pub name: &'static str,
    /// 类型
    pub kind: FieldKind,
    /// 下限（含），只用于整数
    pub ge: Option<i64>,
    /// 上限（含），只用于整数
    pub le: Option<i64>,
    /// 处理策略
    pub policy: Policy,
}

/// 按名称查找字段。
#[must_use]
pub fn field(name: &str) -> Option<&'static FieldSpec> {
    FIELDS.iter().find(|spec| spec.name == name)
}

/// 配置字段在 Rust 中的类型，负责与 [`PyValue`] 互转。
pub trait FieldType: Sized {
    /// 对应的 Python 类型
    const KIND: FieldKind;
    /// 转成 Python 对象
    fn to_py(&self) -> PyValue;
    /// 按 pydantic 宽松模式校验并转换
    fn from_py(value: &PyValue) -> Result<Self, String>;
}

impl FieldType for String {
    const KIND: FieldKind = FieldKind::Str;
    fn to_py(&self) -> PyValue {
        PyValue::Str(self.clone())
    }
    fn from_py(value: &PyValue) -> Result<Self, String> {
        match value {
            PyValue::Str(s) => Ok(s.clone()),
            _ => Err("应为字符串".to_owned()),
        }
    }
}

impl FieldType for bool {
    const KIND: FieldKind = FieldKind::Bool;
    fn to_py(&self) -> PyValue {
        PyValue::Bool(*self)
    }
    fn from_py(value: &PyValue) -> Result<Self, String> {
        let err = || Err("应为布尔值".to_owned());
        match value {
            PyValue::Bool(b) => Ok(*b),
            PyValue::Int(0) => Ok(false),
            PyValue::Int(1) => Ok(true),
            #[allow(clippy::float_cmp)]
            PyValue::Float(f) if *f == 0.0 => Ok(false),
            #[allow(clippy::float_cmp)]
            PyValue::Float(f) if *f == 1.0 => Ok(true),
            PyValue::Str(s) => match s.to_lowercase().as_str() {
                "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
                "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
                _ => err(),
            },
            _ => err(),
        }
    }
}

impl FieldType for i64 {
    const KIND: FieldKind = FieldKind::Int;
    fn to_py(&self) -> PyValue {
        PyValue::Int(i128::from(*self))
    }
    fn from_py(value: &PyValue) -> Result<Self, String> {
        let wide = match value {
            PyValue::Int(i) => Some(*i),
            PyValue::Bool(b) => Some(i128::from(*b)),
            #[allow(clippy::cast_possible_truncation)]
            PyValue::Float(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e19 => {
                Some(*f as i128)
            }
            PyValue::Str(s) => parse_lax_int(s),
            _ => None,
        };
        wide.and_then(|i| i64::try_from(i).ok())
            .ok_or_else(|| "应为整数".to_owned())
    }
}

impl FieldType for f64 {
    const KIND: FieldKind = FieldKind::Float;
    fn to_py(&self) -> PyValue {
        PyValue::Float(*self)
    }
    fn from_py(value: &PyValue) -> Result<Self, String> {
        match value {
            PyValue::Float(f) => Ok(*f),
            #[allow(clippy::cast_precision_loss)]
            PyValue::Int(i) => Ok(*i as f64),
            PyValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            PyValue::Str(s) => parse_lax_float(s).ok_or_else(|| "应为浮点数".to_owned()),
            _ => Err("应为浮点数".to_owned()),
        }
    }
}

macro_rules! optional_field_type {
    ($inner:ty, $kind:ident) => {
        impl FieldType for Option<$inner> {
            const KIND: FieldKind = FieldKind::$kind;
            fn to_py(&self) -> PyValue {
                self.as_ref().map_or(PyValue::None, FieldType::to_py)
            }
            fn from_py(value: &PyValue) -> Result<Self, String> {
                match value {
                    PyValue::None => Ok(None),
                    other => <$inner>::from_py(other).map(Some),
                }
            }
        }
    };
}

optional_field_type!(String, OptStr);
optional_field_type!(bool, OptBool);
optional_field_type!(i64, OptInt);

macro_rules! list_field_type {
    ($inner:ty, $kind:ident) => {
        impl FieldType for Vec<$inner> {
            const KIND: FieldKind = FieldKind::$kind;
            fn to_py(&self) -> PyValue {
                PyValue::List(self.iter().map(FieldType::to_py).collect())
            }
            fn from_py(value: &PyValue) -> Result<Self, String> {
                match value {
                    PyValue::List(items) => items.iter().map(<$inner>::from_py).collect(),
                    _ => Err("应为列表".to_owned()),
                }
            }
        }
    };
}

list_field_type!(String, StrList);
list_field_type!(i64, IntList);

impl FieldType for BoolMap {
    const KIND: FieldKind = FieldKind::BoolMap;
    fn to_py(&self) -> PyValue {
        PyValue::Dict(
            self.iter()
                .map(|(k, v)| (k.clone(), PyValue::Bool(*v)))
                .collect(),
        )
    }
    fn from_py(value: &PyValue) -> Result<Self, String> {
        match value {
            PyValue::Dict(items) => items
                .iter()
                .map(|(k, v)| Ok((k.clone(), bool::from_py(v)?)))
                .collect(),
            _ => Err("应为字典".to_owned()),
        }
    }
}

impl FieldType for JsonMap {
    const KIND: FieldKind = FieldKind::AnyMap;
    fn to_py(&self) -> PyValue {
        PyValue::Dict(
            self.iter()
                .map(|(k, v)| (k.clone(), PyValue::from_json(v)))
                .collect(),
        )
    }
    fn from_py(value: &PyValue) -> Result<Self, String> {
        match value {
            PyValue::Dict(items) => Ok(items
                .iter()
                .map(|(k, v)| (k.clone(), v.to_json()))
                .collect()),
            _ => Err("应为字典".to_owned()),
        }
    }
}

/// 与 Python 版 CLI 的掩码规则一致：调试输出中隐藏这些字段的值。
fn is_masked(name: &str) -> bool {
    matches!(
        name,
        "API_TOKEN"
            | "DB_POSTGRESQL_PASSWORD"
            | "RESOURCE_SECRET_KEY"
            | "SECRET_KEY"
            | "SUPERUSER_PASSWORD"
    ) || ["_TOKEN", "_PASSWORD", "_SECRET", "_API_KEY", "_PRIVATE_KEY"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

fn s(value: &str) -> String {
    value.to_owned()
}

fn sv(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

macro_rules! opt {
    () => {
        None
    };
    ($value:literal) => {
        Some($value)
    };
}

macro_rules! policy {
    () => {
        Policy::NONE
    };
    ($policy:ident) => {
        Policy::$policy
    };
}

macro_rules! define_settings {
    (
        $env:ident;
        $(
            $(#[doc = $doc:literal])*
            $name:ident => $field:ident : $ty:ty = $default:expr
            $(, ge $ge:literal)? $(, le $le:literal)? $(, policy $policy:ident)? ;
        )*
    ) => {
        /// 全部配置字段的值。字段名为 Python 字段名的小写形式。
        ///
        /// 字段文档逐字取自 Python 版的字段说明，不改写成 Markdown。
        #[derive(Clone, PartialEq)]
        #[allow(clippy::struct_excessive_bools, clippy::doc_markdown)]
        pub struct SettingValues {
            $(
                $(#[doc = $doc])*
                pub $field: $ty,
            )*
        }

        /// 字段声明表，顺序与 Python `Settings.model_fields` 相同。
        pub static FIELDS: &[FieldSpec] = &[
            $(
                FieldSpec {
                    name: stringify!($name),
                    kind: <$ty as FieldType>::KIND,
                    ge: opt!($($ge)?),
                    le: opt!($($le)?),
                    policy: policy!($($policy)?),
                },
            )*
        ];

        impl SettingValues {
            /// 全部字段取默认值；随机默认值（`SECRET_KEY` 等）由 `env` 生成。
            #[must_use]
            #[allow(clippy::too_many_lines)]
            pub fn defaults($env: &Environment) -> Self {
                Self {
                    $( $field: $default, )*
                }
            }

            /// 按 Python 字段名读取当前值。
            #[must_use]
            pub fn get(&self, name: &str) -> Option<PyValue> {
                match name {
                    $( stringify!($name) => Some(FieldType::to_py(&self.$field)), )*
                    _ => None,
                }
            }

            /// 按字段类型做 pydantic 宽松转换，返回转换后的 Python 对象（不检查约束）。
            pub fn coerce(name: &str, value: &PyValue) -> Result<PyValue, String> {
                match name {
                    $( stringify!($name) => <$ty as FieldType>::from_py(value).map(|v| v.to_py()), )*
                    _ => Err(format!("配置项 '{name}' 不存在")),
                }
            }

            /// 按 Python 字段名写入，按 pydantic 宽松模式转换类型（不检查约束、不写回 `app.env`）。
            pub fn set(&mut self, name: &str, value: &PyValue) -> Result<(), String> {
                match name {
                    $( stringify!($name) => {
                        self.$field = <$ty as FieldType>::from_py(value)?;
                        Ok(())
                    } )*
                    _ => Err(format!("配置项 '{name}' 不存在")),
                }
            }
        }

        impl fmt::Debug for SettingValues {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut out = f.debug_struct("SettingValues");
                $(
                    if is_masked(stringify!($name)) {
                        out.field(stringify!($field), &"***");
                    } else {
                        out.field(stringify!($field), &self.$field);
                    }
                )*
                out.finish()
            }
        }
    };
}

define_settings! {
    env;
    #[doc = "配置文件目录"]
    CONFIG_DIR => config_dir: Option<String> = None;
    #[doc = "是否调试模式"]
    DEBUG => debug: bool = false;
    #[doc = "全局日志等级"]
    LOG_LEVEL => log_level: String = s("INFO");
    #[doc = "单个日志文件最大大小，单位 MB"]
    LOG_MAX_FILE_SIZE => log_max_file_size: i64 = 5;
    #[doc = "每类日志保留的滚动备份文件数量"]
    LOG_BACKUP_COUNT => log_backup_count: i64 = 10;
    #[doc = "控制台日志格式"]
    LOG_CONSOLE_FORMAT => log_console_format: String = s("%(leveltext)s[%(name)s] %(asctime)s [%(correlation_id)s] %(message)s");
    #[doc = "文件日志格式"]
    LOG_FILE_FORMAT => log_file_format: String = s("【%(levelname)s】%(asctime)s [%(correlation_id)s] - %(message)s");
    #[doc = "异步文件日志队列容量"]
    ASYNC_FILE_QUEUE_SIZE => async_file_queue_size: i64 = 1000;
    #[doc = "保留历史配置解析兼容；协程环境文件日志已统一由单一有界队列 writer 执行。"]
    ASYNC_FILE_WORKERS => async_file_workers: i64 = 2;
    #[doc = "单批文件日志最大写入条数"]
    BATCH_WRITE_SIZE => batch_write_size: i64 = 50;
    #[doc = "日志写入等待超时时间，单位秒"]
    WRITE_TIMEOUT => write_timeout: f64 = 3.0;
    #[doc = "项目名称"]
    PROJECT_NAME => project_name: String = s("MoviePilot");
    #[doc = "域名 格式；https://movie-pilot.org"]
    APP_DOMAIN => app_domain: String = s("");
    #[doc = "API路径"]
    API_V1_STR => api_v1_str: String = s("/api/v1");
    #[doc = "前端资源路径"]
    FRONTEND_PATH => frontend_path: String = s("/public");
    #[doc = "时区"]
    TZ => tz: String = s("Asia/Shanghai");
    #[doc = "API监听地址"]
    HOST => host: String = s("0.0.0.0");
    #[doc = "API监听端口"]
    PORT => port: i64 = 3001;
    #[doc = "前端监听端口"]
    NGINX_PORT => nginx_port: i64 = 3000;
    #[doc = "安全模式，仅保留核心 API，跳过插件、调度器、监控和命令等扩展启动项"]
    MOVIEPILOT_SAFE_MODE => moviepilot_safe_mode: bool = false;
    #[doc = "是否启用 Btrfs FSID 子卷容量去重（仅 Linux amd64/arm64）"]
    BTRFS_FSID_DEDUP => btrfs_fsid_dedup: bool = false;
    #[doc = "是否开发模式"]
    DEV => dev: bool = false;
    #[doc = "密钥"]
    #[doc = ""]
    #[doc = "默认值：每次加载随机生成 `token_urlsafe(32)`（Python 版在导入时生成一次）。"]
    SECRET_KEY => secret_key: String = env.token_urlsafe(32);
    #[doc = "RESOURCE密钥"]
    #[doc = ""]
    #[doc = "默认值：每次加载随机生成 `token_urlsafe(32)`（Python 版在导入时生成一次）。"]
    RESOURCE_SECRET_KEY => resource_secret_key: String = env.token_urlsafe(32);
    #[doc = "允许的跨域来源；为 \"*\" 时浏览器跨域请求不携带凭据，需要跨域带 Cookie 请列出显式来源"]
    ALLOWED_HOSTS => allowed_hosts: Vec<String> = sv(&["*"]);
    #[doc = "TOKEN过期时间"]
    ACCESS_TOKEN_EXPIRE_MINUTES => access_token_expire_minutes: i64 = 11520;
    #[doc = "RESOURCE_TOKEN过期时间"]
    RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS => resource_access_token_expire_seconds: i64 = 1800;
    #[doc = "超级管理员用户名；V3 首次启动时为空，由初始化页面设置"]
    SUPERUSER => superuser: String = s("");
    #[doc = "超级管理员密码不再通过部署配置初始化，始终由数据库存储哈希"]
    SUPERUSER_PASSWORD => superuser_password: String = s("");
    #[doc = "辅助认证，允许通过外部服务进行认证、单点登录以及自动创建用户"]
    AUXILIARY_AUTH_ENABLE => auxiliary_auth_enable: bool = false;
    #[doc = "API密钥，需要更换"]
    API_TOKEN => api_token: Option<String> = None, policy API_TOKEN;
    #[doc = "用户认证站点"]
    AUTH_SITE => auth_site: String = s("");
    #[doc = "API 服务的 worker 进程数。连接池是进程级的，每个 worker 各持一份，数据库连接额度校验按它换算总用量。注意：当前主程序以单进程方式启动（uvicorn.Config 的 workers 仅在多进程 supervisor 路径下生效），调大此项前需先解决调度器会在每个 worker 内重复执行的问题"]
    API_WORKERS => api_workers: i64 = 1, ge 1;
    #[doc = "是否在控制台输出 SQL 语句，默认关闭"]
    DB_ECHO => db_echo: bool = false;
    #[doc = "数据库连接池类型，QueuePool, NullPool"]
    DB_POOL_TYPE => db_pool_type: String = s("QueuePool");
    #[doc = "是否在获取连接时进行预先 ping 操作"]
    DB_POOL_PRE_PING => db_pool_pre_ping: bool = true;
    #[doc = "数据库连接的回收时间（秒）"]
    DB_POOL_RECYCLE => db_pool_recycle: i64 = 300;
    #[doc = "数据库连接池获取连接的超时时间（秒）"]
    DB_POOL_TIMEOUT => db_pool_timeout: i64 = 30;
    #[doc = "PostgreSQL 主机地址"]
    DB_POSTGRESQL_HOST => db_postgresql_host: String = s("localhost");
    #[doc = "PostgreSQL 端口；使用 Unix Socket 时可留空"]
    DB_POSTGRESQL_PORT => db_postgresql_port: String = s("5432");
    #[doc = "PostgreSQL 数据库名"]
    DB_POSTGRESQL_DATABASE => db_postgresql_database: String = s("moviepilot");
    #[doc = "PostgreSQL 用户名"]
    DB_POSTGRESQL_USERNAME => db_postgresql_username: String = s("moviepilot");
    #[doc = "PostgreSQL 密码"]
    DB_POSTGRESQL_PASSWORD => db_postgresql_password: String = s("moviepilot");
    #[doc = "PostgreSQL 连接池大小"]
    DB_POSTGRESQL_POOL_SIZE => db_postgresql_pool_size: i64 = 10;
    #[doc = "PostgreSQL 连接池溢出数量"]
    DB_POSTGRESQL_MAX_OVERFLOW => db_postgresql_max_overflow: i64 = 50;
    #[doc = "异步连接池类型：QueuePool / NullPool。NullPool 下每个异步会话独占一条物理连接、零复用且无上限，突发并发会直接顶穿PostgreSQL 的 max_connections（表现为 TooManyConnectionsError）。默认 QueuePool：仅对常驻主事件循环池化，其余事件循环自动回退 NullPool，避免跨循环复用连接。遇到兼容问题可设为 NullPool回到旧行为。"]
    DB_ASYNC_POOL_TYPE => db_async_pool_type: String = s("QueuePool");
    #[doc = "异步连接池大小（每个被池化的事件循环）"]
    DB_ASYNC_POOL_SIZE => db_async_pool_size: i64 = 5;
    #[doc = "异步连接池溢出数量（每个被池化的事件循环）"]
    DB_ASYNC_MAX_OVERFLOW => db_async_max_overflow: i64 = 10;
    #[doc = "未被池化的事件循环（临时循环）共享的全局并发连接配额。池化路径由连接池自身限流，这里只为 NullPool 兜底路径补上背压，防止临时循环上的突发并发再次无界增长。走此路径的只有插件与调度器兜底分支的零星调用，因此取值不必大——它直接计入连接总额度"]
    DB_ASYNC_FALLBACK_LIMIT => db_async_fallback_limit: i64 = 10;
    #[doc = "驱动级连接参数，透传给 create_engine/create_async_engine 的 connect_args。例如经 PgBouncer 事务模式接入时 asyncpg 需要 {\"statement_cache_size\": 0}"]
    DB_CONNECT_ARGS => db_connect_args: JsonMap = JsonMap::new();
    #[doc = "是否启用主程序数据库自动备份"]
    DB_BACKUP_ENABLE => db_backup_enable: bool = false;
    #[doc = "定时备份的 Cron 表达式，留空时不注册定时任务"]
    DB_BACKUP_CRON => db_backup_cron: String = s("0 3 * * *");
    #[doc = "检测到现有数据库需要迁移时，在结构变更前创建恢复点"]
    DB_BACKUP_ON_UPGRADE => db_backup_on_upgrade: bool = true;
    #[doc = "备份根目录；未配置时使用 CONFIG_PATH/database_backup"]
    DB_BACKUP_PATH => db_backup_path: Option<String> = None;
    #[doc = "本地备份的保留天数，0 表示不按时间清理"]
    DB_BACKUP_RETENTION_DAYS => db_backup_retention_days: i64 = 30;
    #[doc = "本地备份的最大保留份数，0 表示不按数量清理"]
    DB_BACKUP_MAX_COUNT => db_backup_max_count: i64 = 30;
    #[doc = "是否启用数据表定时清理"]
    DATA_CLEANUP_ENABLE => data_cleanup_enable: bool = false;
    #[doc = "消息表保留天数，0为不清理"]
    DATA_CLEANUP_MESSAGE_DAYS => data_cleanup_message_days: i64 = 90;
    #[doc = "下载历史表保留天数，0为不清理"]
    DATA_CLEANUP_DOWNLOAD_HISTORY_DAYS => data_cleanup_download_history_days: i64 = 180;
    #[doc = "站点用户数据表保留天数，0为不清理"]
    DATA_CLEANUP_SITE_USERDATA_DAYS => data_cleanup_site_userdata_days: i64 = 180;
    #[doc = "整理历史表保留天数，0为不清理"]
    DATA_CLEANUP_TRANSFER_HISTORY_DAYS => data_cleanup_transfer_history_days: i64 = 1095;
    #[doc = "下载失败冷却记录保留天数，0为不清理"]
    DATA_CLEANUP_DOWNLOAD_FAILURE_DAYS => data_cleanup_download_failure_days: i64 = 7;
    #[doc = "订阅完成历史保留天数，0为不清理"]
    DATA_CLEANUP_SUBSCRIBE_HISTORY_DAYS => data_cleanup_subscribe_history_days: i64 = 1095;
    #[doc = "空跑订阅轮次保留天数，0为不清理"]
    DATA_CLEANUP_SUBSCRIBE_ACTIVITY_EMPTY_DAYS => data_cleanup_subscribe_activity_empty_days: i64 = 14;
    #[doc = "其他终态订阅轮次保留天数，0为不清理"]
    DATA_CLEANUP_SUBSCRIBE_ACTIVITY_DAYS => data_cleanup_subscribe_activity_days: i64 = 90;
    #[doc = "Outbox 已完成记录保留天数，0为不清理"]
    DATA_CLEANUP_OUTBOX_COMPLETED_DAYS => data_cleanup_outbox_completed_days: i64 = 30;
    #[doc = "Outbox 死信记录保留天数，0为不清理"]
    DATA_CLEANUP_OUTBOX_DEAD_DAYS => data_cleanup_outbox_dead_days: i64 = 90;
    #[doc = "全局图片缓存，将媒体图片缓存到本地"]
    GLOBAL_IMAGE_CACHE => global_image_cache: bool = false;
    #[doc = "全局图片缓存保留天数"]
    GLOBAL_IMAGE_CACHE_DAYS => global_image_cache_days: i64 = 7;
    #[doc = "临时文件保留天数"]
    TEMP_FILE_DAYS => temp_file_days: i64 = 3;
    #[doc = "pip/uv 包下载缓存保留天数"]
    PACKAGE_CACHE_DAYS => package_cache_days: i64 = 90;
    #[doc = "pip/uv 包下载缓存根目录，留空时使用配置目录下的 .cache"]
    PACKAGE_CACHE_ROOT => package_cache_root: Option<String> = None;
    #[doc = "单条元数据识别缓存有效期（小时），0为自动"]
    META_CACHE_EXPIRE => meta_cache_expire: i64 = 0;
    #[doc = "网络代理服务器地址"]
    PROXY_HOST => proxy_host: Option<String> = None;
    #[doc = "无独立配置项的内置模块开关；未列出的模块默认开启。"]
    MODULE_ENABLE => module_enable: BoolMap = BoolMap::new();
    #[doc = "媒体搜索来源 themoviedb/douban，多个用,分隔"]
    SEARCH_SOURCE => search_source: String = s("themoviedb"), policy MEDIA_SOURCES;
    #[doc = "媒体识别来源 themoviedb/douban"]
    RECOGNIZE_SOURCE => recognize_source: String = s("themoviedb"), policy MEDIA_SOURCES;
    #[doc = "刮削来源 themoviedb/douban"]
    SCRAP_SOURCE => scrap_source: String = s("themoviedb"), policy MEDIA_SOURCES;
    #[doc = "季图片是否同时写入剧集根目录；关闭后仅写季目录，不清理已有图片"]
    SCRAP_SEASON_IMAGE_TO_ROOT => scrap_season_image_to_root: bool = true;
    #[doc = "是否为背景图和缩略图写入兼容别名文件；关闭后每张图片只写入来源名称"]
    SCRAP_IMAGE_ALIAS => scrap_image_alias: bool = true;
    #[doc = "是否获取 Fanart 的 show4kbackground 和 movie4kbackground 图片"]
    SCRAP_4K_BACKGROUND => scrap_4k_background: bool = true;
    #[doc = "电视剧动漫的分类genre_ids"]
    ANIME_GENREIDS => anime_genreids: Vec<i64> = vec![16];
    #[doc = "TMDB图片地址"]
    TMDB_IMAGE_DOMAIN => tmdb_image_domain: String = s("image.tmdb.org");
    #[doc = "TMDB API地址"]
    TMDB_API_DOMAIN => tmdb_api_domain: String = s("api.themoviedb.org");
    #[doc = "TMDB元数据语言"]
    TMDB_LOCALE => tmdb_locale: String = s("zh");
    #[doc = "TMDB空结果缓存独立过期时间（秒），需长于 RSS 订阅刷新间隔以免每轮刷新都重新确认同一批未命中，同时让故障期间产生的空响应在数小时内自然恢复"]
    EMPTY_RESULT_CACHE_TTL => empty_result_cache_ttl: i64 = 7200;
    #[doc = "刮削使用TMDB原始语种图片"]
    TMDB_SCRAP_ORIGINAL_IMAGE => tmdb_scrap_original_image: bool = false;
    #[doc = "TMDB 接口访问密钥"]
    #[doc = ""]
    #[doc = "默认值与 Python 版相同，是上游内置的公共接口密钥。"]
    TMDB_API_KEY => tmdb_api_key: String = s("db55323b8d3e4154498498a75642b381");
    #[doc = "Fanart开关"]
    FANART_ENABLE => fanart_enable: bool = true;
    #[doc = "Fanart语言"]
    FANART_LANG => fanart_lang: String = s("zh,en");
    #[doc = "Fanart 接口访问密钥"]
    #[doc = ""]
    #[doc = "默认值与 Python 版相同，是上游内置的公共接口密钥。"]
    FANART_API_KEY => fanart_api_key: String = s("d2d31f9ecabea050fc7d68aa3146015f");
    #[doc = "后台检查站点资源包，确认后由启动器在进程拉起前应用"]
    AUTO_UPDATE_RESOURCE => auto_update_resource: bool = true;
    #[doc = "支持的视频文件后缀格式"]
    RMT_MEDIAEXT => rmt_mediaext: Vec<String> = sv(&[".mp4", ".mkv", ".ts", ".iso", ".rmvb", ".avi", ".mov", ".mpeg", ".mpg", ".wmv", ".3gp", ".asf", ".m4v", ".flv", ".m2ts", ".strm", ".tp", ".f4v"]);
    #[doc = "支持的字幕文件后缀格式"]
    RMT_SUBEXT => rmt_subext: Vec<String> = sv(&[".srt", ".ass", ".ssa", ".sup"]);
    #[doc = "支持的音轨文件后缀格式"]
    RMT_AUDIOEXT => rmt_audioext: Vec<String> = sv(&[".aac", ".ac3", ".amr", ".caf", ".cda", ".dsf", ".dff", ".kar", ".m4a", ".mp1", ".mp2", ".mp3", ".mid", ".mod", ".mka", ".mpc", ".nsf", ".ogg", ".pcm", ".rmi", ".s3m", ".snd", ".spx", ".tak", ".tta", ".vqf", ".wav", ".wma", ".aifc", ".aiff", ".alac", ".adif", ".adts", ".ape", ".flac", ".midi", ".opus", ".sfalc"]);
    #[doc = "媒体服务器同步间隔（小时）"]
    MEDIASERVER_SYNC_INTERVAL => mediaserver_sync_interval: i64 = 6;
    #[doc = "订阅模式"]
    SUBSCRIBE_MODE => subscribe_mode: String = s("spider");
    #[doc = "RSS订阅模式刷新时间间隔（分钟）"]
    SUBSCRIBE_RSS_INTERVAL => subscribe_rss_interval: i64 = 30;
    #[doc = "订阅搜索开关"]
    SUBSCRIBE_SEARCH => subscribe_search: bool = false;
    #[doc = "订阅搜索时间间隔（小时）"]
    SUBSCRIBE_SEARCH_INTERVAL => subscribe_search_interval: i64 = 24;
    #[doc = "检查本地媒体库是否存在资源开关"]
    LOCAL_EXISTS_SEARCH => local_exists_search: bool = true;
    #[doc = "站点数据刷新间隔（小时）"]
    SITEDATA_REFRESH_INTERVAL => sitedata_refresh_interval: i64 = 6;
    #[doc = "读取和发送站点消息"]
    SITE_MESSAGE => site_message: bool = true;
    #[doc = "不缓存站点资源的域名关键字，多个使用,分隔；留空时所有站点使用缓存"]
    NO_CACHE_SITE_KEY => no_cache_site_key: String = s("");
    #[doc = "OCR服务器地址，用于识别站点验证码"]
    OCR_HOST => ocr_host: String = s("https://movie-pilot.org");
    #[doc = "仿真类型：cloakbrowser 或 flaresolverr，其他值按 cloakbrowser 处理"]
    BROWSER_EMULATION => browser_emulation: String = s("cloakbrowser");
    #[doc = "CloakBrowser 是否启用拟人化输入"]
    CLOAKBROWSER_HUMANIZE => cloakbrowser_humanize: bool = true;
    #[doc = "CloakBrowser 拟人化输入预设：default 或 careful"]
    CLOAKBROWSER_HUMAN_PRESET => cloakbrowser_human_preset: String = s("default");
    #[doc = "同时存活的 CloakBrowser 实例上限，默认 3；提高前需确认授权并发额度"]
    CLOAKBROWSER_MAX_CONCURRENCY => cloakbrowser_max_concurrency: i64 = 3, ge 1;
    #[doc = "等待 CloakBrowser 实例名额的最长秒数，默认 60 秒"]
    CLOAKBROWSER_QUEUE_TIMEOUT => cloakbrowser_queue_timeout: i64 = 60, ge 1;
    #[doc = "CloakBrowser 启动及单次原生操作的最长秒数，超时回收实例，默认 120 秒"]
    CLOAKBROWSER_OPERATION_TIMEOUT => cloakbrowser_operation_timeout: i64 = 120, ge 1;
    #[doc = "CloakBrowser 关闭宽限秒数，超时强制回收本次进程树，默认 5 秒"]
    CLOAKBROWSER_CLOSE_TIMEOUT => cloakbrowser_close_timeout: i64 = 5, ge 1;
    #[doc = "FlareSolverr 服务地址，例如 http://127.0.0.1:8191"]
    FLARESOLVERR_URL => flaresolverr_url: Option<String> = None;
    #[doc = "站点默认User-Agent，站点未单独配置时使用；留空则使用全局默认User-Agent"]
    SITE_USER_AGENT => site_user_agent: Option<String> = None, policy SITE_USER_AGENT;
    #[doc = "搜索多个名称"]
    SEARCH_MULTIPLE_NAME => search_multiple_name: bool = false;
    #[doc = "最大搜索名称数量"]
    MAX_SEARCH_NAME_LIMIT => max_search_name_limit: i64 = 3;
    #[doc = "搜索资源获取页数"]
    SEARCH_RESOURCE_PAGES => search_resource_pages: i64 = 1;
    #[doc = "APP 是否开启资源搜索及站点相关功能；关闭后客户端隐藏站点、资源搜索、搜索设置与更多页下载入口"]
    APP_RESOURCE_SEARCH_ENABLE => app_resource_search_enable: bool = true;
    #[doc = "种子标签"]
    TORRENT_TAG => torrent_tag: String = s("MOVIEPILOT");
    #[doc = "交互搜索自动下载用户ID，使用,分割"]
    AUTO_DOWNLOAD_USER => auto_download_user: Option<String> = None;
    #[doc = "下载器临时文件后缀"]
    DOWNLOAD_TMPEXT => download_tmpext: Vec<String> = sv(&[".!qb", ".part"]);
    #[doc = "允许网络文件系统使用快速模式（inotify）。部分 FUSE 实现（如 CloudDrive2）会正常下发内核通知，快速模式可用，且比每 N 秒 stat 全部目录的轮询对挂载后端的压力小得多，由用户确认后开启"]
    MONITOR_NETWORK_FAST_MODE => monitor_network_fast_mode: bool = false;
    #[doc = "网络文件系统的轮询扫描间隔（毫秒），0 表示使用内置默认值"]
    MONITOR_POLL_DELAY_NETWORK => monitor_poll_delay_network: i64 = 0;
    #[doc = "新增目录延迟重扫的轮次延迟秒数，多个使用,分隔，如 \"30,120,600,1800\"。FUSE 挂载（如 CloudDrive2）上超大目录树呈现完整内容可能超过分钟级，默认值在常见的 30/120 秒窗口后追加两轮成本极低的长延迟轮次兜底；解析失败（如格式非法、包含非正整数）时回退默认值并记录 warn 日志"]
    MONITOR_RESCAN_DELAYS => monitor_rescan_delays: String = s("30,120,600,1800");
    #[doc = "CookieCloud是否启动本地服务"]
    COOKIECLOUD_ENABLE_LOCAL => cookiecloud_enable_local: Option<bool> = Some(false);
    #[doc = "CookieCloud服务器地址"]
    COOKIECLOUD_HOST => cookiecloud_host: String = s("https://movie-pilot.org/cookiecloud");
    #[doc = "CookieCloud用户KEY"]
    COOKIECLOUD_KEY => cookiecloud_key: Option<String> = None;
    #[doc = "CookieCloud端对端加密密码"]
    COOKIECLOUD_PASSWORD => cookiecloud_password: Option<String> = None;
    #[doc = "CookieCloud本地上传接口的X-CookieCloud-Auth期望值，留空表示不校验"]
    COOKIECLOUD_AUTH_HEADER => cookiecloud_auth_header: Option<String> = None;
    #[doc = "CookieCloud同步间隔（分钟）"]
    COOKIECLOUD_INTERVAL => cookiecloud_interval: Option<i64> = Some(1440);
    #[doc = "CookieCloud同步黑名单，多个域名,分割"]
    COOKIECLOUD_BLACKLIST => cookiecloud_blacklist: Option<String> = None;
    #[doc = "文件整理线程数"]
    TRANSFER_THREADS => transfer_threads: i64 = 1;
    #[doc = "本地文件复制时，在同一磁盘且支持写时复制时优先尝试引用链接 (reflink / 克隆)。若明确知晓底层文件系统不支持 CoW，可关闭此选项跳过探测直接进行全量复制以提升性能。"]
    TRANSFER_COPY_TRY_REFLINK => transfer_copy_try_reflink: bool = true;
    #[doc = "本地文件操作是否走可强杀的子进程代理。FUSE/网络挂载进入「请求永不返回」状态时，stat/listdir 这类调用会永久悬挂，而 Python 既不能中断已发出的系统调用、也不能强杀线程，阻塞其上的线程无法回收。走子进程后超时可以 SIGKILL 真正回收，block 型故障被转换成各层已能处理的crash 型故障（OSError）。出现兼容问题时可关闭回到直接调用。"]
    FS_PROXY_ENABLED => fs_proxy_enabled: bool = true;
    #[doc = "单次本地快操作（stat/listdir/删除/重命名）的超时秒数，超时即判定挂载无响应并回收代理进程"]
    FS_PROXY_TIMEOUT => fs_proxy_timeout: i64 = 30;
    #[doc = "复制大文件时两次进度上报之间的最长间隔秒数。代理每秒上报一次进度作为心跳，因此这个阈值判定的是「传输完全没有推进」而不是「传输很慢」，复制几小时的大文件也不会被误杀"]
    FS_PROXY_STALL_TIMEOUT => fs_proxy_stall_timeout: i64 = 120;
    #[doc = "自动整理（目录监控、下载器轮询）遇到失败整理记录时，同一源路径允许自动重试的最大次数。一次瞬时故障（网络抖动、TMDB 瞬断、移动失败）不该让文件永久漏整理，因此必须重试；但永远识别不出的文件重试再多也不会成功，只会重复推送失败通知，批量导入时更会刷屏，因此必须有界。取值区间 1-10，越界或非法值会被钳制到边界并记录 warn：既不支持关闭重试，也不支持无限重试。整理成功或删除整理记录时计数清零。与本项无关的是同路径新版本：已成功整理的文件源大小变化时一律放行，由整理链的 overwrite_mode 决断是否覆盖"]
    TRANSFER_MAX_FAILED_RETRIES => transfer_max_failed_retries: i64 = 3;
    #[doc = "外部接管的运行中整理任务无状态心跳超时（分钟），0 表示禁用"]
    TRANSFER_TASK_TIMEOUT => transfer_task_timeout: i64 = 120;
    #[doc = "电影重命名格式"]
    MOVIE_RENAME_FORMAT => movie_rename_format: String = s("{{title}}{% if year %} ({{year}}){% endif %}/{{title}}{% if year %} ({{year}}){% endif %}{% if part %}-{{part}}{% endif %}{% if videoFormat %} - {{videoFormat}}{% endif %}{{fileExt}}");
    #[doc = "电视剧重命名格式"]
    TV_RENAME_FORMAT => tv_rename_format: String = s("{{title}}{% if year %} ({{year}}){% endif %}/Season {{season}}/{{title}} - {{season_episode}}{% if part %}-{{part}}{% endif %}{% if episode %} - 第 {{episode}} 集{% endif %}{{fileExt}}");
    #[doc = "重命名时支持的S0别名"]
    RENAME_FORMAT_S0_NAMES => rename_format_s0_names: Vec<String> = sv(&["Specials", "SPs"]);
    #[doc = "为指定默认字幕添加.default后缀"]
    DEFAULT_SUB => default_sub: Option<String> = Some(s("zh-cn"));
    #[doc = "新增已入库媒体是否跟随TMDB信息变化"]
    SCRAP_FOLLOW_TMDB => scrap_follow_tmdb: bool = true;
    #[doc = "优先使用辅助识别"]
    RECOGNIZE_PLUGIN_FIRST => recognize_plugin_first: bool = false;
    #[doc = "共享使用媒体识别数据"]
    MEDIA_RECOGNIZE_SHARE => media_recognize_share: bool = true;
    #[doc = "服务器地址，对应 https://github.com/jxxghp/MoviePilot-Server 项目"]
    MP_SERVER_HOST => mp_server_host: String = s("https://movie-pilot.org");
    #[doc = "共享媒体识别API地址，留空时默认拼接为 MP_SERVER_HOST + /recognize/share"]
    MEDIA_RECOGNIZE_SHARE_API => media_recognize_share_api: Option<String> = None;
    #[doc = "插件市场仓库地址，多个地址使用,分隔，地址以/结尾"]
    PLUGIN_MARKET => plugin_market: String = s("https://github.com/jxxghp/MoviePilot-Plugins");
    #[doc = "是否开启插件热加载"]
    PLUGIN_AUTO_RELOAD => plugin_auto_reload: bool = false;
    #[doc = "插件默认优先安装 Release 资产；false 直接安装当前索引文件，显式选择版本不受影响"]
    PLUGIN_INSTALL_FROM_RELEASE => plugin_install_from_release: bool = true;
    #[doc = "插件 Release 元数据和资产各出口的请求超时秒数，默认 30，范围 1 至 300"]
    PLUGIN_RELEASE_TIMEOUT => plugin_release_timeout: i64 = 30, ge 1, le 300;
    #[doc = "临时放行的废弃标识，多个用,分隔；仅对已进入停用阶段的接口有效，用于观察真实依赖方"]
    DEPRECATION_ENABLED => deprecation_enabled: Option<String> = None;
    #[doc = "本地插件仓库目录，多个地址使用,分隔"]
    PLUGIN_LOCAL_REPO_PATHS => plugin_local_repo_paths: Option<String> = None;
    #[doc = "GitHub Token 用于访问 GitHub API；原文只保留在服务端运行配置中"]
    GITHUB_TOKEN => github_token: Option<String> = None, policy SENSITIVE;
    #[doc = "Github代理服务器，格式：https://mirror.ghproxy.com/"]
    GITHUB_PROXY => github_proxy: Option<String> = Some(s(""));
    #[doc = "pip镜像站点，格式：https://mirrors.tuna.tsinghua.edu.cn/pypi/web/simple"]
    PIP_PROXY => pip_proxy: Option<String> = Some(s(""));
    #[doc = "指定的仓库Github token，多个仓库使用,分隔，格式：{user1}/{repo1}:ghp_****,{user2}/{repo2}:github_pat_****"]
    REPO_GITHUB_TOKEN => repo_github_token: Option<String> = None;
    #[doc = "大内存模式"]
    BIG_MEMORY_MODE => big_memory_mode: bool = false;
    #[doc = "Rust 加速总开关，free-threaded 运行时固定启用"]
    RUST_ACCEL => rust_accel: bool = true, policy RUST_ACCEL;
    #[doc = "是否启用编码探测的性能模式"]
    ENCODING_DETECTION_PERFORMANCE_MODE => encoding_detection_performance_mode: bool = true;
    #[doc = "编码探测的最低置信度阈值"]
    ENCODING_DETECTION_MIN_CONFIDENCE => encoding_detection_min_confidence: f64 = 0.8;
    #[doc = "主动内存回收时间间隔（分钟），0为不启用"]
    MEMORY_GC_INTERVAL => memory_gc_interval: i64 = 30;
    #[doc = "允许的图片缓存域名"]
    SECURITY_IMAGE_DOMAINS => security_image_domains: Vec<String> = sv(&["image.tmdb.org", "images.tmdb.org", "static-mdb.v.geilijiasu.com", "bing.com", "doubanio.com", "lain.bgm.tv", "bgm.tv", "bangumi.tv", "bangumi.lol", "raw.githubusercontent.com", "github.com", "avatars.githubusercontent.com", "thetvdb.com", "cctvpic.com", "iqiyipic.com", "hdslb.com", "cmvideo.cn", "ykimg.com", "qpic.cn", "anilist.co", "coverartarchive.org", "archive.org", "theaudiodb.com", "commons.wikimedia.org", "upload.wikimedia.org"]);
    #[doc = "图片代理允许访问的非公网 IP/CIDR，默认不放行任何非公网解析结果"]
    IMAGE_PROXY_ALLOWED_PRIVATE_RANGES => image_proxy_allowed_private_ranges: Vec<String> = Vec::new();
    #[doc = "PassKey 是否强制用户验证（生物识别等）"]
    PASSKEY_REQUIRE_UV => passkey_require_uv: bool = true;
    #[doc = "是否开放 API 文档；开放 /docs、/redoc 与 /api/v1/openapi.json，文档首次生成后常驻约 20–30MB 内存，修改后立即生效"]
    API_DOCS_ENABLE => api_docs_enable: bool = false;
    #[doc = "为交互式调用隔离执行容量，并让新启动的非关键后台服务有限避让"]
    AGENT_INTERACTIVE_PRIORITY => agent_interactive_priority: bool = true;
    #[doc = "交互活跃时非关键后台服务最多避让的秒数，0为不避让；不暂停已开始的任务"]
    AGENT_BACKGROUND_DEFER_SECONDS => agent_background_defer_seconds: i64 = 30, ge 0;
    #[doc = "协程调度任务默认执行超时秒数，0为不限制；不强行终止同步线程"]
    SCHEDULER_JOB_TIMEOUT => scheduler_job_timeout: i64 = 3600, ge 0;
    #[doc = "是否按媒体聚合整理失败通知，关闭时保持逐条发送"]
    TRANSFER_FAILURE_NOTIFICATION_AGGREGATION => transfer_failure_notification_aggregation: bool = true;
    #[doc = "是否按批次聚合电影和电视剧的整理成功通知"]
    TRANSFER_SUCCESS_NOTIFICATION_AGGREGATION => transfer_success_notification_aggregation: bool = true;
    #[doc = "是否向 MCP 客户端提供 MoviePilot Server 的中心知识工具"]
    MCP_KNOWLEDGE_ENABLE => mcp_knowledge_enable: bool = true;
    #[doc = "是否向 MCP 管理员客户端提供 database_operation 工具（默认隐藏）"]
    MCP_DATABASE_TOOL_ENABLE => mcp_database_tool_enable: bool = false;
    #[doc = "整理失败记录是否进入 AI 队列，交由外部 Agent 认领处理"]
    TRANSFER_AI_QUEUE_ENABLE => transfer_ai_queue_enable: bool = false;
    #[doc = "整理失败与 AI 队列事件推送的 Webhook 地址，留空不推送"]
    TRANSFER_WEBHOOK_URL => transfer_webhook_url: Option<String> = None, policy SENSITIVE;
    #[doc = "Webhook 签名密钥，用于 HMAC-SHA256 签名"]
    TRANSFER_WEBHOOK_SECRET => transfer_webhook_secret: Option<String> = None, policy SENSITIVE;
}

impl FieldSpec {
    /// 变更提示与日志是否隐藏字段值：策略标记为敏感，或字段名属于密钥、口令、令牌与带凭据的地址。
    ///
    /// Python 只看策略标记，转换提示会带出 `SECRET_KEY`、`GITHUB_TOKEN` 等字段的原值。
    #[must_use]
    pub fn hides_value(&self) -> bool {
        self.policy.sensitive
            || HIDDEN_NAMES.contains(&self.name)
            || ["_PASSWORD", "_TOKEN", "_API_KEY", "_SECRET"]
                .iter()
                .any(|ending| self.name.ends_with(ending))
    }
}
