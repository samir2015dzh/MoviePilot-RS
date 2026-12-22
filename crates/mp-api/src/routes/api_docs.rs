//! 接口文档（工单 #96；Python `app/adapters/web/docs.py`）。
//!
//! | 接口 | 说明 |
//! |---|---|
//! | `GET {API_V1_STR}/openapi.json` | `OpenAPI` 文档 |
//! | `GET /docs`、`/docs/oauth2-redirect`、`/redoc` | Swagger UI、它的 `OAuth2` 回调页与 `ReDoc`，页面脚本取自外部 CDN |
//!
//! 由 `API_DOCS_ENABLE` 控制，默认关闭，每次请求读取，修改后立即生效；关闭时一律 404。开放时不需要登录，与 Python 相同。
//!
//! 文档只列已经实现的接口（见 [`crate::api_docs`]），与 Python 一样不列兼容入口、健康探针和文档接口自身。
//!
//! 与 Python 的差异：
//! - 项目名与接口前缀写进页面时转义（Python 原样拼接，项目名里的标记会被浏览器执行）；
//! - 修改 `PROJECT_NAME` 后标题立即更新（Python 在启动时确定）。

use axum::extract::State;
use axum::http::{HeaderValue, Method, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;

use crate::AppState;
use crate::api_docs;
use crate::registry::{Guard, Route, route};
use crate::response::ApiError;

const OPENAPI_PATH: &str = "/openapi.json";
const REDIRECT_PATH: &str = "/docs/oauth2-redirect";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    let public = |path, handler| route(Method::GET, path, Guard::Public, &[], handler);
    vec![
        public(OPENAPI_PATH, get(openapi)),
        public("/docs", get(swagger)).root(),
        public(REDIRECT_PATH, get(redirect)).root(),
        public("/redoc", get(redoc)).root(),
    ]
}

/// 开放时返回项目名，否则 404。
fn project_name(state: &AppState) -> Result<String, ApiError> {
    let service = state.auth()?;
    let settings = service.settings();
    if settings.api_docs_enable {
        Ok(settings.project_name.clone())
    } else {
        Err(ApiError::not_found("Not Found"))
    }
}

async fn openapi(State(state): State<AppState>) -> Result<Response, ApiError> {
    let title = project_name(&state)?;
    let (length, body) = api_docs::openapi(state.api_prefix(), &title)
        .map_err(|error| ApiError::internal(&error))?;
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        ),
        (header::CONTENT_LENGTH, HeaderValue::from(length)),
    ];
    Ok((headers, body).into_response())
}

async fn swagger(State(state): State<AppState>) -> Result<Html<String>, ApiError> {
    let title = project_name(&state)?;
    let openapi = format!("{}{OPENAPI_PATH}", state.api_prefix());
    Ok(Html(api_docs::swagger(&title, &openapi, REDIRECT_PATH)))
}

async fn redirect(State(state): State<AppState>) -> Result<Html<&'static str>, ApiError> {
    project_name(&state)?;
    Ok(Html(api_docs::OAUTH2_REDIRECT))
}

async fn redoc(State(state): State<AppState>) -> Result<Html<String>, ApiError> {
    let title = project_name(&state)?;
    let openapi = format!("{}{OPENAPI_PATH}", state.api_prefix());
    Ok(Html(api_docs::redoc(&title, &openapi)))
}
