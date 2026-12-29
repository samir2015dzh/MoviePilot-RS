//! `/user`：用户账号、权限、头像与个人配置（Python `app/api/endpoints/user.py`）。
//!
//! 修改他人账号只对超级管理员开放；本人只能改 `PUT /user/current` 列出的字段，模型禁止多余字段，权限与启用状态不能自助
//! 修改。个人配置写在 `userconfig` 表里，按本人隔离，键名与系统配置相同也不会影响系统配置。
//!
//! 与 Python 版的有意差异：
//! - 头像按内容识别，只收 JPEG、PNG、GIF、WebP，不超过 800 KiB（见 [`crate::avatar`]），Python 不检查内容与大小；上传
//!   接口保存真实类型，Python 固定写成 `image/ico`；
//! - 改密码后此前的登录令牌与资源令牌都失效，本人也要重新登录（见 `mp-auth`）。

use axum::body::Bytes;
use axum::extract::multipart::MultipartError;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use mp_auth::password::get_password_hash;
use mp_auth::store::{self, UserRecord};
use mp_auth::users::{self, UserWriteError};
use serde_json::{Map, Value, json};

use super::history::content_type;
use super::login::password_shape_ok;
use crate::AppState;
use crate::avatar;
use crate::config_schema::request;
use crate::query::{PAGINATION, Param, Query};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, ValidationIssue, json_body};

/// 改密码时复杂度不够的提示（Python `_INVALID_PASSWORD_MESSAGE`，与首次初始化的文案不同）。
const INVALID_PASSWORD: &str = "密码须为6至50位，并包含字母、数字、特殊字符中的至少两类";

const USER_ID: &[Param] = &[Param::int("user_id").required()];

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/user/",
            Guard::Superuser,
            PAGINATION,
            get(list_users),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: None,
        }),
        route(
            Method::GET,
            "/user/current",
            Guard::ActiveUser,
            &[],
            get(current_user),
        ),
        route(
            Method::GET,
            "/user/config/{key}",
            Guard::ActiveUser,
            &[],
            get(user_config),
        ),
        route(
            Method::GET,
            "/user/{username}",
            Guard::ActiveUser,
            &[],
            get(user_by_name),
        ),
        route(
            Method::POST,
            "/user/",
            Guard::Superuser,
            &[],
            post(create_user),
        ),
        route(
            Method::PUT,
            "/user/",
            Guard::Superuser,
            &[],
            put(update_user),
        ),
        route(
            Method::PUT,
            "/user/current",
            Guard::ActiveUser,
            &[],
            put(update_current_user),
        ),
        route(
            Method::POST,
            "/user/avatar/{user_id}",
            Guard::ActiveUser,
            &[],
            post(upload_avatar),
        ),
        route(
            Method::POST,
            "/user/config/{key}",
            Guard::ActiveUser,
            &[],
            post(set_user_config),
        ),
        route(
            Method::DELETE,
            "/user/id/{user_id}",
            Guard::Superuser,
            &[],
            delete(delete_user_by_id),
        )
        .path_params(USER_ID),
        route(
            Method::DELETE,
            "/user/name/{user_name}",
            Guard::Superuser,
            &[],
            delete(delete_user_by_name),
        ),
    ]
}

/// pydantic 宽松布尔，失败时视为响应校验错误（500）。
fn strict_bool(value: &Value) -> Result<bool, ApiError> {
    mp_auth::lax::lax_bool(value)
        .map_err(|e| ApiError::internal(&format!("用户权限字段校验失败: {}", e.0)))
}

/// 页面能看到的权限分类。
const PERMISSION_KEYS: [&str; 4] = ["search", "subscribe", "manage", "admin"];

