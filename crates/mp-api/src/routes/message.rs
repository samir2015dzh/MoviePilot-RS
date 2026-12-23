//! 消息接收、命令、消息历史、通知中心与通知渠道管理（工单 #87、#88；Python `app/api/endpoints/message.py`、`notification.py`）。
//!
//! | 接口 | 权限 | 说明 |
//! |---|---|---|
//! | `GET /message/` | 接口令牌 | 企业微信回调地址的校验 |
//! | `POST /message/` | 接口令牌 | 渠道回调；验证与处理在后台进行，立即返回 |
//! | `POST /message/web` | 登录用户 | 网页消息；处理完才返回 |
//! | `GET /message/commands`、`POST /message/commands/run` | 超管 | 命令清单与执行 |
//! | `GET /message/history`、`/message/web` | 令牌 | 收发消息的历史 |
//! | `GET`、`DELETE /message/notification` | 令牌 / 超管 | 通知中心的通知；清理只记录时间，不删除记录 |
//! | `POST /notification/config` | 超管 | 保存渠道配置，迁移改名渠道的登录缓存并重建渠道 |
//! | `POST /notification/manage` | 超管 | 渠道管理动作（微信 `ClawBot` 扫码、状态、连接测试等） |
//!
//! 普通用户只看到发送范围为全部用户的通知与本人的记录，见 [`mp_message::history`]。渠道配置的响应不带凭据。
//!
//! 与 Python 的差异：停机中或在途消息过多时 `POST /message/` 返回 503，由平台稍后重试（Python 不限数量）；请求体有上限；
//! 日志只记来源、类型与长度，不记正文。

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use jiff::Timestamp;
use mp_auth::lax::py_truthy;
use mp_auth::permissions::has_web_permission;
use mp_auth::store::UserRecord;
use mp_interaction::chain::Incoming;
use mp_interaction::context::{ChatChannel, Context};
use mp_interaction::media::Member;
use mp_message::config::{self, CLEAR_BEFORE_KEY, NOTIFICATIONS_KEY};
use mp_message::history::{ClearBefore, Viewer};
use mp_message::{MessageService, manage};
use mp_notify::runtime::{Hooks as _, SystemHooks};
use mp_notify::wechat::crypto::WxBizMsgCrypt;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::config_schema;
use crate::config_write::{WriteError, detached, write_system_config};
use crate::extract::TokenAuth;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue};
use crate::routes::history::content_type;
use crate::routes::settings::redact_secret_value;

/// 端点默认的页码与条数。
const PAGE: i64 = 1;
const COUNT: i64 = 20;
/// 网页消息请求体的上限；图片以 `data:` 地址随正文提交。
const WEB_BODY: usize = 16 * 1024 * 1024;

/// 消息接收与命令的路由。
fn incoming_routes() -> Vec<Route> {
    const VERIFY: &[Param] = &[
        Param::str("token"),
        Param::str("echostr"),
        Param::str("msg_signature"),
        Param::str("timestamp"),
        Param::str("nonce"),
        Param::str("source"),
    ];
    const TEXT: &[Param] = &[Param::str("text")];
    vec![
        route(
            Method::GET,
            "/message/",
            Guard::ApiToken,
            VERIFY,
            get(verify),
        ),
        route(
            Method::POST,
            "/message/",
            Guard::ApiToken,
            &[],
            post(receive),
        ),
        route(
            Method::POST,
            "/message/web",
            Guard::ActiveUser,
            TEXT,
            post(web).layer(DefaultBodyLimit::max(WEB_BODY)),
        ),
        route(
            Method::GET,
            "/message/commands",
            Guard::Superuser,
            PAGINATION,
            get(list_commands),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/message/commands/run",
            Guard::Superuser,
            &[],
            post(run_command),
        ),
    ]
}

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
    let mut routes = incoming_routes();
    routes.extend([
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
    ]);
    routes
}

/// 停机中或在途任务过多。
pub(crate) fn busy() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "消息处理繁忙，请稍后重试")
}

/// 查询参数的字典；同名取最后一个。
pub(crate) fn arguments(ctx: &Ctx) -> Map<String, Value> {
    let pairs = ctx.query.pairs().iter();
    pairs
        .map(|(name, value)| (name.clone(), Value::from(value.as_str())))
        .collect()
}

