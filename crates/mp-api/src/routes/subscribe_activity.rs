//! 单个订阅的业务活动与执行日志（工单 #78；Python `app/api/endpoints/subexecution.py` 的活动与日志部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /subscribe/{subscription_id}/activity` | 当前用户 | 按游标分页的活动概要，可按类型与时间筛选 |
//! | `GET /subscribe/{subscription_id}/activity/{event_id}` | 当前用户 | 一条活动的完整明细 |
//! | `GET /subscribe/{subscription_id}/logs` | 资源令牌 | `length=-1` 为倒序全文，否则为实时流 |
//! | `GET /subscribe/{subscription_id}/logs/download` | 资源令牌 | 当前日志与滚动备份的 ZIP |
//!
//! 管理员看全部；其他人只看得到自己的订阅，不存在与无权查看都是 404。`history` 为真时编号按订阅历史解释。
//! 日志文件只由订阅编号确定，请求里没有路径参数，读取方式见 [`mp_log::ScopedLogReader`]。日志按原文输出，
//! 与 Python 一致。
//!
//! 与 Python 的差异：换算到 UTC 后超出公元 1 至 9999 年的筛选时间返回 422（Python 为 500）。

use std::io;
use std::time::Instant;

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use jiff::civil::DateTime;
use jiff::{SignedDuration, tz::TimeZone};
use mp_auth::token::TokenPayload;
use mp_log::{LogCursor, LogFile, LogReadError, ScopedLogReader};
use mp_subscribe::activity::{
    self, ActivityQuery, ActivityScope, SubscriptionActivity, activity_time,
};
use mp_subscribe::scope::LOG_CATEGORY;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::extract::request_cookie;
use crate::query::{Param, Pattern};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::subscription_logs::{LogStream, authorize};
use crate::zip;

const DEFAULT_ACTIVITY_LIMIT: i64 = 30;
const DEFAULT_LOG_LENGTH: i64 = 100;
/// 列表保留的明细，其余在详情里读取。
const SUMMARY_DETAILS: [&str; 4] = ["reason", "retry_at", "phase", "changes"];
/// 没有日志时归档里的说明。
const EMPTY_LOG: &str = "暂无执行日志，下一次搜索或 RSS 匹配后开始记录。";

const KIND: Pattern = Pattern {
    source: "^(created|updated|status|completed|refresh|search)$",
    matches: |text| {
        matches!(
            text,
            "created" | "updated" | "status" | "completed" | "refresh" | "search"
        )
    },
};
const EVENT_ID: Pattern = Pattern {
    source: "^[a-zA-Z0-9_-]{1,64}$",
    matches: |text| {
        (1..=64).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    },
};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const ID: Param = Param::int_range("subscription_id", Some(1), None);
    const LOG_ID: &[Param] = &[Param::positive_int("subscription_id")];
    const ACTIVITY: &[Param] = &[
        Param::bool("history"),
        Param::matched("kind", KIND),
        Param::int_range("days", Some(1), Some(365)),
        Param::datetime("since"),
        Param::datetime("until"),
        Param::matched("before", EVENT_ID),
        Param::int_range("limit", Some(1), Some(100)),
    ];
    vec![
        route(
            Method::GET,
            "/subscribe/{subscription_id}/activity",
            Guard::ActiveUser,
            ACTIVITY,
            get(list_activity),
        )
        .path_params(const { &[ID] }),
        route(
            Method::GET,
            "/subscribe/{subscription_id}/activity/{event_id}",
            Guard::ActiveUser,
            const { &[Param::bool("history")] },
            get(read_activity),
        )
        .path_params(const { &[ID, Param::matched("event_id", EVENT_ID)] }),
        route(
            Method::GET,
            "/subscribe/{subscription_id}/logs",
            Guard::ResourceToken,
            const { &[Param::int_range("length", Some(-1), Some(600))] },
            get(read_logs),
        )
        .path_params(LOG_ID),
        route(
            Method::GET,
            "/subscribe/{subscription_id}/logs/download",
            Guard::ResourceToken,
            &[],
            get(download_logs),
        )
        .path_params(LOG_ID),
    ]
}