/// `UserPermissions`（`TypedDict(total=False)`）：按声明顺序输出已知键，丢弃未知键。
fn permissions_json(value: Option<&Value>) -> Result<Value, ApiError> {
    let object = match value {
        Some(Value::Object(object)) => object,
        // Python `value or {}`：假值视为空权限。
        None | Some(Value::Null | Value::Bool(false)) => return Ok(json!({})),
        Some(Value::Array(items)) if items.is_empty() => return Ok(json!({})),
        Some(Value::String(s)) if s.is_empty() => return Ok(json!({})),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => return Ok(json!({})),
        Some(_) => return Err(ApiError::internal(&"用户权限不是对象")),
    };
    let mut out = Map::new();
    for key in PERMISSION_KEYS {
        if let Some(item) = object.get(key) {
            out.insert(key.to_owned(), Value::Bool(strict_bool(item)?));
        }
    }
    if let Some(features) = object.get("features") {
        let Value::Object(features) = features else {
            return Err(ApiError::internal(&"用户功能权限不是对象"));
        };
        let mut normalized = Map::new();
        for (key, item) in features {
            normalized.insert(key.clone(), Value::Bool(strict_bool(item)?));
        }
        out.insert("features".to_owned(), Value::Object(normalized));
    }
    Ok(Value::Object(out))
}

/// `settings`：Python `value or {}`，非对象时为响应校验错误。
fn settings_json(value: Option<&Value>) -> Result<Value, ApiError> {
    match value {
        Some(Value::Object(object)) => Ok(Value::Object(object.clone())),
        None | Some(Value::Null | Value::Bool(false)) => Ok(json!({})),
        Some(Value::Array(items)) if items.is_empty() => Ok(json!({})),
        Some(Value::String(s)) if s.is_empty() => Ok(json!({})),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Ok(json!({})),
        Some(_) => Err(ApiError::internal(&"用户设置不是对象")),
    }
}

/// Python `User` 响应模型（字段顺序：`UserBase` 字段在前，`id` 在后）。
pub fn user_json(user: &UserRecord) -> Result<Value, ApiError> {
    Ok(json!({
        "name": user.name,
        "email": user.email,
        "is_active": user.is_active,
        "is_superuser": user.is_superuser,
        "avatar": user.avatar,
        "is_otp": user.is_otp,
        "permissions": permissions_json(user.permissions.as_ref())?,
        "settings": settings_json(user.settings.as_ref())?,
        "id": user.id,
    }))
}

/// `GET /user/`：全部网页账号（超级管理员）；带 `page`/`count` 时按数据库窗口读取。
async fn list_users(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let window = response::resolve_pagination(ctx.query.int("page"), ctx.query.int("count"));
    let total = crate::store::count_users(service.pool()).await?;
    let users = crate::store::list_users(service.pool(), window).await?;
    let items = users.iter().map(user_json).collect::<Result<Vec<_>, _>>()?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Plain {
            page: None,
            count: None,
        },
        items,
        u64::try_from(total).ok(),
    ))
}

/// `GET /user/current`。
async fn current_user(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let mut user = ctx.user()?.clone();
    user.avatar = store::user_avatar(service.pool(), user.id).await?;
    Ok(response::ok(user_json(&user)?))
}

/// `GET /user/config/{key}`：当前用户的个人配置。
async fn user_config(
    State(state): State<AppState>,
    Path(key): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let value = crate::store::user_config(service.pool(), &ctx.user()?.name, &key).await?;
    Ok(response::ok(json!({ "value": value })))
}

/// `GET /user/{username}`：本人或超级管理员可查看。
async fn user_by_name(
    State(state): State<AppState>,
    Path(username): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let current = ctx.user()?;
    let Some(user) = store::user_by_name(service.pool(), &username).await? else {
        return Err(ApiError::not_found("用户不存在"));
    };
    if user.id != current.id && !current.is_superuser {
        return Err(ApiError::forbidden("用户权限不足"));
    }
    Ok(response::ok(user_json(&user)?))
}

// ---------------------------------------------------------------------------
// 写入
// ---------------------------------------------------------------------------

fn text(fields: &Map<String, Value>, name: &str) -> Option<String> {
    fields.get(name).and_then(Value::as_str).map(str::to_owned)
}

