//! 媒体数据源（Python `app/api/endpoints/media.py`）。分类相关的 `/media/category`、
//! `/media/category/config` 与 `/media/classification/*` 见 [`super::classification`]。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use serde_json::Value;

use crate::AppState;
use crate::catalog;
use crate::query::PAGINATION;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::system::module_states;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/media/source",
            Guard::Token,
            PAGINATION,
            get(source),
        )
        .collection(CollectionMode::Optional),
    ]
}

/// `GET /media/source`：启用模块提供的内置媒体来源（插件来源尚未移植）。
async fn source(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let active: Vec<String> = module_states(&service)
        .await?
        .into_iter()
        .filter(|module| module.active)
        .filter_map(|module| module.spec["id"].as_str().map(str::to_owned))
        .collect();
    let modules = catalog::builtin_media_source_modules();
    let items: Vec<Value> = catalog::builtin_media_sources()
        .iter()
        .filter(|source| {
            source["media_source"]
                .as_str()
                .and_then(|key| modules.get(key))
                .and_then(Value::as_str)
                .is_some_and(|module| active.iter().any(|id| id == module))
        })
        .cloned()
        .collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}
