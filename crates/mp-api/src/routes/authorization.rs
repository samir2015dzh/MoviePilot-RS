//! `/authorization`：渠道成员的审批、直接授权与账号关联码（Python `app/api/endpoints/authorization.py`，工单 #86）。
//!
//! 审批提交后经消息服务（#87）私发结果；没有启动消息服务时只写日志。渠道发送者的申请、兑换关联码与执行时的权限判断由
//! 消息接收（#88）直接调用 [`ChannelAuthorization`]。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{get, post, put};
use mp_authorization::rules::{DEFAULT_SCOPES, channel_name};
use mp_authorization::{
    AuthorizationError, ChannelAuthorization, Member, MemberChange, find_channel,
};
use mp_message::{Message, RenderContext};
use mp_notify::config::NotificationConf;
use serde_json::{Map, Value, json};

use super::history::content_type;
use crate::AppState;
use crate::config_schema::request;
use crate::config_write::detached;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::POST,
            "/authorization/binding",
            Guard::ActiveUser,
            &[],
            post(create_binding),
        ),
        route(
            Method::GET,
            "/authorization/",
            Guard::Administrator,
            &[],
            get(list_members),
        ),
        route(
            Method::PUT,
            "/authorization/{member_id}",
            Guard::Administrator,
            &[],
            put(update_member),
        ),
        route(
            Method::POST,
            "/authorization/",
            Guard::Administrator,
            &[],
            post(create_member),
        ),
    ]
}

/// `POST /authorization/binding`：为当前网页账号生成一次性关联码。
async fn create_binding(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    if !user.is_local() {
        return Err(ApiError::forbidden("请登录 MoviePilot 网页账号生成关联码"));
    }
    let binding = state.channel_authorization()?.create_binding(user.id).await;
    let binding = binding.map_err(|error| ApiError::internal(&error))?;
    Ok(response::ok(
        json!({ "code": binding.code, "expires_at": binding.expires_at }),
    ))
}

/// 管理界面展示的成员，不含内部账号编号与身份。
fn project(member: &Member, channels: &[NotificationConf]) -> Value {
    let source = channels
        .iter()
        .find(|conf| conf.id == member.notification_id)
        .map_or("渠道已删除", |conf| {
            conf.name.as_deref().unwrap_or_default()
        });
    json!({
        "id": member.id,
        "notification_id": member.notification_id,
        "channel": member.channel,
        "source": source,
        "sender_id": member.sender_id,
        "display_name": member.display_name,
        "status": member.status,
        "role": member.role,
        "scopes": member.scopes,
        "linked_username": member.linked_username,
        "origin": member.origin,
        "created_at": member.created_at,
        "updated_at": member.updated_at,
        "channel_enabled": find_channel(channels, member).is_some_and(|conf| conf.enabled),
    })
}

/// `GET /authorization/`：全部成员与可授权的通知实例（含停用的）。
async fn list_members(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.channel_authorization()?;
    let channels = service.channels(true).await?;
    let members = service.members().await?;
    let members: Vec<Value> = members.iter().map(|m| project(m, &channels)).collect();
    let channels: Vec<Value> = channels
        .iter()
        .filter_map(|conf| {
            let channel = channel_name(conf.kind.as_deref())?;
            Some(json!({"id": conf.id, "name": conf.name, "channel": channel, "enabled": conf.enabled}))
        })
        .collect();
    Ok(response::ok(
        json!({ "members": members, "channels": channels }),
    ))
}

/// 授权提交后向原渠道私发结果，不重放先前的操作。
async fn notify(
    state: &AppState,
    service: &ChannelAuthorization,
    member: &Member,
) -> Result<(), ApiError> {
    let Some((channel, source, sender_id)) = service.delivery(&member.id).await? else {
        return Ok(());
    };
    let title = match member.status.as_str() {
        "approved" => "已授权，请重新发送要执行的操作。",
        "rejected" => "授权申请未通过，请联系管理员。",
        _ => "渠道授权已停用，请联系管理员。",
    };
    let Some(messenger) = state.messenger() else {
        tracing::info!("消息服务未启动，渠道授权结果没有发送：{title}");
        return Ok(());
    };
    let message = Message {
        channel: Some(channel),
        source: Some(source),
        userid: Value::from(sender_id),
        title: Some(title.to_owned()),
        save_history: false,
        private_delivery: true,
        ..Message::default()
    };
    messenger
        .service()
        .post_message(message, RenderContext::default())
        .await;
    Ok(())
}

/// 请求体里的审批结果；没有提交的角色与能力取模型默认值。
fn change(fields: &Map<String, Value>) -> MemberChange {
    let text = |name: &str| fields.get(name).and_then(Value::as_str);
    let scopes = match fields.get("scopes").and_then(Value::as_array) {
        Some(scopes) => scopes.iter().filter_map(Value::as_str).collect(),
        None => DEFAULT_SCOPES.to_vec(),
    };
    MemberChange {
        status: text("status").unwrap_or_default().to_owned(),
        role: text("role").unwrap_or("member").to_owned(),
        scopes: scopes.into_iter().map(str::to_owned).collect(),
    }
}

/// 保存审批结果、私发回执并返回成员。
async fn review(
    state: AppState,
    member_id: String,
    change: MemberChange,
    reviewer: i64,
) -> Result<Response, ApiError> {
    let service = state.channel_authorization()?;
    let member = match service.update(&member_id, &change, reviewer).await {
        Ok(member) => member,
        Err(AuthorizationError::Invalid(message)) => return Err(ApiError::bad_request(message)),
        Err(error) => return Err(ApiError::internal(&error)),
    };
    tracing::info!(
        "渠道成员授权已更新：{}，状态 {}，角色 {}",
        member.id,
        member.status,
        member.role
    );
    notify(&state, &service, &member).await?;
    let channels = service.channels(true).await?;
    Ok(response::ok(project(&member, &channels)))
}

/// `PUT /authorization/{member_id}`：批准、拒绝、停用或恢复成员。
async fn update_member(
    State(state): State<AppState>,
    Path(member_id): Path<String>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let reviewer = ctx.user()?.id;
    let fields = request("ChannelMemberUpdate", &body, content_type(&headers))?;
    detached(review(state, member_id, change(&fields), reviewer)).await
}

/// `POST /authorization/`：直接授权已核对的平台用户，不要求先申请。
async fn create_member(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let reviewer = ctx.user()?.id;
    let fields = request("ChannelMemberCreate", &body, content_type(&headers))?;
    let text = |name: &str| {
        let value = fields.get(name).and_then(Value::as_str);
        value.unwrap_or_default().to_owned()
    };
    let service = state.channel_authorization()?;
    let id = text("notification_id");
    let target = service.channels(false).await?.into_iter().find_map(|conf| {
        let channel = channel_name(conf.kind.as_deref())?;
        (conf.id == id).then(|| (channel, conf.name.unwrap_or_default()))
    });
    let Some((channel, source)) = target else {
        return Err(ApiError::bad_request("目标渠道不存在或尚未启用"));
    };
    let (sender_id, display_name) = (text("sender_id"), text("display_name"));
    let change = change(&fields);
    detached(async move {
        let member = service
            .request(
                channel,
                &source,
                mp_config::py_strip(&sender_id),
                mp_config::py_strip(&display_name),
            )
            .await
            .map_err(|error| ApiError::internal(&error))?;
        review(state, member.id, change, reviewer).await
    })
    .await
}
