//! 日志、进度、重启与模块连接测试（工单 #92；Python `app/api/endpoints/system.py`、`module.py`）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /system/logging` | 资源令牌且为超级管理员 | `length=-1` 为倒序全文，否则为实时流 |
//! | `GET /system/logging/download/{name}` | 同上 | 主程序或一个插件的日志与滚动备份的 ZIP |
//! | `GET /system/logs/read` | 超级管理员 | 日志末尾的记录，可按级别与关键字筛选 |
//! | `GET /system/progress/{process_type}` | 资源令牌 | 进度快照的实时流 |
//! | `GET /system/restart` | 超级管理员 | 请求重启，见 [`crate::operations::RestartControl`] |
//! | `GET /system/moduletest/{moduleid}` | 令牌 | 模块连接测试，见 `module_test.rs` |
//!
//! 日志按原文输出，与 Python 一致，因此只对超级管理员开放；文件名的限制见 [`mp_log::LogPath`]。
//!
//! 与 Python 的差异：
//!
//! - 实时流每隔几秒重新核对令牌与权限，不再成立时结束（与订阅日志相同）；Python 只在建立连接时核对。
//! - 同时打开的连接有上限，超出时为 429。
//! - 全文与归档逐块生成，响应没有 `Content-Length`；归档内容超过约 3.5 GiB 时为 413。
//! - 读取失败的提示不含日志所在的绝对路径。

use std::io::Read as _;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use jiff::tz::TimeZone;
use mp_auth::service::AuthService;
use mp_core::pyjson;
use mp_log::{
    LogCursor, LogDirectory, LogPath, LogReadError, MAIN_LOG_FILE, OpenLog, ReversedLines,
    TailQuery, archive_name,
};
use mp_runtime::progress::ProgressHelper;
use serde_json::{Value, json};

use crate::extract::request_cookie;
use crate::live::{self, Feed, Piece};
use crate::operations::RESTART_UNSUPPORTED;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::subscribe_activity::no_store;
use crate::subscription_logs::events;
use crate::{AppState, module_test, zip};

const DEFAULT_LENGTH: i64 = 50;
const DEFAULT_TAIL: i64 = 200;
const MAX_TAIL: i64 = 1000;
const EVENT_STREAM: &str = "text/event-stream; charset=utf-8";
const PLAIN_TEXT: &str = "text/plain; charset=utf-8";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const LOGGING: &[Param] = &[Param::int("length"), Param::str("logfile")];
    const LOG_TAIL: &[Param] = &[
        Param::bounded_str("logfile", 255),
        Param::int_range("tail", Some(1), Some(MAX_TAIL)),
        Param::bounded_str("level", 64),
        Param::bounded_str("keyword", 200),
    ];
    vec![
        route(
            Method::GET,
            "/system/logging",
            Guard::ResourceSuperuser,
            LOGGING,
            get(logging),
        ),
        route(
            Method::GET,
            "/system/logging/download/{name}",
            Guard::ResourceSuperuser,
            &[],
            get(download),
        ),
        route(
            Method::GET,
            "/system/logs/read",
            Guard::Superuser,
            LOG_TAIL,
            get(read),
        ),
        route(
            Method::GET,
            "/system/progress/{process_type}",
            Guard::ResourceToken,
            &[],
            get(progress),
        ),
        route(
            Method::GET,
            "/system/restart",
            Guard::Superuser,
            &[],
            get(restart),
        ),
        route(
            Method::GET,
            "/system/moduletest/{moduleid}",
            Guard::Token,
            &[],
            get(module),
        ),
    ]
}

fn not_found() -> ApiError {
    ApiError::not_found("Not Found")
}

/// 在阻塞线程中读取日志。
async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, LogReadError> + Send + 'static,
) -> Result<Result<T, LogReadError>, ApiError> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// 单个订阅的日志可以先打开再等它产生。
fn may_appear_later(logfile: &str) -> bool {
    logfile
        .strip_prefix("subscriptions/")
        .and_then(|name| name.strip_suffix(".log"))
        .is_some_and(|id| {
            !id.is_empty() && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit())
        })
}

