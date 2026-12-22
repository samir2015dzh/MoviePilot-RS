//! `mp-mcp` 在接口层的装配（工单 #95）：业务操作在进程内调用同一个路由器，消息、资料与服务操作接到现有服务。
//!
//! - 进程内请求照常经过全部中间件与鉴权：按账号的真实身份签发短时令牌（含凭据指纹），个人密钥的约束由
//!   [`NarrowedIdentity`] 在鉴权之后收窄，只会减少权限；令牌不离开进程，也不返回给调用方。
//! - [`InProcessRouter`] 只加在最外层，进程内的那一份路由器里没有它，业务操作不可能再调用 `/mcp`。
//! - 业务请求与整次工具调用都在独立任务里执行：调用方断开或等待超时，不会把写操作中断在一半。

mod knowledge;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, header};
use mp_auth::service::{AuthError, AuthService};
use mp_auth::store::{self, UserRecord};
use mp_auth::token::{TokenClaims, create_access_token, unix_now};
use mp_downloader::{DownloaderConf, parse_downloader_configs};
use mp_http::Verify;
use mp_mcp::database::DatabaseCall;
use mp_mcp::host::{ApiRequest, ApiResponse, BoxFuture, Host, Notice, ServiceResult, ToolFailure};
use mp_mcp::knowledge::{KnowledgeConfig, KnowledgeReply};
use mp_mcp::principal::{KeyPrincipal, Principal};
use mp_mcp::service::{Failure, downloader, mediaserver};
use mp_mediaserver::{MediaServerConf, parse_mediaserver_configs};
use mp_message::message::MTYPE_OTHER;
use mp_message::{Message, RenderContext};
use serde_json::{Map, Value};
use tower::ServiceExt as _;

use crate::AppState;
use crate::catalog;
use crate::extract::{McpPrincipal, NarrowedIdentity};
use crate::response::ApiError;
use crate::routes::system::system_config;

/// 进程内请求的响应体上限；业务接口的 JSON 远小于它。
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// 进程内令牌的有效秒数，只需覆盖一次请求的鉴权。
const TOKEN_SECONDS: i64 = 60;
const DOWNLOADER_INACTIVE: &str = "下载器连接不可用";
const MEDIASERVER_INACTIVE: &str = "媒体服务器连接不可用";

/// 供 MCP 调用业务接口的路由器，由 [`crate::router`] 放进最外层请求。
#[derive(Clone, Debug)]
pub struct InProcessRouter(pub(crate) Router);

/// 认证得到的调用主体。
#[must_use]
pub fn principal(access: McpPrincipal) -> Principal {
    let (Some(user), Some(key_id)) = (access.user, access.key_id) else {
        return Principal::Admin;
    };
    Principal::Key(Box::new(KeyPrincipal {
        user,
        key_id,
        read_only: access.read_only,
        scopes: access.scopes,
        operations: access.operations,
    }))
}

/// 一次 MCP 请求使用的宿主能力。
pub struct ApiHost {
    state: AppState,
    service: Arc<AuthService>,
    router: Router,
}

impl ApiHost {
    /// 认证服务尚未注入时为 503。
    pub fn new(state: &AppState, router: InProcessRouter) -> Result<Self, ApiError> {
        Ok(Self {
            state: state.clone(),
            service: state.auth()?,
            router: router.0,
        })
    }

    fn request(&self, request: &ApiRequest) -> Result<Request<Body>, String> {
        let user = &request.caller.user;
        let claims = TokenClaims {
            expires_delta: Some(TOKEN_SECONDS),
            ..self.service.token_claims(user, self.service.auth_level())
        };
        let token = create_access_token(&self.service.token_config(), &claims, unix_now())
            .map_err(|_| "CreateTokenError".to_owned())?;
        let mut uri = request.path.clone();
        if !request.query.is_empty() {
            let query = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&request.query)
                .finish();
            uri = format!("{uri}?{query}");
        }
        let mut built = Request::builder()
            .method(request.method.as_str())
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::ACCEPT, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))));
        if let Some(narrowed) = &request.caller.narrowed {
            built = built.extension(NarrowedIdentity {
                is_superuser: narrowed.is_superuser,
                permissions: narrowed.permissions.clone(),
            });
        }
        let body = match &request.body {
            None => Body::empty(),
            Some(body) => {
                built = built.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
        };
        built.body(body).map_err(|_| "InvalidRequest".to_owned())
    }
}

async fn respond(router: Router, request: Request<Body>) -> Result<ApiResponse, String> {
    let response = match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let (parts, body) = response.into_parts();
    let headers = parts
        .headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-"))
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
        .collect();
    let body = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| "ResponseBodyError".to_owned())?;
    Ok(ApiResponse {
        status: parts.status.as_u16(),
        headers,
        body: body.to_vec(),
    })
}

fn failure(error: &AuthError) -> String {
    match error {
        AuthError::Unauthorized(message) | AuthError::Forbidden(message) => message.clone(),
        AuthError::Db(_) => "暂时无法读取管理员账号，请稍后重试".to_owned(),
    }
}

