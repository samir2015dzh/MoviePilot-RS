//! 插件要实现的接口。

use std::fmt;
use std::time::Duration;

use jiff::SignedDuration;
use mp_runtime::event::{BoxFuture, Event};
use mp_runtime::scheduler::{CronTrigger, JobSchedule};
use serde_json::{Map, Value};

/// 插件方法失败；文字会写进日志，也会给管理员看，不能带凭据。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PluginError(pub String);

impl PluginError {
    /// 以任意可显示的错误构造。
    pub fn new(message: impl fmt::Display) -> Self {
        Self(message.to_string())
    }
}

impl From<sqlx::Error> for PluginError {
    fn from(error: sqlx::Error) -> Self {
        Self::new(error)
    }
}

/// 插件方法的结果。
pub type PluginResult<T> = Result<T, PluginError>;

/// 配置表单：组件树与默认值，形状同 Python `get_form`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Form {
    /// 组件树。
    pub conf: Vec<Value>,
    /// 默认值；已保存的配置会覆盖同名项。
    pub model: Map<String, Value>,
}

/// 一个仪表盘组件的入口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardMeta {
    /// 名称。
    pub name: String,
    /// 组件标识；只有一个组件时为空。
    pub key: String,
}

/// 仪表盘组件的内容，对应 Python `get_dashboard` 返回的三元组。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Dashboard {
    /// 列宽。
    pub cols: Map<String, Value>,
    /// 全局配置（标题、自动刷新等）。
    pub attrs: Map<String, Value>,
    /// 组件树。
    pub elements: Vec<Value>,
}

/// 定时服务的触发方式。
#[derive(Debug, Clone)]
pub enum ServiceTrigger {
    /// 五段 cron 表达式（Python `CronTrigger.from_crontab`）。
    Crontab(CronTrigger),
    /// 固定间隔（Python `"interval"`）。
    Interval(SignedDuration),
    /// 每天固定时刻（Python `"cron"` 加 `hour`、`minute`）。
    Daily(CronTrigger),
}

impl ServiceTrigger {
    pub(crate) fn schedule(&self) -> JobSchedule {
        match self {
            Self::Crontab(cron) | Self::Daily(cron) => JobSchedule::Cron(cron.clone()),
            Self::Interval(every) => JobSchedule::Interval {
                every: *every,
                run_now: false,
            },
        }
    }
}

impl fmt::Display for ServiceTrigger {
    /// 与 Python `str(service["trigger"])` 相同。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crontab(cron) => cron.fmt(f),
            Self::Interval(_) => f.write_str("interval"),
            Self::Daily(_) => f.write_str("cron"),
        }
    }
}

/// 定时服务：出现在定时服务列表里，可以手动执行。
#[derive(Debug, Clone)]
pub struct Service {
    /// 标识，在插件内唯一；执行时传给 [`Plugin::run_service`]。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 触发方式。
    pub trigger: ServiceTrigger,
    /// 执行上限；为空时不限（Python 的同步任务没有上限）。
    pub timeout: Option<Duration>,
}

/// 插件接口的应答。
#[derive(Debug, Clone, PartialEq)]
pub enum ApiReply {
    /// Python `Response(success, message, data)`。
    Reply {
        /// 是否成功。
        success: bool,
        /// 说明。
        message: String,
        /// 数据。
        data: Value,
    },
    /// 缺少必填的查询参数。
    Missing(&'static str),
}

impl ApiReply {
    /// 成功，没有数据。
    pub fn ok(message: impl Into<String>) -> Self {
        Self::Reply {
            success: true,
            message: message.into(),
            data: Value::Null,
        }
    }

    /// 失败。
    pub fn fail(message: impl Into<String>) -> Self {
        Self::Reply {
            success: false,
            message: message.into(),
            data: Value::Null,
        }
    }
}

/// 插件接口的请求。
#[derive(Debug, Clone)]
pub struct ApiRequest {
    /// 登记的路径。
    pub path: &'static str,
    /// 查询参数。
    pub query: Vec<(String, String)>,
}

impl ApiRequest {
    /// 查询参数的值，重复时取最后一个。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 一个加载好的插件。
///
/// 对象由工厂按当时的配置构造，保存配置后会换成新构造的，所以配置可以直接放在字段里，不需要加锁。
/// 所有方法都在独立任务里执行：出错或崩溃只影响这一次调用；停用时先发停止信号，再取消还没做完的。
pub trait Plugin: Send + Sync + 'static {
    /// 是否启用（Python `get_state`）：插件自己配置里的开关，决定命令、定时服务与仪表盘是否登记、事件是否投递。
    fn enabled(&self) -> bool;

    /// 配置表单。
    fn form(&self) -> BoxFuture<'_, PluginResult<Form>>;

    /// 数据页的组件树；登记了 [`has_page`](crate::Manifest::has_page) 才会用到。
    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// 仪表盘入口；`None` 表示只有一个以插件名命名的组件。
    fn dashboards(&self) -> Option<Vec<DashboardMeta>> {
        None
    }

    /// 仪表盘内容；`key` 是入口的标识，没有内容时返回 `None`。
    fn dashboard<'a>(&'a self, key: &'a str) -> BoxFuture<'a, PluginResult<Option<Dashboard>>> {
        let _ = key;
        Box::pin(async { Ok(None) })
    }

    /// 定时服务。
    fn services(&self) -> Vec<Service> {
        Vec::new()
    }

    /// 执行一个定时服务。
    fn run_service<'a>(&'a self, id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        let _ = id;
        Box::pin(async { Ok(()) })
    }

    /// 处理订阅的事件；返回错误时，经 Outbox 投递的事件会重试。
    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        let _ = event;
        Box::pin(async { Ok(()) })
    }

    /// 处理插件自己的 HTTP 接口。
    fn call_api<'a>(&'a self, request: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
        let _ = request;
        Box::pin(async { Err(PluginError::new("没有实现该接口")) })
    }

    /// 停用或停机前释放外部资源（Python `stop_service`）；在途任务由框架处理，多数插件不用实现。
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
