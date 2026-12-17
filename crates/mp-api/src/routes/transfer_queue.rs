//! 整理队列接口（工单 #50；Python `app/api/endpoints/transfer.py` 的 `/queue`、`/queue/page`）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /transfer/queue/page` | 令牌 | 先清理外部接管后失去心跳的运行中任务（`TRANSFER_TASK_TIMEOUT`），再返回作业视图的受限窗口 |
//! | `DELETE /transfer/queue` | 管理用户 | 从作业视图移除源文件，并登记一次性整理停止请求（路径为空时失败） |
//!
//! 整理工作流尚未注入（[`AppState::set_transfer_flow`]）时队列视为空。完整的 `GET /transfer/queue`
//! （`TransferJob` 列表，含完整 `MediaInfo`/`MetaInfo` 序列化）未实现：作业视图只保留队列页面需要的
//! 媒体摘要。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{delete, get};
use serde_json::json;

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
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
    ]
}

/// `GET /transfer/queue/page`：受限整理队列快照。
async fn queue_page(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let page = ctx.query.int("page").unwrap_or(1);
    let count = ctx.query.int("count").unwrap_or(100);
    let (items, total) = match state.transfer_flow() {
        Some(flow) => {
            let timeout = state.auth()?.settings().transfer_task_timeout;
            flow.queue_page(page, count, timeout)
                .map_err(|message| ApiError::internal(&message))?
        }
        None => (Vec::new(), 0),
    };
    Ok(response::ok(json!({
        "items": items,
        "total": total,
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
    if let Some(flow) = state.transfer_flow() {
        flow.remove_from_queue(&item);
    }
    let Some(path) = item.path.clone().filter(|p| !p.is_empty()) else {
        return Ok(response::fail("文件路径为空"));
    };
    let service = state.auth()?;
    state.storage(&service).stops().stop_transfer(path);
    Ok(response::reply(true, "", serde_json::Value::Null))
}
