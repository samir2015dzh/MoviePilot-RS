//! 路由登记：每个业务接口声明方法、路径（`FastAPI` 的 `{param}` 写法，相对 `API_V1_STR`，[`Route::root`] 除外）、
//! 鉴权依赖、查询参数与集合语义（[`RouteSpec`]），由同一个中间件按 `FastAPI` 的顺序执行：
//! 先鉴权（401/403），再校验查询参数（422），最后进入处理函数。
//!
//! 写操作的处理函数在独立任务里执行：客户端提前断开（关掉页面、切到别的页）时也会做完，与 Python 相同；否则请求停在
//! 哪一步，哪一步之后的就都没有了，例如种子已经交给下载器、下载记录却没有保存。
//!
//! 登记表同时用于：
//! - 契约测试逐条比对 `contracts/openapi/routes.json`（方法、路径、查询参数、鉴权依赖）；
//! - 未匹配路径的 Starlette 行为：`redirect_slashes`（补/删末尾斜杠后能匹配则 307）、404 与
//!   405 的统一包装（[`fallback`]、[`method_not_allowed`]）。

use std::sync::Arc;

use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use mp_auth::store::UserRecord;
use tracing::Instrument as _;

use crate::AppState;
use crate::extract::{
    ApiTokenAuth, CurrentActiveManageUser, CurrentActiveSuperuser, CurrentActiveUser,
    CurrentDownloadViewer, McpAccess, ResourceToken, TokenAuth,
};
use crate::proxy::client_info;
use crate::query::{Param, Query};
use crate::response::{ApiError, CollectionMode, ValidationIssue};

/// 鉴权依赖（`FastAPI` `Depends(...)`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    /// 无依赖（端点内部自行校验，如 `?token=`）。
    Public,
    /// `verify_token`。
    Token,
    /// `verify_apitoken`。
    ApiToken,
    /// `verify_resource_token`。
    ResourceToken,
    /// `_verify_plugin_static_file_access`：资源令牌。Python 对认证插件的登录组件免令牌，内置插件没有这种组件。
    PluginFile,
    /// `verify_resource_token` 与 `_verify_log_resource_superuser`：另外要求超级管理员。
    ResourceSuperuser,
    /// `get_current_active_user`。
    ActiveUser,
    /// `get_current_active_superuser`。
    Superuser,
    /// `authorization.py` 的 `_administrator`：超级管理员，且是网页账号。
    Administrator,
    /// `mcpkey.py` 的 `_require_local_web_user`：网页账号。
    LocalUser,
    /// `mcpkey.py` 的 `_require_local_web_superuser`：超级管理员，且是网页账号。
    LocalSuperuser,
    /// `get_current_active_manage_user`。
    ManageUser,
    /// `get_current_download_viewer`。
    DownloadViewer,
    /// `verify_mcp_access`：全局 API 密钥或个人 MCP 密钥；处理函数用 `Extension<McpPrincipal>` 取得主体。
    Mcp,
    /// `verify_server_enabled`：本地 `CookieCloud` 服务已启用。
    CookieCloud,
    /// `verify_server_enabled` 与 `verify_update_auth`：另外核对可选的共享认证头。
    CookieCloudUpdate,
}

impl Guard {
    /// 对应的 Python 依赖函数名（不含模块与 `_async` 后缀），按依赖链展开。
    #[must_use]
    pub fn python_names(self) -> &'static [&'static str] {
        const USER: [&str; 3] = [
            "verify_token",
            "get_current_user",
            "get_current_active_user",
        ];
        match self {
            Self::Public => &[],
            Self::Token => &["verify_token"],
            Self::ApiToken => &["verify_apitoken"],
            Self::ResourceToken => &["verify_resource_token"],
            Self::PluginFile => &["_verify_plugin_static_file_access"],
            Self::ResourceSuperuser => &["verify_resource_token", "_verify_log_resource_superuser"],
            Self::ActiveUser => &USER,
            Self::Superuser => &[USER[0], USER[1], USER[2], "get_current_active_superuser"],
            Self::Administrator => &[
                USER[0],
                USER[1],
                USER[2],
                "get_current_active_superuser",
                "_administrator",
            ],
            Self::LocalUser => &[USER[0], USER[1], USER[2], "_require_local_web_user"],
            Self::LocalSuperuser => &[
                USER[0],
                USER[1],
                USER[2],
                "get_current_active_superuser",
                "_require_local_web_superuser",
            ],
            Self::ManageUser => &[USER[0], USER[1], USER[2], "get_current_active_manage_user"],
            Self::DownloadViewer => &[USER[0], USER[1], USER[2], "get_current_download_viewer"],
            Self::Mcp => &["verify_mcp_access"],
            Self::CookieCloud => &["verify_server_enabled"],
            Self::CookieCloudUpdate => &["verify_server_enabled", "verify_update_auth"],
        }
    }
}

