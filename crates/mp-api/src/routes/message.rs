//! 消息历史、通知中心与通知渠道管理（工单 #87；Python `app/api/endpoints/message.py`、`notification.py`）。
//!
//! | 接口 | 权限 | 说明 |
//! |---|---|---|
//! | `GET /message/history`、`/message/web` | 令牌 | 收发消息的历史 |
//! | `GET`、`DELETE /message/notification` | 令牌 / 超管 | 通知中心的通知；清理只记录时间，不删除记录 |
//! | `POST /notification/config` | 超管 | 保存渠道配置，迁移改名渠道的登录缓存并重建渠道 |
//! | `POST /notification/manage` | 超管 | 渠道管理动作（微信 `ClawBot` 扫码、状态、连接测试等） |
//!
//! 普通用户只看到发送范围为全部用户的通知与本人的记录，见 [`mp_message::history`]。渠道配置的响应不带凭据。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{delete, get, post};
use jiff::Timestamp;
use mp_auth::lax::py_truthy;
use mp_message::config::{self, CLEAR_BEFORE_KEY, NOTIFICATIONS_KEY};
use mp_message::history::{ClearBefore, Viewer};
use mp_message::{MessageService, manage};
use mp_notify::runtime::{Hooks as _, SystemHooks};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::config_schema;
use crate::config_write::{WriteError, detached, write_system_config};
use crate::extract::TokenAuth;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue};
use crate::routes::history::content_type;
use crate::routes::settings::redact_secret_value;

/// 端点默认的页码与条数。
const PAGE: i64 = 1;
const COUNT: i64 = 20;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const WINDOW: &[Param] = &[
        Param::int_range("page", Some(1), None),
        Param::int_range("count", Some(1), None),
    ];
    const SCOPES: &[&str] = &["all", "system", "media"];
    const SCOPE: &[Param] = &[Param::enumeration("scope", SCOPES, |scope| {
        SCOPES.contains(&scope).then(|| scope.to_owned())
    })];
    const MODE: CollectionMode = CollectionMode::Plain {
        page: Some(PAGE),
        count: Some(COUNT),
    };
    vec![
        route(
            Method::GET,
            "/message/web",
            Guard::Token,
            WINDOW,
            get(history),
        )
        .collection(MODE),
        route(
            Method::GET,
            "/message/history",
            Guard::Token,
            WINDOW,
            get(history),
        )
        .collection(MODE),
        route(
            Method::GET,
            "/message/notification",
            Guard::Token,
            WINDOW,
            get(notifications),
        )
        .collection(MODE),
        route(
            Method::DELETE,
            "/message/notification",
            Guard::Superuser,
            SCOPE,
            delete(clear),
        ),
        route(
            Method::POST,
            "/notification/config",
            Guard::Superuser,
            &[],
            post(save_config),
        ),
        route(
            Method::POST,
            "/notification/manage",
            Guard::Superuser,
            &[],
            post(manage_channel),
        ),
    ]
}

/// 令牌对应的可见范围（`_message_viewer`）。
async fn viewer(messages: &MessageService, token: TokenAuth) -> Result<Viewer, ApiError> {
    if token.0.super_user == Some(true) {
        return Ok(Viewer::Superuser);
    }
    Ok(Viewer::User {
        userid: token.0.sub.map(|sub| sub.to_string()).unwrap_or_default(),
        public_types: messages.switches().await?.public_types(),
    })
}

async fn list(
    ctx: &Ctx,
    messages: &MessageService,
    token: TokenAuth,
    clear: Option<&ClearBefore>,
) -> Result<Response, ApiError> {
    let viewer = viewer(messages, token).await?;
    let page = ctx.query.int("page").unwrap_or(PAGE);
    let count = ctx.query.int("count").unwrap_or(COUNT);
    let items = messages.history(&viewer, clear, page, count).await?;
    let mode = CollectionMode::Plain {
        page: Some(PAGE),
        count: Some(COUNT),
    };
    Ok(response::collection(&ctx.query, mode, items, None))
}

