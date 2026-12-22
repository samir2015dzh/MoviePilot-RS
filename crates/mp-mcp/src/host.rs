//! 本 crate 需要宿主提供的能力。`mp-api` 按请求实现，直接调用进程内的同一个路由器，不走网络。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use mp_auth::store::UserRecord;
use serde_json::{Map, Value};

use crate::knowledge::{KnowledgeConfig, KnowledgeReply};

/// 动态分发的异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 业务接口请求使用的调用身份。令牌始终按账号的真实身份签发，个人密钥的约束由宿主在鉴权之后收窄。
#[derive(Debug, Clone)]
pub struct Caller {
    /// 实时账号记录
    pub user: UserRecord,
    /// 个人密钥的有效身份；管理员集成为 `None`
    pub narrowed: Option<Narrowed>,
}

/// 个人密钥结合实时账号后的有效身份。
#[derive(Debug, Clone, PartialEq)]
pub struct Narrowed {
    /// 是否仍具备超级管理员能力
    pub is_superuser: bool,
    /// 有效网页权限
    pub permissions: Map<String, Value>,
}

/// 一次进程内的业务接口请求；方法与路径模板固定，路径参数已编码。
#[derive(Debug, Clone)]
pub struct ApiRequest {
    /// HTTP 方法
    pub method: String,
    /// 已填入参数的路径
    pub path: String,
    /// 查询参数
    pub query: Vec<(String, String)>,
    /// JSON 请求体
    pub body: Option<Value>,
    /// 调用身份
    pub caller: Caller,
    /// 等待响应的上限；超时后请求继续执行，不中途取消
    pub timeout: Duration,
}

/// 业务接口的响应。
#[derive(Debug, Clone, Default)]
pub struct ApiResponse {
    /// HTTP 状态码
    pub status: u16,
    /// 响应头，名称为小写
    pub headers: Vec<(String, String)>,
    /// 响应体
    pub body: Vec<u8>,
}

/// 通知内容。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notice {
    /// 标题
    pub title: String,
    /// 正文
    pub text: String,
    /// 图片地址
    pub image: Option<String>,
    /// Telegram 富文本正文
    pub rich_message: Option<String>,
}

/// 工具执行异常；类型名与说明脱敏后返回给调用方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFailure {
    /// 错误类型
    pub kind: &'static str,
    /// 说明
    pub message: String,
}

impl ToolFailure {
    /// 参数错误。
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            kind: "ValueError",
            message: message.into(),
        }
    }
}

/// 服务操作的结果对象，或执行异常。
pub type ServiceResult = Result<Value, ToolFailure>;

/// 宿主提供的能力。
pub trait Host: Send + Sync {
    /// 程序版本
    fn version(&self) -> String;
    /// 是否开放数据库工具（`MCP_DATABASE_TOOL_ENABLE`）
    fn database_enabled(&self) -> bool;
    /// 资料服务的当前配置，每次调用重新读取
    fn knowledge_config(&self) -> KnowledgeConfig;
    /// 向资料服务发送一次 JSON 请求：校验证书、不跟随跳转，不带 Cookie 与任何凭据；失败时返回说明
    fn knowledge_post(
        &self,
        url: String,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<KnowledgeReply, String>>;
    /// 管理员集成使用的超级管理员账号
    fn superuser(&self) -> BoxFuture<'_, Result<UserRecord, String>>;
    /// 按主键读取账号
    fn user(&self, id: i64) -> BoxFuture<'_, Result<Option<UserRecord>, String>>;
    /// 执行业务接口请求；没有得到响应时返回失败类型，只用于日志
    fn call_api(&self, request: ApiRequest) -> BoxFuture<'_, Result<ApiResponse, String>>;
    /// 发送通知
    fn send_message(&self, notice: Notice) -> BoxFuture<'_, Result<(), String>>;
    /// 执行 `downloader_operation`
    fn downloader<'a>(
        &'a self,
        client: Option<&'a str>,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult>;
    /// 执行 `mediaserver_operation`
    fn mediaserver<'a>(
        &'a self,
        server: Option<&'a str>,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult>;
    /// 执行 `database_operation`
    fn database<'a>(
        &'a self,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult>;
}