/// 提交的非空密码换成哈希；没有提交或为空时为 `None`。bcrypt 较慢，放到阻塞线程执行。
async fn hash_password(
    fields: &Map<String, Value>,
) -> Result<Result<Option<String>, String>, ApiError> {
    let Some(password) = text(fields, "password").filter(|password| !password.is_empty()) else {
        return Ok(Ok(None));
    };
    tokio::task::spawn_blocking(move || get_password_hash(&password))
        .await
        .map(|hashed| hashed.map(Some).map_err(|error| error.to_string()))
        .map_err(|error| ApiError::internal(&error))
}

/// 修改密码：先核对复杂度（`_prepare_password`），再换成哈希。
async fn prepare_password(
    fields: &Map<String, Value>,
) -> Result<Result<Option<String>, String>, ApiError> {
    let weak = text(fields, "password")
        .is_some_and(|password| !password.is_empty() && !password_shape_ok(&password));
    if weak {
        return Ok(Err(INVALID_PASSWORD.to_owned()));
    }
    hash_password(fields).await
}

/// 管理员提交的完整资料写入记录；没有提交的字段用模型默认值（同 Python `model_dump`）。
fn apply_profile(user: &mut UserRecord, fields: &Map<String, Value>, avatar: Option<String>) {
    let flag = |name: &str, default: bool| match fields.get(name) {
        Some(value) => value.as_bool().unwrap_or(false),
        None => default,
    };
    let object = |name: &str| Some(fields.get(name).cloned().unwrap_or_else(|| json!({})));
    user.name = text(fields, "name").unwrap_or_default();
    user.email = text(fields, "email");
    user.is_active = flag("is_active", true);
    user.is_superuser = flag("is_superuser", false);
    user.is_otp = flag("is_otp", false);
    user.avatar = avatar;
    user.permissions = object("permissions")
        .map(|permissions| keep_unknown_permissions(permissions, user.permissions.as_ref()));
    user.settings = object("settings");
}

/// 官方版另有 `discovery`、`agent` 等权限，页面上看不到；保存时原样带回去，退回官方版后授权还在。
fn keep_unknown_permissions(mut next: Value, saved: Option<&Value>) -> Value {
    if let (Value::Object(next), Some(Value::Object(saved))) = (&mut next, saved) {
        for (key, value) in saved {
            if !PERMISSION_KEYS.contains(&key.as_str()) && key != "features" {
                next.entry(key).or_insert_with(|| value.clone());
            }
        }
    }
    next
}

/// 写入失败：可以提示的按失败信封返回，其余为 500（渠道内部账号同 Python）。
fn rejected(error: &UserWriteError) -> Result<Response, ApiError> {
    match error {
        UserWriteError::NameConflict | UserWriteError::LastSuperuser => {
            Ok(response::fail(&error.to_string()))
        }
        UserWriteError::ChannelAccount | UserWriteError::Db(_) => Err(ApiError::internal(error)),
    }
}

/// `POST /user/`：新增网页账号。
async fn create_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let fields = request("UserCreate", &body, content_type(&headers))?;
    let hashed = match hash_password(&fields).await? {
        Ok(hashed) => hashed,
        Err(message) => return Ok(response::fail(&message)),
    };
    let avatar = match avatar::submitted(text(&fields, "avatar"), None) {
        Ok(avatar) => avatar,
        Err(message) => return Ok(response::fail(message)),
    };
    let mut user = UserRecord::default();
    apply_profile(&mut user, &fields, avatar);
    user.hashed_password = hashed;
    match users::create_user(service.pool(), &user).await {
        Ok(_) => Ok(response::ok(Value::Null)),
        Err(UserWriteError::NameConflict) => Ok(response::fail("用户已存在")),
        Err(error) => rejected(&error),
    }
}

