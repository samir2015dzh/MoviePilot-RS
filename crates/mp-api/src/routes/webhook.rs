//! 媒体服务器回调（工单 #88；Python `app/api/endpoints/webhook.py`、`app/chain/webhook.py`）。
//!
//! | 接口 | 权限 | 说明 |
//! |---|---|---|
//! | `GET`、`POST /webhook/` | 接口令牌 | 后台解析 Emby 回调，并发布 `WebhookMessage` 事件 |
//!
//! 只支持 Emby。来源参数对应的服务器没有配置或已停用时不处理。事件的消费者是插件（工单 #98），内置功能不监听，与 Python 相同。
//!
//! 与 Python 的差异：查询参数里的接口令牌不进入事件与日志；表单损坏为 400（Python 为 500）。
//!
//! 照搬 Python 的行为：只读表单里的 `data` 字段与查询参数，不读 JSON 正文；同一回调重复送达时重复发布事件，Emby 的回调
//! 没有可以辨认重复的编号。

use axum::extract::{Request, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{get, post};
use mp_runtime::event::EventType;
use serde_json::{Map, Value};

use crate::AppState;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::login::read_form;
use crate::routes::message::{arguments, busy};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::POST,
            "/webhook/",
            Guard::ApiToken,
            &[],
            post(submit),
        ),
        route(Method::GET, "/webhook/", Guard::ApiToken, &[], get(query)),
    ]
}

/// 后台解析并发布事件；与渠道消息一样计入在途任务，停机时等待其结束。
fn start(
    state: &AppState,
    form: Option<Value>,
    mut args: Map<String, Value>,
) -> Result<(), ApiError> {
    // 没有表单时整个参数表就是事件内容，会进入日志与事件，先去掉接口令牌。
    args.remove("token");
    let service = state.auth()?;
    let background = state.clone();
    let accepted = state.interaction()?.running.spawn(async move {
        let runtime = match background.mediaserver(&service).await {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!("媒体服务器尚未就绪，回调未处理：{}", error.message);
                return;
            }
        };
        let event = match runtime.module().webhook_parser(form.as_ref(), &args).await {
            Ok(Some(event)) => event,
            Ok(None) => return,
            Err(error) => {
                tracing::error!("解析媒体服务器回调失败：{error}");
                return;
            }
        };
        let (Some(bus), Ok(data)) = (background.event_bus(), serde_json::to_value(event)) else {
            return;
        };
        bus.send_event(EventType::WebhookMessage, Some(data), None)
            .await;
    });
    if accepted { Ok(()) } else { Err(busy()) }
}

/// 表单字段的字典；没有字段时为 `None`。
async fn form(request: Request) -> Result<Option<Value>, ApiError> {
    let fields: Map<String, Value> = read_form(request)
        .await?
        .into_iter()
        .map(|(name, value)| (name, Value::from(value)))
        .collect();
    Ok((!fields.is_empty()).then_some(Value::Object(fields)))
}

/// `POST /webhook/`。
async fn submit(
    State(state): State<AppState>,
    ctx: Ctx,
    request: Request,
) -> Result<Response, ApiError> {
    start(&state, form(request).await?, arguments(&ctx))?;
    Ok(response::ok(Value::Null))
}

/// `GET /webhook/`。
async fn query(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    start(&state, None, arguments(&ctx))?;
    Ok(response::ok(Value::Null))
}
