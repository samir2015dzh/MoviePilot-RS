//! 数据库备份管理（工单 #94；Python `app/api/endpoints/system.py` 的备份部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /system/database/backups` | 超管 | 列出备份，不校验内容 |
//! | `POST /system/database/backups` | 超管 | 立即备份；已有备份在执行时 409 |
//! | `POST /system/database/backups/{name}/verify` | 超管 | 校验归档 |
//! | `DELETE /system/database/backups/{name}` | 超管 | 删除一个备份 |
//!
//! 没有下载与还原接口：还原只在命令行 `moviepilot database restore <文件名> --confirm`。失败原因只写日志，响应里不带
//! 宿主目录与工具输出。备份在独立任务里执行，请求中途断开不影响它。

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use mp_maintenance::backup::{BackupArtifact, BackupError};
use serde_json::{Value, json};
use tracing::error;

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};

const NAME: &[Param] = &[Param::required_str("name")];

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    let admin = Guard::Superuser;
    vec![
        route(
            Method::GET,
            "/system/database/backups",
            admin,
            const { &[Param::PAGE, Param::COUNT] },
            get(list),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/system/database/backups",
            admin,
            &[],
            post(create),
        ),
        route(
            Method::POST,
            "/system/database/backups/{name}/verify",
            admin,
            &[],
            post(verify),
        )
        .path_params(NAME),
        route(
            Method::DELETE,
            "/system/database/backups/{name}",
            admin,
            &[],
            delete(remove),
        )
        .path_params(NAME),
    ]
}

/// `GET /system/database/backups`。
async fn list(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let database = state.database(&service);
    let artifacts = database.backup.list().await.map_err(|error| {
        error!("读取数据库备份列表失败：{error}");
        server_error("读取数据库备份列表失败，请查看日志")
    })?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        artifacts.iter().map(artifact_json).collect(),
        None,
    ))
}

/// `POST /system/database/backups`。
async fn create(State(state): State<AppState>, _ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let database = state.database(&service);
    let result = tokio::spawn(async move { database.backup.create().await })
        .await
        .map_err(|error| BackupError::Failed(error.to_string()))
        .flatten();
    match result {
        Ok(artifact) => Ok(response::ok(artifact_json(&artifact))),
        Err(error @ BackupError::InProgress) => {
            Err(ApiError::new(StatusCode::CONFLICT, error.to_string()))
        }
        Err(error) => {
            error!("创建数据库备份失败：{error}");
            Err(server_error("创建数据库备份失败，请查看日志"))
        }
    }
}

/// `POST /system/database/backups/{name}/verify`。
async fn verify(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let name = ctx.path.str("name").unwrap_or_default();
    let service = state.auth()?;
    let database = state.database(&service);
    let check = database
        .backup
        .verify(name)
        .await
        .map_err(|error| name_error(name, "校验", &error))?;
    Ok(response::ok(
        json!({"valid": check.valid, "method": check.method}),
    ))
}

/// `DELETE /system/database/backups/{name}`。
async fn remove(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let name = ctx.path.str("name").unwrap_or_default();
    let service = state.auth()?;
    let database = state.database(&service);
    database
        .backup
        .delete(name)
        .await
        .map_err(|error| name_error(name, "删除", &error))?;
    Ok(response::ok(Value::Null))
}

fn server_error(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn name_error(name: &str, action: &str, error: &BackupError) -> ApiError {
    match error {
        BackupError::Invalid(_) => ApiError::bad_request("数据库备份文件名无效"),
        BackupError::NotFound(_) => ApiError::not_found("数据库备份不存在"),
        error => {
            error!("{action}数据库备份失败：{name:?}：{error}");
            server_error(format!("{action}数据库备份失败，请查看日志"))
        }
    }
}

/// 备份摘要，不含宿主路径。
fn artifact_json(artifact: &BackupArtifact) -> Value {
    json!({
        "name": artifact.name,
        "db_type": artifact.db_type,
        "created_at": artifact.created_at_text(),
        "size": artifact.size,
    })
}