/// `PUT /user/`：管理员覆盖一个账号的资料。
async fn update_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let fields = request("UserUpdate", &body, content_type(&headers))?;
    let hashed = match prepare_password(&fields).await? {
        Ok(hashed) => hashed,
        Err(message) => return Ok(response::fail(&message)),
    };
    let id = fields.get("id").and_then(Value::as_i64).unwrap_or_default();
    let current = store::user_by_id(service.pool(), id).await?;
    if text(&fields, "name").is_none_or(|name| name.is_empty()) {
        return Ok(response::fail("用户名不能为空"));
    }
    let Some(current) = current else {
        return Ok(response::fail("用户不存在"));
    };
    let avatar = match avatar::submitted(text(&fields, "avatar"), current.avatar.as_deref()) {
        Ok(avatar) => avatar,
        Err(message) => return Ok(response::fail(message)),
    };
    let updated = users::update_user(service.pool(), id, |user| {
        apply_profile(user, &fields, avatar);
        if hashed.is_some() {
            user.hashed_password = hashed;
        }
    });
    match updated.await {
        Ok(Some(_)) => Ok(response::ok(Value::Null)),
        Ok(None) => Ok(response::fail("用户不存在")),
        Err(error) => rejected(&error),
    }
}

/// `PUT /user/current`：本人修改邮箱、头像、个人设置与密码，只更新提交的字段。
async fn update_current_user(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let current = ctx.user()?;
    let fields = request("CurrentUserUpdate", &body, content_type(&headers))?;
    let hashed = prepare_password(&fields)
        .await?
        .map_err(ApiError::bad_request)?;
    let saved = store::user_avatar(service.pool(), current.id).await?;
    let avatar = avatar::submitted(text(&fields, "avatar"), saved.as_deref())
        .map_err(ApiError::bad_request)?;
    let updated = users::update_user(service.pool(), current.id, |user| {
        if fields.contains_key("email") {
            user.email = text(&fields, "email");
        }
        if fields.contains_key("avatar") {
            user.avatar = avatar;
        }
        if let Some(settings) = fields.get("settings") {
            user.settings = Some(settings.clone());
        }
        if hashed.is_some() {
            user.hashed_password = hashed;
        }
    });
    match updated.await {
        Ok(Some(user)) => Ok(response::ok(user_json(&user)?)),
        Ok(None) => Err(ApiError::unauthorized("用户不存在")),
        Err(error) => Err(ApiError::internal(&error)),
    }
}

/// 上传的一个文件。
struct Upload {
    name: String,
    /// 内容；超过上限时为空，不再保留已读的部分。
    content: Option<Vec<u8>>,
}

impl Upload {
    fn too_large() -> Self {
        Self {
            name: String::new(),
            content: None,
        }
    }
}

/// 从表单取 `file` 字段；同名字段取最后一个。超过上限后不再读取后续内容。
async fn read_upload(
    request: Request,
) -> Result<Option<Result<Upload, ValidationIssue>>, ApiError> {
    let multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("multipart/form-data"));
    if !multipart {
        return Ok(None);
    }
    let mut form = Multipart::from_request(request, &())
        .await
        .map_err(|_| ApiError::bad_request("Missing boundary in multipart."))?;
    let mut found = None;
    // 请求体超过框架的总上限（2 MiB）时读取失败，同样按头像过大处理。
    let oversized = |error: &MultipartError| error.status() == StatusCode::PAYLOAD_TOO_LARGE;
    let parse_error = |_| ApiError::bad_request("There was an error parsing the body");
    loop {
        let mut field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) if oversized(&error) => return Ok(Some(Ok(Upload::too_large()))),
            Err(error) => return Err(parse_error(error)),
        };
        if field.name() != Some("file") {
            continue;
        }
        let Some(name) = field.file_name().map(str::to_owned) else {
            found = Some(Err(ValidationIssue::new(
                &["body", "file"],
                "Value error, Expected UploadFile, received: <class 'str'>",
                "value_error",
            )));
            continue;
        };
        let mut content = Vec::new();
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) if content.len() + chunk.len() <= avatar::MAX_BYTES => {
                    content.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) if !oversized(&error) => return Err(parse_error(error)),
                Ok(Some(_)) | Err(_) => return Ok(Some(Ok(Upload::too_large()))),
            }
        }
        found = Some(Ok(Upload {
            name,
            content: Some(content),
        }));
    }
    Ok(found)
}

