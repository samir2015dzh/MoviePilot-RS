//! 整理队列接口（工单 #50、#51；Python `app/api/endpoints/transfer.py` 的 `/queue`、`/queue/page`）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /transfer/queue` | 令牌 | 先清理失活任务，再返回完整作业视图（`TransferJob` 列表，含完整 `MediaInfo`/`MetaInfo`/`FileItem` 转储；兼容分页） |
//! | `GET /transfer/queue/page` | 令牌 | 先清理外部接管后失去心跳的运行中任务（`TRANSFER_TASK_TIMEOUT`），再返回作业视图的受限窗口 |
//! | `DELETE /transfer/queue` | 管理用户 | 从队列撤下源文件；已在执行或不在队列里时登记一次性整理停止请求（路径为空时失败） |
//! | `DELETE /transfer/queue/all` | 管理用户 | 停止整个队列：取消全部未开始的任务，向运行中的任务发停止信号（官方版 v3.3.10 新增） |
//! | `GET /transfer/now` | `API_TOKEN` | 立即执行一轮下载器文件整理（#59，等待本轮扫描与入队完成后返回） |
//!
//! 整理工作流尚未注入（[`AppState::set_transfer_flow`]）时队列视为空。完整列表的模型投影见
//! [`mp_transfer_manual::schema::job`]。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{delete, get};
use mp_transfer_flow::queue::ClearedQueue;
use serde_json::json;

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::storage_files::parse_fileitem;

/// `GET /transfer/queue/page` 的查询参数（`COLLECTION_MAX_PAGE_SIZE` 为 200）。
const QUEUE_PAGE: &[Param] = &[
    Param::int_range("page", Some(1), None),
    Param::int_range("count", Some(1), Some(200)),
];

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/transfer/queue",
            Guard::Token,
            &[Param::PAGE, Param::COUNT],
            get(queue_list),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/transfer/queue/page",
            Guard::Token,
            QUEUE_PAGE,
            get(queue_page),
        ),
        route(
            Method::DELETE,
            "/transfer/queue",
            Guard::ManageUser,
            &[],
            delete(remove_queue),
        ),
        route(
            Method::DELETE,
            "/transfer/queue/all",
            Guard::ManageUser,
            &[],
            delete(clear_queue),
        ),
        route(
            Method::GET,
            "/transfer/now",
            Guard::ApiToken,
            &[],
            get(transfer_now),
        ),
    ]
}

/// `GET /transfer/now`：立即执行下载器文件整理（`TransferChain().process()`）。
async fn transfer_now(State(state): State<AppState>) -> Result<Response, ApiError> {
    if let Some(flow) = state.transfer_flow() {
        flow.process_downloader(None)
            .await
            .map_err(|error| ApiError::internal(&error))?;
    }
    Ok(response::ok(serde_json::Value::Null))
}

/// `GET /transfer/queue`：完整整理作业列表。
async fn queue_list(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let jobs = match state.transfer_flow() {
        Some(flow) => {
            let timeout = state.auth()?.settings().transfer_task_timeout;
            flow.queue_list(timeout)
        }
        None => Vec::new(),
    };
    let items = jobs.iter().map(mp_transfer_manual::schema::job).collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `GET /transfer/queue/page`：受限整理队列快照。
async fn queue_page(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let page = ctx.query.int("page").unwrap_or(1);
    let count = ctx.query.int("count").unwrap_or(100);
    let (items, total, pending) = match state.transfer_flow() {
        Some(flow) => {
            let timeout = state.auth()?.settings().transfer_task_timeout;
            let (items, total) = flow
                .queue_page(page, count, timeout)
                .map_err(|message| ApiError::internal(&message))?;
            (items, total, flow.unclaimed_pending().await)
        }
        None => (Vec::new(), 0, 0),
    };
    Ok(response::ok(json!({
        "items": items,
        "total": total,
        "pending_total": pending,
        "page": page,
        "count": count,
    })))
}

/// `DELETE /transfer/queue`：从整理队列删除任务并取消该路径的整理。
async fn remove_queue(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let item = parse_fileitem(&headers, &body)?;
    let withdrawn = match state.transfer_flow() {
        Some(flow) => flow.remove_from_queue(&item).await,
        None => false,
    };
    let Some(path) = item.path.clone().filter(|p| !p.is_empty()) else {
        return Ok(response::fail("文件路径为空"));
    };
    // 还没开始就撤下的任务不登记停止请求，否则同一文件下次整理一开始就会被取消。
    if !withdrawn {
        let service = state.auth()?;
        state.storage(&service).stops().stop_transfer(path);
    }
    Ok(response::reply(true, "", serde_json::Value::Null))
}

/// `DELETE /transfer/queue/all`：停止整个整理队列；等待人工复核的任务不受影响。
async fn clear_queue(State(state): State<AppState>) -> Result<Response, ApiError> {
    let cleared = match state.transfer_flow() {
        Some(flow) => flow
            .clear_queue()
            .await
            .map_err(|error| ApiError::internal(&error))?,
        None => ClearedQueue::default(),
    };
    let ClearedQueue {
        cancelled,
        stopping,
    } = cleared;
    let message = match (cancelled, stopping) {
        (0, 0) => "当前没有可停止的整理任务".to_owned(),
        (0, _) => format!("已向 {stopping} 个运行中整理任务发送停止信号"),
        (_, 0) => format!("已停止并清空 {cancelled} 个待整理任务"),
        _ => format!("已取消 {cancelled} 个待整理任务，并向 {stopping} 个运行中任务发送停止信号"),
    };
    Ok(response::reply(
        true,
        &message,
        json!({"cancelled": cancelled, "stopping": stopping}),
    ))
}
