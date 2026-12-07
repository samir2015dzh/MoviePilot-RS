//! HTTP 接口层：axum 路由。目前只有与 Python 版一致的健康探针。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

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

/// 构建应用路由。
pub fn router(health: Arc<Health>) -> Router {
    Router::new()
        .route("/health/live", get(liveness))
        .route("/health/ready", get(readiness))
        .with_state(health)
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
        let (status, body) = call(router(Arc::default()), "/health/live").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "alive" }));
    }

    #[tokio::test]
    async fn readiness_follows_health_state() {
        let health = Arc::new(Health::default());
        let (status, body) = call(router(health.clone()), "/health/ready").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({ "status": "not_ready" }));

        health.mark_ready();
        let (status, body) = call(router(health), "/health/ready").await;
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
