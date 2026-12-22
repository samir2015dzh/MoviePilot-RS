//! 手动搜索订阅（工单 #82；Python `app/api/endpoints/submaintenance.py` 的搜索部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET\|POST /subscribe/search` | 当前用户 | 搜索全部订阅中的订阅；普通用户只含自己的，可用 `type` 限定媒体类型 |
//! | `GET\|POST /subscribe/search/{subscribe_id}` | 当前用户 | 搜索一条订阅，允许已暂停的；不存在、无权访问或类型不符都是「订阅不存在」 |
//!
//! `GET` 为兼容入口。请求只写入搜索队列，随即在后台启动 `subscribe_search_queue` 定时任务执行；它正在运行时由在途
//! 的一轮接着处理。

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{get, post};
use mp_subscribe_search::SearchSubmission;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::subscribe::{MISSING, actor, path_int};
use crate::routes::transfer::{MEDIA_TYPES, media_type};

/// 一轮最多处理的任务数由目标数决定，见 `SubscriptionSearch::resume`。
const JOB: &str = "subscribe_search_queue";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const TYPE: &[Param] = &[Param::enumeration("type", MEDIA_TYPES, media_type)];
    let user = Guard::ActiveUser;
    let (all, one) = ("/subscribe/search", "/subscribe/search/{subscribe_id}");
    vec![
        route(Method::GET, all, user, TYPE, get(search_subscribes)),
        route(Method::POST, all, user, TYPE, post(search_subscribes)),
        route(Method::GET, one, user, TYPE, get(search_subscribe)),
        route(Method::POST, one, user, TYPE, post(search_subscribe)),
    ]
}

fn data(submission: &SearchSubmission) -> Value {
    json!({
        "batch_id": submission.batch_ids.first(),
        "batch_ids": submission.batch_ids,
        "target_count": submission.targets.len(),
        "queued_count": submission.queued,
        "ongoing_count": submission.ongoing,
        "single": submission.single,
    })
}

async fn submit(
    state: &AppState,
    ctx: &Ctx,
    subscribe_id: Option<i64>,
) -> Result<Response, ApiError> {
    let actor = actor(ctx)?;
    let service = state.auth()?;
    let submission = state
        .search_scheduler(&service)
        .submit(&actor, subscribe_id, ctx.query.str("type"))
        .await
        .map_err(|error| ApiError::internal(&error))?;
    let Some(submission) = submission else {
        return Ok(response::fail(MISSING));
    };
    if !submission.targets.is_empty()
        && let Some(scheduler) = state.scheduler().cloned()
    {
        // 搜索要逐页访问站点，不让请求等它结束
        let count = submission.targets.len();
        let kwargs = Map::from_iter([
            ("limit".to_owned(), json!(count)),
            ("manual_sids".to_owned(), json!(submission.targets)),
        ]);
        tokio::spawn(async move {
            scheduler.start(JOB, Some(kwargs)).await;
        });
    }
    Ok(response::reply(
        true,
        &submission.message(),
        data(&submission),
    ))
}

/// `GET|POST /subscribe/search`：搜索当前用户可管理的订阅。
async fn search_subscribes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    submit(&state, &ctx, None).await
}

/// `GET|POST /subscribe/search/{subscribe_id}`：搜索一条订阅。
async fn search_subscribe(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let subscribe_id = path_int("subscribe_id", &raw)?;
    submit(&state, &ctx, Some(subscribe_id)).await
}