impl Host for ApiHost {
    fn version(&self) -> String {
        catalog::app_version().to_owned()
    }

    fn database_enabled(&self) -> bool {
        self.service.settings().mcp_database_tool_enable
    }

    fn knowledge_config(&self) -> KnowledgeConfig {
        let settings = self.service.settings();
        KnowledgeConfig {
            enabled: settings.mcp_knowledge_enable,
            origin: settings.mp_server_host.clone(),
        }
    }

    fn knowledge_post(
        &self,
        url: String,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<KnowledgeReply, String>> {
        let settings = self.service.settings_handle();
        let proxy =
            mp_http::proxy_from_settings(&settings.read().unwrap_or_else(PoisonError::into_inner));
        Box::pin(
            async move { knowledge::post(&url, payload, timeout, proxy, Verify::System).await },
        )
    }

    fn superuser(&self) -> BoxFuture<'_, Result<UserRecord, String>> {
        Box::pin(async move {
            let payload = self.service.superuser_payload().await;
            let payload = payload.map_err(|error| failure(&error))?;
            let user = match payload.sub {
                Some(id) => self.user(id).await?,
                None => None,
            };
            user.ok_or_else(|| "未找到可用的超级管理员".to_owned())
        })
    }

    fn user(&self, id: i64) -> BoxFuture<'_, Result<Option<UserRecord>, String>> {
        Box::pin(async move {
            store::user_by_id(self.service.pool(), id)
                .await
                .map_err(|error| {
                    tracing::error!("读取账号失败: {error}");
                    "暂时无法读取账号，请稍后重试".to_owned()
                })
        })
    }

    fn call_api(&self, request: ApiRequest) -> BoxFuture<'_, Result<ApiResponse, String>> {
        Box::pin(async move {
            let built = self.request(&request)?;
            // 超时只停止等待，请求在自己的任务里继续执行到结束。
            let running = tokio::spawn(respond(self.router.clone(), built));
            tokio::time::timeout(request.timeout, running)
                .await
                .map_err(|_| "TimeoutError".to_owned())?
                .map_err(|_| "InternalError".to_owned())?
        })
    }

    fn send_message(&self, notice: Notice) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let messages = self.state.messages().map_err(|error| error.message)?;
            let message = Message {
                mtype: Some(MTYPE_OTHER.into()),
                title: Some(notice.title),
                text: Some(notice.text),
                image: notice.image,
                rich_message: notice.rich_message,
                username: "API Client".into(),
                save_history: false,
                ..Message::default()
            };
            messages
                .post_message(message, RenderContext::default())
                .await;
            Ok(())
        })
    }

    fn downloader<'a>(
        &'a self,
        client: Option<&'a str>,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult> {
        Box::pin(async move {
            let configs = system_config(&self.service, "Downloaders").await;
            let configs = parse_downloader_configs(&configs.map_err(unavailable)?);
            let connect = async |config: &DownloaderConf| {
                let runtime = self.state.downloader(&self.service).await;
                let instances = runtime
                    .map_err(|_| Failure::operation(DOWNLOADER_INACTIVE))?
                    .qbittorrent()
                    .get_instances();
                named(instances, config.name.as_ref())
                    .ok_or_else(|| Failure::operation(DOWNLOADER_INACTIVE))
            };
            Ok(downloader::call(&configs, connect, client, action, arguments).await)
        })
    }

    fn mediaserver<'a>(
        &'a self,
        server: Option<&'a str>,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult> {
        Box::pin(async move {
            let configs = system_config(&self.service, "MediaServers").await;
            let configs = parse_mediaserver_configs(&configs.map_err(unavailable)?);
            let connect = async |config: &MediaServerConf| {
                let runtime = self.state.mediaserver(&self.service).await;
                let instances = runtime
                    .map_err(|_| Failure::operation(MEDIASERVER_INACTIVE))?
                    .module()
                    .get_instances();
                named(instances, config.name.as_ref())
                    .ok_or_else(|| Failure::operation(MEDIASERVER_INACTIVE))
            };
            Ok(mediaserver::call(&configs, connect, server, action, arguments).await)
        })
    }

    fn database(&self, call: DatabaseCall) -> BoxFuture<'_, ServiceResult> {
        // 使用独立连接：结束即断开，语句改过的会话参数不会留在连接池里。
        let options = self.service.pool().connect_options();
        Box::pin(async move { Ok(mp_mcp::database::run(&options, call).await) })
    }
}

/// 与配置同名的运行中实例；初始化失败的实例不在其中。
fn named<T>(instances: Vec<(Option<String>, Arc<T>)>, name: Option<&String>) -> Option<Arc<T>> {
    let mut instances = instances.into_iter();
    instances
        .find(|(instance, _)| instance.as_ref() == name)
        .map(|(_, client)| client)
}

fn unavailable(error: ApiError) -> ToolFailure {
    ToolFailure {
        kind: "RuntimeError",
        message: error.message,
    }
}