/// 路由声明。
#[derive(Debug, Clone)]
pub struct RouteSpec {
    /// 方法。
    pub method: Method,
    /// 路径（相对 `API_V1_STR`，`{param}` 写法）。
    pub path: &'static str,
    /// 鉴权依赖。
    pub guard: Guard,
    /// 查询参数（声明顺序即 422 问题顺序）。
    pub query: &'static [Param],
    /// 集合语义；非列表接口为 `None`。
    pub collection: Option<CollectionMode>,
    /// 直接挂在根路径下，不加 `API_V1_STR`（`CookieCloud` 兼容服务）。
    pub root: bool,
    /// 与查询参数一起校验的路径参数，按路径里的次序全部声明；都无效时，问题按“路径、查询”的顺序一并返回。
    /// 为空时由处理函数自行解析。
    pub path_params: &'static [Param],
    /// 查询参数是禁止多余字段的模型：出现未声明的参数为 422。
    pub closed_query: bool,
}

impl RouteSpec {
    /// 完整路径；`prefix` 为 `API_V1_STR`。
    #[must_use]
    pub fn full_path(&self, prefix: &str) -> String {
        if self.root {
            self.path.to_owned()
        } else {
            format!("{prefix}{}", self.path)
        }
    }

    /// 是否写操作：`GET` 以外的方法，与少数用 `GET` 改数据的旧接口。
    fn writes(&self) -> bool {
        self.method != Method::GET || WRITING_READS.contains(&self.path)
    }
}

/// 用 `GET` 改数据的接口。只触发后台任务的不在内，它们一步就完成。
const WRITING_READS: &[&str] = &[
    "/download/start/{hashString}",
    "/download/stop/{hashString}",
    "/history/empty/transfer",
    "/plugin/reset/{plugin_id}",
    "/site/reset",
    "/subscribe/reset/{subid}",
    "/transfer/now",
];

/// 一条登记的路由。
pub struct Route {
    /// 声明。
    pub spec: RouteSpec,
    /// 处理函数。
    pub handler: MethodRouter<AppState>,
    /// 通配路径还要挂载到的固定路径：那里只登记了其他方法。Starlette 遇到方法不符会继续匹配后面的路由，
    /// axum 选中固定路径后不再看通配路径。能跨 `/` 的路径按 axum 的 `{*name}` 写法，参数名与登记处相同。
    pub also_at: &'static [&'static str],
}

/// 构造路由声明的简写。
#[must_use]
pub fn route(
    method: Method,
    path: &'static str,
    guard: Guard,
    query: &'static [Param],
    handler: MethodRouter<AppState>,
) -> Route {
    Route {
        spec: RouteSpec {
            method,
            path,
            guard,
            query,
            collection: None,
            root: false,
            path_params: &[],
            closed_query: false,
        },
        handler,
        also_at: &[],
    }
}

impl Route {
    /// 标记为集合接口。
    #[must_use]
    pub fn collection(mut self, mode: CollectionMode) -> Self {
        self.spec.collection = Some(mode);
        self
    }

    /// 声明全部路径参数，与查询参数一起校验；处理函数从 [`Ctx::path`] 取值。
    #[must_use]
    pub fn path_params(mut self, params: &'static [Param]) -> Self {
        self.spec.path_params = params;
        self
    }