/// `POST /message/`：交给来源对应的渠道验证并处理。
async fn receive(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let source = ctx.query.last("source");
    tracing::info!(
        "消息入口收到请求：source={source:?}，content_type={:?}，body_bytes={}",
        content_type(&headers).unwrap_or_default(),
        body.len()
    );
    let text = String::from_utf8_lossy(&body).into_owned();
    let receiver = &state.interaction()?.receiver;
    if !receiver.accept(source, text, arguments(&ctx)) {
        return Err(busy());
    }
    Ok(response::ok(Value::Null))
}

/// `GET /message/`：企业微信保存回调地址时的校验（`incoming_verify`、`wechat_verify`）。
async fn verify(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let text = |name: &str| ctx.query.last(name).filter(|value| !value.is_empty());
    let (Some(echostr), Some(signature), Some(timestamp), Some(nonce)) = (
        text("echostr"),
        text("msg_signature"),
        text("timestamp"),
        text("nonce"),
    ) else {
        return Ok(response::raw(&json!("缺少微信回调验证参数")));
    };
    let source = text("source");
    let service = state.auth()?;
    let saved = crate::store::system_config(service.pool(), NOTIFICATIONS_KEY).await?;
    let channels =
        mp_notify::config::parse_notification_configs(&saved, &state.messages()?.client_deps().env);
    let config = channels.into_iter().find_map(|channel| {
        let matched = channel.enabled
            && channel.kind.as_deref() == Some("wechat")
            && source.is_none_or(|source| channel.name.as_deref() == Some(source));
        let config = channel.config.filter(|_| matched)?;
        let mode = config.get("WECHAT_MODE").and_then(Value::as_str);
        (mode != Some("bot")).then_some(config)
    });
    let Some(config) = config else {
        return Ok(response::raw(&json!("未找到对应的消息配置")));
    };
    let value = |name: &str| config.get(name).and_then(Value::as_str);
    let crypt = WxBizMsgCrypt::new(
        value("WECHAT_TOKEN"),
        value("WECHAT_ENCODING_AESKEY"),
        value("WECHAT_CORPID"),
    );
    let Ok(crypt) = crypt else {
        tracing::error!("微信回调验证失败：回调密钥无效");
        return Ok(response::raw(&json!("消息验证失败，请稍后重试")));
    };
    Ok(
        match crypt.verify_url(signature, timestamp, nonce, echostr) {
            Ok((0, Some(echo))) => String::from_utf8_lossy(&echo).into_owned().into_response(),
            Ok((code, _)) => {
                tracing::warn!("微信回调验证失败：错误码 {code}");
                response::raw(&json!("微信验证失败"))
            }
            Err(_) => {
                tracing::error!("微信回调验证失败：密文无法解析");
                response::raw(&json!("消息验证失败，请稍后重试"))
            }
        },
    )
}

/// 网页消息；普通用户按自己的权限使用搜索、订阅与下载。
fn web_message(user: &UserRecord, query: Option<&str>, json: bool, body: &[u8]) -> Incoming {
    let mut text = query.unwrap_or_default().to_owned();
    let mut attachments = false;
    if let Some(Value::Object(payload)) = json.then(|| serde_json::from_slice(body).ok()).flatten()
    {
        if let Some(value) = payload.get("text") {
            text = if py_truthy(value) {
                mp_media::text::py_str(value)
            } else {
                String::new()
            };
        }
        attachments = ["image", "images"]
            .iter()
            .any(|name| payload.get(*name).is_some_and(py_truthy));
    }
    let allowed = |category: &str| {
        has_web_permission(user.is_superuser, user.permissions.as_ref(), category, None)
    };
    Incoming {
        context: Context {
            channel: Some(ChatChannel::Web),
            source: Some(user.name.clone()),
            userid: Value::from(user.id.to_string()),
            username: Some(user.name.clone()),
            message_id: Value::Null,
            chat_id: None,
        },
        text,
        callback: None,
        reply_to: Value::Null,
        attachments,
        web: (!user.is_superuser).then(|| Member {
            name: user.name.clone(),
            permissions: json!({
                "search": allowed("search"),
                "subscribe": allowed("subscribe"),
                "download": allowed("manage"),
            }),
        }),
    }
}

