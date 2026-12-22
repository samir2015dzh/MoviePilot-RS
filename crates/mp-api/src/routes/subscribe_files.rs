//! `GET /subscribe/files/{subscribe_id}`：订阅相关的下载与媒体库文件（工单 #80）。
//!
//! 只展示当前用户可访问的订阅；不存在或属于其他用户时返回空明细，两种情况不作区分（与 Python 一致）。

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_subscribe::files;
use mp_subscribe::repository;

use crate::AppState;
use crate::registry::{self, Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::subscribe::{actor, internal};
use crate::subscribe_ports::ApiFileSources;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![route(
        Method::GET,
        "/subscribe/files/{subscribe_id}",
        Guard::ActiveUser,
        &[],
        get(subscribe_files),
    )]
}

async fn subscribe_files(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let subscribe_id = registry::path_int("subscribe_id", &raw)
        .map_err(|issue| ApiError::validation(vec![issue]))?;
    let actor = actor(&ctx)?;
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|error| ApiError::internal(&error))?;
    let found = repository::get(&mut conn, subscribe_id)
        .await
        .map_err(|error| internal(&error))?;
    drop(conn);
    let Some(subscribe) = found.filter(|row| actor.can_access(row.username.as_deref())) else {
        return Ok(response::ok(files::empty_info()));
    };
    let sources = ApiFileSources::compose(&state, &service).await?;
    let options = state.recognizer(&service).parse_options();
    let info = files::files_info(service.pool(), &subscribe, &sources, &options)
        .await
        .map_err(|error| internal(&error))?;
    Ok(response::ok(info))
}