    /// 通配路径同时接住只登记了其他方法的固定路径，见 [`Route::also_at`]。
    #[must_use]
    pub fn also_at(mut self, paths: &'static [&'static str]) -> Self {
        self.also_at = paths;
        self
    }

    /// 不接受未声明的查询参数。
    #[must_use]
    pub fn closed_query(mut self) -> Self {
        self.spec.closed_query = true;
        self
    }

    /// 标记为根路径接口（路径不加 `API_V1_STR`）。
    #[must_use]
    pub fn root(mut self) -> Self {
        self.spec.root = true;
        self
    }
}

/// 处理函数可用的请求上下文：校验后的查询参数与鉴权得到的用户（`verify_token` 等无用户依赖时为
/// `None`）。
#[derive(Debug, Clone)]
pub struct Ctx {
    /// 查询参数。
    pub query: Query,
    /// 路径参数；只含 [`RouteSpec::path_params`] 声明的。
    pub path: Query,
    /// 当前用户。
    pub user: Option<UserRecord>,
}

impl Ctx {
    /// 当前用户（只在声明了用户依赖的路由上调用）。
    pub fn user(&self) -> Result<&UserRecord, ApiError> {
        self.user
            .as_ref()
            .ok_or_else(|| ApiError::internal(&"路由未声明用户依赖"))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Ctx {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or_else(|| ApiError::internal(&"路由未经登记中间件"))
    }
}

/// 只接受网页账号，渠道成员的内部账号为 403。
fn local(user: UserRecord, message: &'static str) -> Result<UserRecord, ApiError> {
    if user.is_local() {
        Ok(user)
    } else {
        Err(ApiError::forbidden(message))
    }
}

async fn run_guard(
    guard: Guard,
    parts: &mut Parts,
    state: &AppState,
) -> Result<Option<UserRecord>, ApiError> {
    Ok(match guard {
        Guard::Public => None,
        Guard::Token => {
            TokenAuth::from_request_parts(parts, state).await?;
            None
        }
        Guard::ApiToken => {
            ApiTokenAuth::from_request_parts(parts, state).await?;
            None
        }
        Guard::ResourceToken | Guard::PluginFile | Guard::ResourceSuperuser => {
            let ResourceToken(payload) = ResourceToken::from_request_parts(parts, state).await?;
            if guard == Guard::ResourceSuperuser && payload.super_user != Some(true) {
                return Err(ApiError::forbidden("用户权限不足"));
            }
            // 处理函数用 `Extension<TokenPayload>` 取得已核对的身份，不必再查一次用户。
            parts.extensions.insert(payload);
            None
        }
        Guard::ActiveUser => Some(CurrentActiveUser::from_request_parts(parts, state).await?.0),
        Guard::Superuser => Some(
            CurrentActiveSuperuser::from_request_parts(parts, state)
                .await?
                .0,
        ),
        Guard::Administrator => {
            let CurrentActiveSuperuser(user) =
                CurrentActiveSuperuser::from_request_parts(parts, state).await?;
            Some(local(user, "请使用 MoviePilot 系统管理员账号管理渠道授权")?)
        }
        Guard::LocalUser => {
            let CurrentActiveUser(user) =
                CurrentActiveUser::from_request_parts(parts, state).await?;
            Some(local(
                user,
                "请登录 MoviePilot 网页账号管理个人 MCP API 密钥",
            )?)
        }
        Guard::LocalSuperuser => {
            let CurrentActiveSuperuser(user) =
                CurrentActiveSuperuser::from_request_parts(parts, state).await?;
            Some(local(
                user,
                "请使用 MoviePilot 系统管理员账号管理用户 MCP API 密钥",
            )?)
        }
        Guard::ManageUser => Some(
            CurrentActiveManageUser::from_request_parts(parts, state)
                .await?
                .0,
        ),
        Guard::DownloadViewer => Some(
            CurrentDownloadViewer::from_request_parts(parts, state)
                .await?
                .0,
        ),
        Guard::Mcp => {
            let McpAccess(principal) = McpAccess::from_request_parts(parts, state).await?;
            parts.extensions.insert(principal);
            None
        }
        Guard::CookieCloud | Guard::CookieCloudUpdate => {
            crate::routes::servcookie::verify(
                state,
                &parts.headers,
                guard == Guard::CookieCloudUpdate,
            )?;
            None
        }
    })
}

/// 登记路由的中间件：方法核对（`HEAD` 不自动映射到 `GET`）、鉴权、查询参数校验。
pub async fn guard_layer(
    State((state, spec)): State<(AppState, Arc<RouteSpec>)>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() != spec.method {
        return method_not_allowed_response(std::slice::from_ref(&spec.method));
    }
    // 通配路径经 `also_at` 挂到能跨 `/` 的路径上时，段数可能不符。
    if !path_matches(&spec.full_path(state.api_prefix()), request.uri().path()) {
        return method_not_allowed(State(state), request).await;
    }
    let (mut parts, body) = request.into_parts();
    let user = match run_guard(spec.guard, &mut parts, &state).await {
        Ok(user) => user,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = crate::access::check(&spec, user.as_ref(), &mut parts, &state).await {
        return error.into_response();
    }
    let query = Query::from_query_string(parts.uri.query());
    let query = if spec.closed_query {
        query.validate_model(spec.query)
    } else {
        query.validate(spec.query)
    };
    let (path, mut issues) = if spec.path_params.is_empty() {
        (Query::default(), Vec::new())
    } else {
        let values = path_values(&spec.full_path(state.api_prefix()), parts.uri.path());
        Query::from_path(spec.path_params, &values)
    };
    let query = match query {
        Ok(query) if issues.is_empty() => query,
        Ok(_) => return ApiError::validation(issues).into_response(),
        Err(mut error) => {
            if let Some(found) = error.data.as_array_mut() {
                let invalid = issues.drain(..).map(ValidationIssue::into_json);
                found.splice(0..0, invalid);
            }
            return error.into_response();
        }
    };
    parts.extensions.insert(Ctx { query, path, user });
    let handled = next.run(Request::from_parts(parts, body));
    if !spec.writes() {
        return handled.await;
    }
    match tokio::spawn(handled.instrument(tracing::Span::current())).await {
        Ok(response) => response,
        Err(error) => ApiError::internal(&error).into_response(),
    }
}

/// 模板里各参数对应的路径段，百分号编码按 UTF-8 解开，无效字节换成替换字符（uvicorn 的处理）。
fn path_values(pattern: &str, path: &str) -> Vec<String> {
    pattern
        .split('/')
        .zip(path.split('/'))
        .filter(|(name, _)| name.starts_with('{') && name.ends_with('}'))
        .map(|(_, segment)| decode_path(segment))
        .collect()
}

/// 解开路径里的百分号编码；无效字节换成替换字符。
pub(crate) fn decode_path(text: &str) -> String {
    // 表单解码会把加号当作空格，先还原。
    let text = text.replace('+', "%2B").replace('&', "%26");
    form_urlencoded::parse(format!("={text}").as_bytes())
        .map(|(_, value)| value.into_owned())
        .next()
        .unwrap_or_default()
}

/// 两个路径模板是否只有参数名不同。
#[must_use]
pub fn same_shape(left: &str, right: &str) -> bool {
    let blank = |segment: &str| {
        let parameter = segment.starts_with('{') && segment.ends_with('}');
        if parameter && !segment.starts_with("{*") {
            "{}".to_owned()
        } else {
            segment.to_owned()
        }
    };
    left.split('/').map(blank).eq(right.split('/').map(blank))
}

/// 路径是否匹配声明（`{param}` 匹配一个非空段，末尾的 `{param:path}` 匹配余下全部内容）。
#[must_use]
pub fn path_matches(pattern: &str, path: &str) -> bool {
    if let Some((base, last)) = pattern.rsplit_once('/')
        && last.starts_with('{')
        && last.ends_with(":path}")
    {
        let depth = base.split('/').count();
        let head: Vec<&str> = path.split('/').take(depth).collect();
        return path.split('/').count() > depth && path_matches(base, &head.join("/"));
    }
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    pattern.len() == path.len()
        && pattern.iter().zip(&path).all(|(p, s)| {
            if p.starts_with('{') && p.ends_with('}') {
                !s.is_empty()
            } else {
                p == s
            }
        })
}

fn method_not_allowed_response(methods: &[Method]) -> Response {
    let mut response =
        ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response();
    let allow = methods
        .iter()
        .map(Method::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if let Ok(value) = HeaderValue::from_str(&allow) {
        response.headers_mut().insert(header::ALLOW, value);
    }
    response
}

/// 应用内全部路径（含 API 前缀）与方法，按登记顺序。
fn known_routes(state: &AppState) -> impl Iterator<Item = (String, Method)> + '_ {
    let prefix = state.api_prefix().to_owned();
    crate::routes::specs()
        .iter()
        .map(move |spec| (spec.full_path(&prefix), spec.method.clone()))
        .chain(
            ["/health/live", "/health/ready"]
                .into_iter()
                .map(|p| (p.to_owned(), Method::GET)),
        )
}

/// 405：路径存在但方法不支持（Starlette 取第一个路径匹配的路由的方法作 `Allow`）。
pub async fn method_not_allowed(State(state): State<AppState>, request: Request) -> Response {
    let path = request.uri().path();
    let methods: Vec<Method> = known_routes(&state)
        .find(|(pattern, _)| path_matches(pattern, path))
        .map(|(_, method)| vec![method])
        .unwrap_or_default();
    method_not_allowed_response(&methods)
}

/// 未匹配任何路由：先找插件自己登记的接口；末尾斜杠切换后能匹配则 307 重定向（Starlette `redirect_slashes`），否则 404。
pub async fn fallback(State(state): State<AppState>, request: Request) -> Response {
    let request = match crate::routes::plugin::dispatch(&state, request).await {
        Ok(response) => return response,
        Err(request) => request,
    };
    let path = request.uri().path();
    if path != "/" {
        let toggled = path
            .strip_suffix('/')
            .map_or_else(|| format!("{path}/"), str::to_owned);
        if known_routes(&state).any(|(pattern, _)| path_matches(&pattern, &toggled)) {
            let (parts, _) = request.into_parts();
            let client = client_info(state.trusted_proxies(), &parts.extensions, &parts.headers);
            let host = parts
                .headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("localhost");
            let query = parts
                .uri
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            let location = format!("{}://{host}{toggled}{query}", client.scheme);
            let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
            if let Ok(value) = HeaderValue::from_str(&location) {
                response.headers_mut().insert(header::LOCATION, value);
            }
            return response;
        }
    }
    ApiError::not_found("Not Found").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_shapes() {
        assert!(same_shape("/a/{x}/b", "/a/{y}/b"));
        assert!(!same_shape("/a/{x}", "/a/b"));
        assert!(!same_shape("/a/{x}", "/a/{*x}"));
        assert!(!same_shape("/a/{x}", "/a/{x}/"));
    }

    #[test]
    fn path_parameters_are_decoded_in_order() {
        assert_eq!(
            path_values("/a/{x}/b/{y}", "/a/1%2F2/b/%E4%B8%AD+%26%FF"),
            ["1/2", "中+&\u{fffd}"]
        );
        assert_eq!(path_values("/a/{x}", "/a/..%2f..&b=1"), ["../..&b=1"]);
    }

    #[test]
    fn path_patterns() {
        assert!(path_matches(
            "/api/v1/user/{username}",
            "/api/v1/user/admin"
        ));
        assert!(!path_matches("/api/v1/user/{username}", "/api/v1/user/"));
        assert!(path_matches("/api/v1/user/", "/api/v1/user/"));
        assert!(!path_matches("/api/v1/user/", "/api/v1/user"));
        assert!(path_matches("/rule/groups/{name:path}", "/rule/groups/a/b"));
        assert!(path_matches("/rule/groups/{name:path}", "/rule/groups/"));
        assert!(!path_matches("/rule/groups/{name:path}", "/rule/groups"));
    }
}
