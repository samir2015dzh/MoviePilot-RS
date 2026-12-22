//! 订阅搜索批次的进度与取消（工单 #75；Python `app/api/endpoints/subexecution.py` 的批次部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /subscribe/execution/batches` | 当前用户 | 最近更新的批次，`limit` 限制在 1–50 |
//! | `GET /subscribe/execution/batches/{batch_id}` | 当前用户 | 一个批次；不存在或无权查看时为 404 |
//! | `PUT /subscribe/execution/batches/{batch_id}/cancel` | 当前用户 | 取消批次；不存在、无权或已结束时 `success` 为假 |
//!
//! 管理员看全部；其他人只看得到所含订阅全部属于自己的批次。

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, put};
use mp_auth::service::AuthService;
use serde_json::Value;

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};

const PLAIN: CollectionMode = CollectionMode::Plain {
    page: None,
    count: None,
};
const DEFAULT_LIMIT: i64 = 10;
const MISSING: &str = "没有找到这次搜索，请刷新后重试";
const FINISHED: &str = "这次搜索已经结束，暂时无法停止";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const LIMIT: &[Param] = &[Param::int("limit")];
    let user = Guard::ActiveUser;
    vec![
        route(
            Method::GET,
            "/subscribe/execution/batches",
            user,
            LIMIT,
            get(list_batches),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/subscribe/execution/batches/{batch_id}",
            user,
            &[],
            get(read_batch),
        ),
        route(
            Method::PUT,
            "/subscribe/execution/batches/{batch_id}/cancel",
            user,
            &[],
            put(cancel_batch),
        ),
    ]
}

/// 当前用户可访问的订阅；管理员为 `None`，不限制。
async fn accessible_ids(
    state: &AppState,
    service: &Arc<AuthService>,
    ctx: &Ctx,
) -> Result<Option<HashSet<i64>>, ApiError> {
    let user = ctx.user()?;
    if user.is_superuser {
        return Ok(None);
    }
    let views = state
        .subscription_query(service)
        .list_public(Some(&user.name), None, None)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(Some(
        views
            .iter()
            .filter_map(|view| view.get("id").and_then(Value::as_i64))
            .collect(),
    ))
}

/// 当前用户可见的一个批次。
async fn visible_batch(
    state: &AppState,
    service: &Arc<AuthService>,
    ctx: &Ctx,
    batch_id: &str,
) -> Result<Option<Value>, ApiError> {
    let ids = accessible_ids(state, service, ctx).await?;
    AppState::execution_status(service)
        .get_batch(batch_id, ids.as_ref())
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// `GET /subscribe/execution/batches`：最近的搜索批次。
async fn list_batches(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let ids = accessible_ids(&state, &service, &ctx).await?;
    let limit = ctx.query.int("limit").unwrap_or(DEFAULT_LIMIT);
    let batches = AppState::execution_status(&service)
        .list_batches(ids.as_ref(), limit)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(response::collection(&ctx.query, PLAIN, batches, None))
}

/// `GET /subscribe/execution/batches/{batch_id}`：一个批次的进度。
async fn read_batch(
    State(state): State<AppState>,
    Path(batch_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    visible_batch(&state, &state.auth()?, &ctx, &batch_id)
        .await?
        .map(response::ok)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, MISSING))
}

/// `PUT /subscribe/execution/batches/{batch_id}/cancel`：取消批次。
async fn cancel_batch(
    State(state): State<AppState>,
    Path(batch_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    if visible_batch(&state, &service, &ctx, &batch_id)
        .await?
        .is_none()
    {
        return Ok(response::fail(MISSING));
    }
    let cancelled = state
        .search_queue(&service)
        .request_cancel(&batch_id)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(if cancelled {
        response::reply(true, "", Value::Null)
    } else {
        response::fail(FINISHED)
    })
}