fn subscription_id(ctx: &Ctx) -> i64 {
    ctx.path.int("subscription_id").unwrap_or_default()
}

/// 当前用户对目标订阅或订阅历史的访问范围。
fn scope(ctx: &Ctx) -> Result<ActivityScope<'_>, ApiError> {
    let user = ctx.user()?;
    Ok(ActivityScope {
        subscription_id: subscription_id(ctx),
        history: ctx.query.bool("history").unwrap_or(false),
        username: &user.name,
        is_superuser: user.is_superuser,
    })
}

fn unprocessable(message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// 开始时间的筛选范围，均为 UTC 毫秒文本。
fn period(state: &AppState, ctx: &Ctx) -> Result<(Option<String>, Option<String>), ApiError> {
    let days = ctx.query.int("days");
    let (since, until) = match (ctx.query.datetime("since"), ctx.query.datetime("until")) {
        (None, None) => {
            let since = days.map(|days| {
                let now = state.subscriptions().clock.now();
                let since = now.checked_sub(SignedDuration::from_hours(days * 24));
                activity_time(since.unwrap_or(now))
            });
            return Ok((since, None));
        }
        (Some(since), Some(until)) if days.is_none() => (since, until),
        _ => {
            return Err(unprocessable(
                "起始时间和截止时间必须成对提供，且不能与最近天数同时使用",
            ));
        }
    };
    let (Some(since), Some(until)) = (since.utc(), until.utc()) else {
        return Err(unprocessable("起始时间和截止时间必须包含时区"));
    };
    let (Ok(since), Ok(until)) = (since, until) else {
        return Err(unprocessable("起始时间和截止时间超出范围"));
    };
    if until <= since {
        return Err(unprocessable("截止时间必须晚于起始时间"));
    }
    Ok((Some(utc_text(since)), Some(utc_text(until))))
}

/// Python `isoformat(timespec="milliseconds")`，与活动时间同一格式。
fn utc_text(utc: DateTime) -> String {
    format!(
        "{}.{:03}+00:00",
        utc.strftime("%Y-%m-%dT%H:%M:%S"),
        utc.millisecond()
    )
}

/// 响应里的一条活动；归属键与内部跟踪数据不外传。
fn event_value(event: &SubscriptionActivity, details: &Map<String, Value>, loaded: bool) -> Value {
    json!({
        "event_id": event.event_id,
        "kind": event.kind,
        "source": event.source,
        "status": event.status,
        "started_at": event.started_at,
        "finished_at": event.finished_at,
        "counts": event.counts,
        "details": details,
        "details_loaded": loaded,
    })
}

/// `GET /subscribe/{subscription_id}/activity`：一页活动概要。
async fn list_activity(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let (since, until) = period(&state, &ctx)?;
    let query = ActivityQuery {
        kind: ctx.query.str("kind"),
        since: since.as_deref(),
        until: until.as_deref(),
        before: ctx.query.str("before"),
    };
    let limit = ctx.query.int("limit").unwrap_or(DEFAULT_ACTIVITY_LIMIT);
    let limit = usize::try_from(limit).unwrap_or_default();
    let mut conn = state
        .auth()?
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let (events, next) = activity::list_accessible(&mut conn, &scope(&ctx)?, &query, limit)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(|| ApiError::not_found("订阅不存在或无权查看"))?;
    let items: Vec<Value> = events
        .iter()
        .map(|event| {
            let details = event
                .details
                .iter()
                .filter(|(name, _)| SUMMARY_DETAILS.contains(&name.as_str()))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            event_value(event, &details, false)
        })
        .collect();
    Ok(response::ok(json!({
        "items": items,
        "next_cursor": next,
        "supports_date_filter": true,
    })))
}

/// `GET /subscribe/{subscription_id}/activity/{event_id}`：一条活动的完整明细。
async fn read_activity(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let event_id = ctx.path.str("event_id").unwrap_or_default();
    let mut conn = state
        .auth()?
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let event = activity::get_accessible(&mut conn, &scope(&ctx)?, event_id)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(|| ApiError::not_found("活动不存在或无权查看"))?;
    Ok(response::ok(event_value(&event, &event.details, true)))
}

fn reader(state: &AppState, subscription_id: i64) -> Result<ScopedLogReader, ApiError> {
    let root = state.auth()?.settings().log_path();
    ScopedLogReader::new(root, LOG_CATEGORY, subscription_id).map_err(|e| ApiError::internal(&e))
}

/// 在阻塞线程中读取日志。拒绝读取的（符号链接等）当作没有日志，与 Python 一致。
async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> Result<Option<T>, LogReadError> + Send + 'static,
) -> Result<Option<T>, ApiError> {
    match tokio::task::spawn_blocking(read).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(LogReadError::Refused)) => Ok(None),
        Ok(Err(error)) => Err(ApiError::internal(&error)),
        Err(error) => Err(ApiError::internal(&error)),
    }
}