/// `POST /user/avatar/{user_id}`：本人或超级管理员上传头像。
async fn upload_avatar(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
    ctx: Ctx,
    request: Request,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let current = ctx.user()?;
    // 路径与表单一起校验，问题按“路径、表单”的顺序返回。
    let (path, mut issues) = Query::from_path(USER_ID, &[user_id]);
    let upload = match read_upload(request).await? {
        Some(Ok(upload)) => Some(upload),
        Some(Err(issue)) => {
            issues.push(issue);
            None
        }
        None => {
            issues.push(ValidationIssue::new(
                &["body", "file"],
                "Field required",
                "missing",
            ));
            None
        }
    };
    let (Some(upload), true) = (upload, issues.is_empty()) else {
        return Err(ApiError::validation(issues));
    };
    let user_id = path.int("user_id").unwrap_or_default();
    if current.id != user_id && !current.is_superuser {
        return Err(ApiError::forbidden("用户权限不足"));
    }
    if store::user_by_id(service.pool(), user_id).await?.is_none() {
        return Ok(response::fail("用户不存在"));
    }
    let checked = match &upload.content {
        Some(content) => avatar::data_url(content),
        None => Err(avatar::TOO_LARGE),
    };
    let url = match checked {
        Ok(url) => url,
        Err(message) => return Ok(response::fail(message)),
    };
    match users::update_user(service.pool(), user_id, |user| user.avatar = Some(url)).await {
        Ok(Some(_)) => Ok(response::ok(json!({ "filename": upload.name }))),
        Ok(None) => Ok(response::fail("用户不存在")),
        Err(error) => rejected(&error),
    }
}

/// `POST /user/config/{key}`：写入本人的一项个人配置，空体与 `null` 为空值。
async fn set_user_config(
    State(state): State<AppState>,
    Path(key): Path<String>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let value = match json_body(&body, content_type(&headers)) {
        Ok(value) => value,
        Err(issue) if issue.error_type == "missing" => Value::Null,
        Err(issue) => return Err(ApiError::validation(vec![issue])),
    };
    if users::set_user_config(service.pool(), ctx.user()?.id, &key, &value).await? {
        Ok(response::ok(Value::Null))
    } else {
        Err(ApiError::unauthorized("用户不存在"))
    }
}

async fn remove(state: &AppState, user_id: i64) -> Result<Response, ApiError> {
    match users::delete_user(state.auth()?.pool(), user_id).await {
        Ok(true) => Ok(response::ok(Value::Null)),
        Ok(false) => Ok(response::fail("用户不存在")),
        Err(error) => rejected(&error),
    }
}

/// `DELETE /user/id/{user_id}`。
async fn delete_user_by_id(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    remove(&state, ctx.path.int("user_id").unwrap_or_default()).await
}

/// `DELETE /user/name/{user_name}`。
async fn delete_user_by_name(
    State(state): State<AppState>,
    Path(user_name): Path<String>,
) -> Result<Response, ApiError> {
    match store::user_by_name(state.auth()?.pool(), &user_name).await? {
        Some(user) => remove(&state, user.id).await,
        None => Ok(response::fail("用户不存在")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_follow_typed_dict() {
        let value = json!({"features": {"b": "yes", "a": 1}, "zzz": 1, "manage": "1", "search": 0});
        assert_eq!(
            crate::json::to_pydantic(&permissions_json(Some(&value)).unwrap()),
            br#"{"search":false,"manage":true,"features":{"b":true,"a":true}}"#
        );
        assert!(permissions_json(Some(&json!({"search": "maybe"}))).is_err());
        assert_eq!(permissions_json(Some(&json!([]))).unwrap(), json!({}));
    }

    /// 页面保存账号时，官方版另有的权限留着，已知的权限以提交为准。
    #[test]
    fn official_permissions_survive_an_edit() {
        let saved = json!({"search": true, "manage": true, "discovery": true, "agent": false, "features": {"x": true}});
        let next = keep_unknown_permissions(json!({"search": false}), Some(&saved));
        assert_eq!(
            next,
            json!({"search": false, "discovery": true, "agent": false})
        );
        assert_eq!(keep_unknown_permissions(json!({}), None), json!({}));
    }
}