/// `GET /system/logging`：倒序全文或实时流。
async fn logging(
    State(state): State<AppState>,
    headers: HeaderMap,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let logfile = ctx.query.str("logfile").filter(|name| !name.is_empty());
    let logfile = logfile.unwrap_or(MAIN_LOG_FILE);
    let path = LogPath::parse(logfile).ok_or_else(not_found)?;
    let logs = LogDirectory::new(service.settings().log_path());
    let runtime = state.operations();
    let slot = runtime.log_streams.acquire()?;
    let opened = {
        let (logs, path) = (logs.clone(), path.clone());
        blocking(move || logs.open(&path)).await?
    };
    let length = ctx.query.int("length").unwrap_or(DEFAULT_LENGTH);
    if length == -1 {
        let file = match opened {
            Ok(Some(file)) => file,
            Ok(None) | Err(LogReadError::Refused) => return Err(not_found()),
            Err(LogReadError::Io(error)) => {
                return Ok(format!("读取日志文件失败: {error}").into_response());
            }
        };
        let lines = ReversedLines::new(file).map_err(|e| ApiError::internal(&e))?;
        let mut response = Response::new(live::blocks(lines, slot));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(PLAIN_TEXT));
        return Ok(response);
    }
    if matches!(opened, Ok(None) | Err(LogReadError::Refused)) && !may_appear_later(logfile) {
        return Err(not_found());
    }
    let feed = LogFeed {
        token: request_cookie(&headers, &service.cookie_name()),
        service,
        logs,
        path,
        cursor: LogCursor::from_slice(if length == 0 { DEFAULT_LENGTH } else { length }),
    };
    let stop = state.subscriptions().stop;
    let body = live::body(feed, runtime.timing, stop, Some(slot));
    let mut response = no_store(Response::new(body), EVENT_STREAM);
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

/// 一个日志文件的新增内容。
struct LogFeed {
    service: Arc<AuthService>,
    /// 建立连接时的资源令牌
    token: Option<String>,
    logs: LogDirectory,
    path: LogPath,
    cursor: LogCursor,
}

impl Feed for LogFeed {
    async fn allowed(&mut self) -> bool {
        self.service
            .verify_resource_token(self.token.as_deref())
            .await
            .is_ok_and(|user| user.super_user == Some(true))
    }

    async fn poll(&mut self) -> Piece {
        let (logs, path, mut cursor) = (self.logs.clone(), self.path.clone(), self.cursor);
        let read = tokio::task::spawn_blocking(move || {
            logs.follow(&path, &mut cursor).map(|lines| (lines, cursor))
        })
        .await;
        let error = match read {
            Ok(Ok((lines, cursor))) => {
                self.cursor = cursor;
                return Piece::More(events(&lines));
            }
            Ok(Err(LogReadError::Refused)) => self.path.name().to_owned(),
            Ok(Err(LogReadError::Io(error))) => error.to_string(),
            Err(error) => error.to_string(),
        };
        tracing::error!("日志读取异常: {error}");
        Piece::Last(format!("data: 日志读取异常: {error}\n\n"))
    }
}

/// `GET /system/logging/download/{name}`：日志归档。
async fn download(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let logs = LogDirectory::new(state.auth()?.settings().log_path());
    let slot = state.operations().log_streams.acquire()?;
    let safe_name = archive_name(&name);
    let files = match blocking(move || logs.collect(&name)).await? {
        Ok(files) if !files.is_empty() => files,
        Ok(_) | Err(LogReadError::Refused) => return Err(not_found()),
        Err(error) => return Err(ApiError::internal(&error)),
    };
    // 压缩后可能比原文略大，留出余量。
    if files.iter().map(|file| file.size).sum::<u64>() > u64::from(u32::MAX) / 8 * 7 {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "日志文件过大，无法打包下载",
        ));
    }
    let now = state.subscriptions().clock.now();
    let now = now.to_zoned_datetime(TimeZone::system()).datetime();
    let stem = format!("{safe_name}-logs-{}", now.strftime("%Y%m%d-%H%M%S"));
    let entries = files
        .into_iter()
        .map(|OpenLog { name, file, size }| (format!("{stem}/{name}"), file.take(size)))
        .collect();
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{stem}.zip\""))
        .map_err(|e| ApiError::internal(&e))?;
    let body = live::blocks(zip::Archive::new(entries, now), slot);
    let mut response = no_store(Response::new(body), "application/zip");
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