fn no_store(mut response: Response, content_type: &'static str) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `GET /subscribe/{subscription_id}/logs`：倒序全文或实时流。
async fn read_logs(
    State(state): State<AppState>,
    Extension(user): Extension<TokenPayload>,
    headers: HeaderMap,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let subscription_id = subscription_id(&ctx);
    authorize(&state, &service, subscription_id, &user).await?;
    let reader = reader(&state, subscription_id)?;
    let length = ctx.query.int("length").unwrap_or(DEFAULT_LOG_LENGTH);
    if length == -1 {
        let text = blocking(move || reader.read()).await?.unwrap_or_default();
        let lines: Vec<&str> = text.split('\n').rev().collect();
        let response = lines.join("\n").into_response();
        return Ok(no_store(response, "text/plain; charset=utf-8"));
    }
    let runtime = state.subscriptions();
    let stream = LogStream {
        token: request_cookie(&headers, &service.cookie_name()),
        state,
        service,
        subscription_id,
        reader,
        cursor: LogCursor::from_tail(usize::try_from(length).unwrap_or_default().max(1)),
        timing: runtime.logs,
        stop: runtime.stop,
        checked: Instant::now(),
        started: false,
    };
    let mut response = no_store(stream.into_response(), "text/event-stream; charset=utf-8");
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

/// `GET /subscribe/{subscription_id}/logs/download`：日志归档。
async fn download_logs(
    State(state): State<AppState>,
    Extension(user): Extension<TokenPayload>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let subscription_id = subscription_id(&ctx);
    authorize(&state, &state.auth()?, subscription_id, &user).await?;
    let reader = reader(&state, subscription_id)?;
    let mut files = blocking(move || reader.collect().map(Some))
        .await?
        .unwrap_or_default();
    if files.is_empty() {
        files.push(LogFile {
            name: "README.txt".to_owned(),
            content: EMPTY_LOG.as_bytes().to_vec(),
        });
    }
    let now = state
        .subscriptions()
        .clock
        .now()
        .to_zoned_datetime(TimeZone::system())
        .datetime();
    let stem = format!(
        "subscriptions-{subscription_id}-logs-{}",
        now.strftime("%Y%m%d-%H%M%S")
    );
    let directory = stem.clone();
    let archive = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
        zip::archive(
            files.iter().map(|file| {
                (
                    format!("{directory}/{}", file.name),
                    file.content.as_slice(),
                )
            }),
            now,
        )
    })
    .await
    .map_err(|e| ApiError::internal(&e))?
    .map_err(|e| ApiError::internal(&e))?;
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{stem}.zip\""))
        .map_err(|e| ApiError::internal(&e))?;
    let mut response = no_store(archive.into_response(), "application/zip");
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}