/// `GET /message/history`、`GET /message/web`。
async fn history(
    State(state): State<AppState>,
    token: TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    list(&ctx, state.messages()?, token, None).await
}

/// `_normalize_notification_clear_timestamp`：不是正整数时为 0。
fn clear_timestamp(value: Option<&Value>) -> i64 {
    let number = match value {
        Some(Value::Number(number)) => number.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)] // Python `int()` 向零取整
            number
                .as_f64()
                .filter(|n| n.is_finite())
                .map(|n| n.trunc() as i64)
        }),
        Some(Value::Bool(flag)) => Some(i64::from(*flag)),
        Some(Value::String(text)) => mp_media::text::parse_py_int(text),
        _ => None,
    };
    number.unwrap_or(0).max(0)
}

/// 清理水位；旧配置只有一个数字，适用于全部通知。
fn clear_before(value: &Value) -> [(&'static str, i64); 3] {
    match value {
        Value::Object(fields) => {
            ["all", "system", "media"].map(|name| (name, clear_timestamp(fields.get(name))))
        }
        other => [
            ("all", clear_timestamp(Some(other))),
            ("system", 0),
            ("media", 0),
        ],
    }
}

/// `GET /message/notification`。
async fn notifications(
    State(state): State<AppState>,
    token: TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let messages = state.messages()?;
    let service = state.auth()?;
    let value = crate::store::system_config(service.pool(), CLEAR_BEFORE_KEY).await?;
    // 大于该值的时间戳按毫秒计。
    let text = |value: i64| -> Option<String> {
        let millis = if value > 10_000_000_000 {
            value
        } else {
            value.checked_mul(1000)?
        };
        let time = Timestamp::from_millisecond(millis).ok()?;
        let local = time.to_zoned_datetime(messages.time_zone().clone());
        (value > 0).then(|| local.strftime("%Y-%m-%d %H:%M:%S").to_string())
    };
    let [all, system, media] = clear_before(&value).map(|(_, value)| text(value));
    list(
        &ctx,
        messages,
        token,
        Some(&ClearBefore { all, system, media }),
    )
    .await
}

/// `DELETE /message/notification`：记录清理时间。
async fn clear(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let now = state.messages()?.clock().now().as_millisecond();
    let scope = ctx.query.str("scope").unwrap_or("all").to_owned();
    let value = detached(async move {
        let written = write_system_config(&*state.auth()?, CLEAR_BEFORE_KEY, |current| {
            let mut value: Map<String, Value> = clear_before(current)
                .into_iter()
                .map(|(name, time)| (name.to_owned(), json!(time)))
                .collect();
            value.insert(scope, json!(now));
            Ok(Value::Object(value))
        })
        .await
        .map_err(|error| match error {
            WriteError::Internal(error) => error,
            WriteError::Invalid(message)
            | WriteError::Corrupt(message)
            | WriteError::Conflict(message) => ApiError::internal(&message),
        })?;
        if written.changed {
            state
                .publish_config_changed([CLEAR_BEFORE_KEY], written.value.clone())
                .await?;
        }
        Ok(written.value)
    })
    .await?;
    Ok(response::ok(json!({ "clear_before": value })))
}

/// `POST /notification/config`。
async fn save_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let items = config_schema::setting_body(NOTIFICATIONS_KEY, &body, content_type(&headers))?;
    let items = items.into_iter().map(with_defaults).collect();
    let (success, message, value) = detached(save(state, items)).await?;
    let data = value.map(|items| json!({ "value": config::redacted(&items) }));
    Ok(response::reply(
        success,
        &message,
        data.unwrap_or(Value::Null),
    ))
}