/// `POST /message/web`。
async fn web(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let json = content_type(&headers).is_some_and(|kind| kind.contains("application/json"));
    let incoming = web_message(ctx.user()?, ctx.query.last("text"), json, &body);
    if !state.interaction()?.web(incoming).await {
        return Err(busy());
    }
    Ok(response::ok(Value::Null))
}

/// `GET /message/commands`。
async fn list_commands(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let items = state.interaction()?.commands.items();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `POST /message/commands/run`：发布命令事件，执行结果以消息通知。
async fn run_command(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = Fields::parse_json_body(&body, content_type(&headers));
    let command = fields.required_str("command");
    fields.finish()?;
    let command = command.unwrap_or_default();
    let context = Context {
        channel: None,
        source: None,
        userid: Value::Null,
        username: None,
        message_id: Value::Null,
        chat_id: None,
    };
    Ok(
        match state.interaction()?.commands.dispatch(&context, &command) {
            Ok(mut data) => {
                // 响应模型的字段；内置命令不属于插件，为空。
                if data.get("plugin_id").is_none() {
                    data["plugin_id"] = Value::Null;
                }
                let message = data["message"].as_str().unwrap_or_default().to_owned();
                response::reply(true, &message, data)
            }
            Err(message) => response::fail(&message),
        },
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i64, name: &str, is_superuser: bool, permissions: Value) -> UserRecord {
        UserRecord {
            id,
            name: name.into(),
            account_type: "local".into(),
            email: None,
            hashed_password: None,
            is_active: true,
            is_superuser,
            avatar: None,
            is_otp: false,
            otp_secret: None,
            permissions: Some(permissions),
            settings: None,
            notification_identity: name.into(),
        }
    }

    /// 网页消息的文本、图片与身份同 Python。
    #[test]
    fn web_messages_match_python() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/interaction/api.json"
        );
        let contract: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let exchanges = contract["exchanges"].as_array().unwrap().iter();
        let mut checked = 0;
        for exchange in exchanges.filter(|item| item["request"]["path"] == "/message/web") {
            let request = &exchange["request"];
            let name = &request["name"];
            let expected = &exchange["calls"][0]["web"];
            let account = &contract["users"][request["user"].as_str().unwrap()];
            let account = user(
                account["id"].as_i64().unwrap(),
                account["name"].as_str().unwrap(),
                account["is_superuser"].as_bool().unwrap(),
                json!({}),
            );
            let query = crate::query::Query::from_query_string(request["query"].as_str());
            let json = request["content_type"]
                .as_str()
                .is_some_and(|kind| kind.contains("application/json"));
            let body = request["body"].as_str().unwrap_or_default();
            let found = web_message(&account, query.last("text"), json, body.as_bytes());
            assert_eq!(found.text, expected["text"], "{name}");
            assert_eq!(found.attachments, py_truthy(&expected["images"]), "{name}");
            assert_eq!(found.context.userid, expected["userid"], "{name}");
            assert_eq!(json!(found.context.source), expected["source"], "{name}");
            assert_eq!(
                json!(found.context.username),
                expected["username"],
                "{name}"
            );
            assert_eq!(found.web.is_none(), expected["is_channel_admin"], "{name}");
            checked += 1;
        }
        assert_eq!(checked, 12);
    }

    /// 普通用户的搜索、订阅与下载取自网页权限。
    #[test]
    fn web_users_keep_their_permissions() {
        let granted = |permissions: Value| {
            let account = user(3, "user", false, permissions);
            web_message(&account, Some("x"), false, b"").web.unwrap()
        };
        let member = granted(json!({"search": true, "subscribe": false, "manage": false}));
        assert_eq!(member.name, "user");
        assert_eq!(
            member.permissions,
            json!({"search": true, "subscribe": false, "download": false})
        );
        let member = granted(json!({"search": false, "subscribe": true, "manage": true}));
        assert_eq!(
            member.permissions,
            json!({"search": false, "subscribe": true, "download": true})
        );
    }
}