/// `GET /system/logs/read`：日志末尾的记录。
async fn read(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let requested = ctx.query.str("logfile").unwrap_or(MAIN_LOG_FILE);
    let logfile = mp_config::py_strip(requested).replace('\\', "/");
    if logfile.is_empty() {
        return Ok(response::fail("日志文件名不能为空"));
    }
    if logfile.starts_with('/') {
        return Ok(response::fail(
            "请提供相对于日志目录的日志文件名，例如 moviepilot.log 或 plugins/插件名.log",
        ));
    }
    let tail = ctx.query.int("tail").unwrap_or(DEFAULT_TAIL);
    let query = TailQuery {
        tail: usize::try_from(tail).unwrap_or_default(),
        levels: TailQuery::levels(ctx.query.str("level")),
        keyword: TailQuery::keyword(ctx.query.str("keyword")),
    };
    let found = match LogPath::parse(&logfile) {
        Some(path) => {
            let logs = LogDirectory::new(state.auth()?.settings().log_path());
            let query = query.clone();
            match blocking(move || logs.tail(&path, &query)).await? {
                Ok(found) => found,
                Err(LogReadError::Refused) => None,
                Err(error) => return Err(ApiError::internal(&error)),
            }
        }
        None => None,
    };
    let Some(found) = found else {
        return Ok(response::fail(&format!("日志文件不存在：{requested}")));
    };
    Ok(response::ok(json!({
        "logfile": logfile,
        "levels": query.levels,
        "keyword": query.keyword,
        "tail": tail,
        "scanned_bytes": found.scanned_bytes,
        "scan_truncated": found.scan_truncated,
        "matched_records": found.matched_records,
        "returned_records": found.returned_records,
        "result_truncated": found.result_truncated,
        "content": found.content,
    })))
}

/// `GET /system/progress/{process_type}`：进度快照的实时流，没有快照时为 `null`。
async fn progress(
    State(state): State<AppState>,
    Path(process_type): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let runtime = state.operations();
    let slot = runtime.progress_streams.acquire()?;
    let feed = ProgressFeed {
        token: request_cookie(&headers, &service.cookie_name()),
        service,
        progress: state
            .scheduler()
            .map(|scheduler| scheduler.progress_store().helper(process_type)),
    };
    let stop = state.subscriptions().stop;
    let mut response = Response::new(live::body(feed, runtime.timing, stop, Some(slot)));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(EVENT_STREAM));
    Ok(response)
}

/// 一个业务键的进度。
struct ProgressFeed {
    service: Arc<AuthService>,
    /// 建立连接时的资源令牌
    token: Option<String>,
    progress: Option<ProgressHelper>,
}

impl Feed for ProgressFeed {
    async fn allowed(&mut self) -> bool {
        self.service
            .verify_resource_token(self.token.as_deref())
            .await
            .is_ok()
    }

    async fn poll(&mut self) -> Piece {
        let snapshot = self.progress.as_ref().and_then(ProgressHelper::get);
        let snapshot = snapshot.map_or(Value::Null, Value::Object);
        Piece::More(format!("data: {}\n\n", pyjson::dumps_default(&snapshot)))
    }
}

/// `GET /system/restart`：请求重启；受理后先返回响应，再由进程走停机流程。
async fn restart(State(state): State<AppState>) -> Response {
    let control = state.operations().restart;
    if !control.can_restart() {
        return response::fail(RESTART_UNSUPPORTED);
    }
    let (success, message) = control.restart();
    response::reply(success, &message, Value::Null)
}

/// `GET /system/moduletest/{moduleid}`：运行一个模块的连接测试。
async fn module(
    State(state): State<AppState>,
    Path(module_id): Path<String>,
) -> Result<Response, ApiError> {
    let (success, message) = module_test::run(&state, &module_id).await?;
    Ok(response::reply(success, &message, Value::Null))
}

#[cfg(test)]
mod tests {
    use super::may_appear_later;

    #[test]
    fn only_numbered_subscription_logs_may_appear_later() {
        for name in ["subscriptions/1.log", "subscriptions/907.log"] {
            assert!(may_appear_later(name), "{name}");
        }
        for name in [
            "subscriptions/.log",
            "subscriptions/0.log",
            "subscriptions/01.log",
            "subscriptions/1a.log",
            "subscriptions/a/1.log",
            "subscriptions/1.log.log",
            "./subscriptions/1.log",
            "plugins/1.log",
        ] {
            assert!(!may_appear_later(name), "{name}");
        }
    }
}