/// 补上请求没有给出的字段（`NotificationConf` 的默认值，身份为新的随机标识）。
fn with_defaults(mut item: Map<String, Value>) -> config::ConfigItem {
    let mut take = |name: &str, default: fn() -> Value| {
        let value = item.shift_remove(name).unwrap_or_else(default);
        (name.to_owned(), value)
    };
    [
        take("id", || json!(SystemHooks::default().uuid4())),
        take("name", || Value::Null),
        take("type", || Value::Null),
        take("config", || json!({})),
        take("switchs", || json!([])),
        take("enabled", || json!(false)),
    ]
    .into_iter()
    .collect()
}

/// 保存后的结果：是否成功、提示与已保存的配置。
type Saved = (bool, String, Option<Vec<Value>>);

/// 校验并保存渠道配置，迁移登录缓存后再通知渠道重建。
async fn save(state: AppState, items: Vec<config::ConfigItem>) -> Result<Saved, ApiError> {
    let current = match config::normalize(items, true) {
        Ok(current) => current,
        Err(message) => return Ok((false, message, None)),
    };
    let service = state.auth()?;
    let mut previous = Vec::new();
    let written = write_system_config(&service, NOTIFICATIONS_KEY, |saved| {
        for item in saved.as_array().into_iter().flatten() {
            if item.is_object()
                && let Some(error) = config_schema::first_list_item_error(NOTIFICATIONS_KEY, item)
            {
                return Err(WriteError::Invalid(format!(
                    "已保存的通知渠道配置无效：{error}"
                )));
            }
        }
        previous =
            config::normalize(config::previous_items(saved), false).map_err(WriteError::Invalid)?;
        let mut current = current;
        config::restore_redacted(&mut current, &previous);
        Ok(Value::Array(current))
    })
    .await;
    let written = match written {
        Ok(written) => written,
        Err(WriteError::Invalid(message) | WriteError::Corrupt(message)) => {
            return Ok((false, message, None));
        }
        Err(WriteError::Conflict(message)) => return Err(ApiError::internal(&message)),
        Err(WriteError::Internal(error)) => return Err(error),
    };
    let current = written.value.as_array().cloned().unwrap_or_default();
    // 先迁移登录缓存再重建渠道，改名后的实例才能读到原来的登录状态。
    let reconciled = match state.messenger() {
        Some(messenger) => {
            let service = messenger.service().clone();
            let current = current.clone();
            tokio::task::spawn_blocking(move || service.reconcile_channels(&previous, &current))
                .await
                .is_ok_and(|result| py_truthy(&result["success"]))
        }
        None => true,
    };
    if written.changed {
        state
            .publish_config_changed([NOTIFICATIONS_KEY], written.value)
            .await?;
    }
    let message = if reconciled {
        "通知配置保存成功"
    } else {
        "通知配置已保存，但缓存同步失败，请重试"
    };
    Ok((reconciled, message.to_owned(), Some(current)))
}

/// `POST /notification/manage`。
async fn manage_channel(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = Fields::parse_json_body(&body, content_type(&headers));
    let target = fields.required_str("target").unwrap_or_default();
    let action = fields.required_str("action").unwrap_or_default();
    if fields.body_ok()
        && let Some(params) = fields.raw("params")
        && !params.is_object()
    {
        fields.issues.push(ValidationIssue::new(
            &["body", "params"],
            "Input should be a valid dictionary",
            "dict_type",
        ));
    }
    let params = fields
        .raw("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fields.finish()?;
    // Python 把参数作为关键字参数透传，与固定参数重名时调用本身失败。
    if let Some(key) = params
        .keys()
        .find(|key| ["self", "channel", "action"].contains(&key.as_str()))
    {
        return Err(ApiError::internal(&format!("管理参数不能使用名称 {key}")));
    }
    let messages = state.messages()?.clone();
    // 扫码与登录状态的写入不能因页面关闭而停在半途。
    let result =
        detached(async move { Ok(messages.manage_channel(&target, &action, &params).await) })
            .await?;
    let manage::ManageResult {
        success,
        message,
        data,
    } = result;
    Ok(response::reply(
        success,
        &message.unwrap_or_default(),
        redact_secret_value(&data, false),
    ))
}
