//! HTTP 接口层：axum 路由。
//!
//! - 健康探针 `/health/live`、`/health/ready`（与 Python 版一致）。
//! - `{API_V1_STR}/login`、`/mfa`、`/auth` 认证接口（#27），见 [`routes`]。
//! - 统一响应与错误格式见 [`response`]；可复用的鉴权提取器见 [`extract`]。
//!
//! # 认证接口（#27）
//!
//! | 路径（`{API_V1_STR}` 下） | Python | 说明 |
//! |---|---|---|
//! | `POST /login/access-token` | `login.py` | 表单（multipart 或 urlencoded）密码 + OTP 登录，原样返回 `Token` 并写资源令牌 Cookie |
//! | `GET/POST /login/initialization` | `login.py` | 首次初始化状态与创建首个超级管理员 |
//! | `/mfa/otp/{generate,verify,disable}` | `mfa.py` | OTP 绑定与关闭 |
//! | `/mfa/passkey/{register,authenticate}/{start,finish}`、`list`、`delete` | `mfa.py` | 通行密钥 |
//! | `GET /auth/providers`、`POST /auth/exchange` | `auth.py` | 登录方式发现；票据兑换（无插件，固定 401） |
//!
//! 业务接口用 [`extract`] 里的提取器声明鉴权（对应 `FastAPI` 的 `Depends(...)`）；依赖写入的响应头
//! 由 [`extract::response_header_layer`] 合并，[`router`] 已挂好。
//!
//! 与 Python 版的差异：
//! - 422 的 `message` 按 pydantic 英文文案生成，覆盖本模块用到的错误类型；JSON 语法错误的位置是
//!   按 serde 行列号换算的近似值。
//! - 初始化密码复杂度正则里的 `\d` 只认 ASCII 数字（Python 还认其他文字的十进制数字）。
//! - 反向代理头按 uvicorn 默认的 `proxy_headers` 语义处理（见 [`proxy`]），受信代理同样取自
//!   `FORWARDED_ALLOW_IPS`；`ip_network` 的掩码写法（`10.0.0.0/255.0.0.0`）与 IPv6 区域 ID 按字面量处理。

pub mod extract;
pub mod proxy;
pub mod response;
pub mod routes;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use mp_auth::service::AuthService;
use serde_json::json;

use crate::response::ApiError;

/// 应用就绪状态，启动流程完成后置为就绪。
#[derive(Debug, Default)]
pub struct Health {
    ready: AtomicBool,
}

impl Health {
    /// 标记应用已可以接收流量。
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// 应用是否已可以接收流量。
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

/// 路由共享状态。认证服务在数据库就绪后才注入；之前访问业务接口返回 503。
#[derive(Debug, Clone)]
pub struct AppState {
    health: Arc<Health>,
    auth: Arc<OnceLock<Arc<AuthService>>>,
    api_prefix: Arc<str>,
    proxies: Arc<proxy::TrustedHosts>,
}

impl AppState {
    /// 新建状态；`api_prefix` 为 `API_V1_STR`（如 `/api/v1`）。受信代理取自环境变量
    /// `FORWARDED_ALLOW_IPS`（见 [`proxy`]）。
    #[must_use]
    pub fn new(health: Arc<Health>, api_prefix: &str) -> Self {
        Self {
            health,
            auth: Arc::new(OnceLock::new()),
            api_prefix: Arc::from(api_prefix.trim_end_matches('/')),
            proxies: Arc::new(proxy::TrustedHosts::from_env()),
        }
    }

    /// 替换受信代理列表。
    #[must_use]
    pub fn with_trusted_proxies(mut self, proxies: proxy::TrustedHosts) -> Self {
        self.proxies = Arc::new(proxies);
        self
    }

    /// 受信代理列表。
    #[must_use]
    pub fn trusted_proxies(&self) -> &proxy::TrustedHosts {
        &self.proxies
    }

    /// 注入认证服务（只生效一次）。
    pub fn set_auth(&self, service: Arc<AuthService>) {
        let _ = self.auth.set(service);
    }

    /// 认证服务；尚未注入时为 503（Python “认证服务尚未初始化”）。
    pub fn auth(&self) -> Result<Arc<AuthService>, ApiError> {
        self.auth.get().cloned().ok_or_else(ApiError::not_ready)
    }

    /// 就绪状态。
    #[must_use]
    pub fn health(&self) -> &Arc<Health> {
        &self.health
    }
}

impl FromRef<AppState> for Arc<Health> {
    fn from_ref(state: &AppState) -> Self {
        state.health.clone()
    }
}

/// 构建应用路由。
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .nest("/login", routes::login::router())
        .nest("/mfa", routes::mfa::router())
        .nest("/auth", routes::auth::router());
    let prefix = state.api_prefix.to_string();
    let app = Router::new()
        .route("/health/live", get(liveness))
        .route("/health/ready", get(readiness));
    let app = if prefix.is_empty() {
        app.merge(api)
    } else {
        app.nest(&prefix, api)
    };
    app.layer(axum::middleware::from_fn(extract::response_header_layer))
        .with_state(state)
}

/// 与 Python 版 `liveness` 一致：不访问外部依赖，固定返回 alive。
async fn liveness() -> impl IntoResponse {
    Json(json!({ "status": "alive" }))
}

/// 与 Python 版 `readiness` 一致：就绪时 200 与 ready，否则 503 与 `not_ready`。
async fn readiness(State(health): State<Arc<Health>>) -> impl IntoResponse {
    if health.is_ready() {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready" })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn call(app: Router, path: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn liveness_is_always_alive() {
        let (status, body) = call(
            router(AppState::new(Arc::default(), "/api/v1")),
            "/health/live",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "alive" }));
    }

    #[tokio::test]
    async fn readiness_follows_health_state() {
        let health = Arc::new(Health::default());
        let state = AppState::new(health.clone(), "/api/v1");
        let (status, body) = call(router(state.clone()), "/health/ready").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({ "status": "not_ready" }));

        health.mark_ready();
        let (status, body) = call(router(state), "/health/ready").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "ready" }));
    }

    #[test]
    fn health_routes_match_contract() {
        let openapi: serde_json::Value =
            serde_json::from_str(include_str!("../../../contracts/openapi/openapi.json")).unwrap();
        for path in ["/health/live", "/health/ready"] {
            assert!(
                openapi["paths"][path]["get"].is_object(),
                "契约里缺少 {path}"
            );
        }
    }
}
