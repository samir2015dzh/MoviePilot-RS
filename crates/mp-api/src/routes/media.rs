//! 媒体数据源与分类（Python `app/api/endpoints/media.py`、`classification.py`）。
//!
//! 分类策略取系统配置 `MediaClassificationPolicy` 的 `active`。Python 版启动时会在缺少该配置时发布
//! 默认策略（revision 1）；Rust 版只读不写，缺少时直接返回内置默认策略（revision 0）。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_auth::service::AuthService;
use serde_json::{Value, json};

use crate::AppState;
use crate::catalog;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::system::module_states;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const TEMPLATE: &[Param] = &[Param::str("template")];
    vec![
        route(
            Method::GET,
            "/media/source",
            Guard::Token,
            PAGINATION,
            get(source),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/media/category",
            Guard::Token,
            &[],
            get(category),
        ),
        route(
            Method::GET,
            "/media/classification/policy",
            Guard::ActiveUser,
            TEMPLATE,
            get(policy),
        ),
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

/// 当前活动分类策略。
pub async fn active_policy(service: &AuthService) -> Result<Value, ApiError> {
    let stored = crate::store::system_config(service.pool(), "MediaClassificationPolicy").await?;
    Ok(match stored.get("active") {
        Some(active @ Value::Object(_)) => active.clone(),
        _ => catalog::default_classification_policy().clone(),
    })
}

/// `GET /media/category`：按策略顺序列出启用的电影、电视剧分类名称。
async fn category(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let policy = active_policy(&service).await?;
    let mut movies: Vec<Value> = Vec::new();
    let mut tv: Vec<Value> = Vec::new();
    for item in policy["categories"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
    {
        if item["enabled"] != true {
            continue;
        }
        let target = match item["media_type"].as_str() {
            Some("电影") => &mut movies,
            Some("电视剧") => &mut tv,
            _ => continue,
        };
        if !target.contains(&item["name"]) {
            target.push(item["name"].clone());
        }
    }
    Ok(response::ok(json!({ "电影": movies, "电视剧": tv })))
}

/// `GET /media/classification/policy`：活动策略，或 `?template=default` 的内置默认策略。
async fn policy(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    match ctx.query.str("template") {
        Some("default") => Ok(response::ok(
            catalog::default_classification_policy().clone(),
        )),
        Some(_) => Err(ApiError::bad_request("不支持的分类策略模板")),
        None => {
            let service = state.auth()?;
            Ok(response::ok(active_policy(&service).await?))
        }
    }
}
