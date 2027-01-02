//! 浏览器扩展使用的 `CookieCloud` 兼容服务（工单 #66；Python `app/api/servcookie.py`）。
//!
//! 直接挂在 `/cookiecloud` 下，响应不包装：
//!
//! | 接口 | 说明 |
//! | --- | --- |
//! | `GET\|POST /cookiecloud/` | 服务说明（纯文本） |
//! | `POST /cookiecloud/update` | 保存密文；配置了 `COOKIECLOUD_AUTH_HEADER` 时核对 `X-CookieCloud-Auth` |
//! | `GET /cookiecloud/get/{uuid}` | 读取密文 |
//! | `POST /cookiecloud/get/{uuid}` | 读取密文；请求体带密码时返回解密后的数据，解不开时为 `null` |
//!
//! 本地服务没有启用时一律 400。请求体可以用 gzip 压缩；用户 KEY 只允许字母与数字，因此不能指向数据目录以外。
//!
//! 与 Python 的差异：
//! - 启用状态与认证头先于读取请求体检查（Python 先解析 JSON，语法错误先报 422），未通过时不缓冲正文；
//! - 没有设置认证头时，最多保存 20 个用户 KEY、共 256 MiB，超过时为 507（Python 没有上限）；
//! - 请求体压缩前后都不超过 64 MiB，超过时为 413（Python 没有上限）；密文本身的上限同为 50 MiB。

use std::borrow::Cow;

use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use mp_cookiecloud::store::{self, GunzipError, MAX_BODY_BYTES, MAX_ENCRYPTED_CHARS};
use serde_json::{Value, json};

use crate::AppState;
use crate::registry::{Guard, Route, route};
use crate::response::{self, ApiError, Fields, ValidationIssue, is_json_content_type};
use crate::routes::history::content_type;

const ROOT_TEXT: &str = "Hello MoviePilot! COOKIECLOUD API ROOT = /cookiecloud";
const AUTH_HEADER: &str = "x-cookiecloud-auth";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/cookiecloud/",
            Guard::CookieCloud,
            &[],
            get(root),
        )
        .root(),
        route(
            Method::POST,
            "/cookiecloud/",
            Guard::CookieCloud,
            &[],
            post(root),
        )
        .root(),
        route(
            Method::POST,
            "/cookiecloud/update",
            Guard::CookieCloudUpdate,
            &[],
            post(update),
        )
        .root(),
        route(
            Method::GET,
            "/cookiecloud/get/{uuid}",
            Guard::CookieCloud,
            &[],
            get(read),
        )
        .root(),
        route(
            Method::POST,
            "/cookiecloud/get/{uuid}",
            Guard::CookieCloud,
            &[],
            post(read_with_password),
        )
        .root(),
    ]
}

/// `verify_server_enabled` 与 `verify_update_auth`。
pub(crate) fn verify(state: &AppState, headers: &HeaderMap, update: bool) -> Result<(), ApiError> {
    let service = state.auth()?;
    let settings = service.settings();
    if !settings.cookiecloud_enable_local.unwrap_or(false) {
        return Err(ApiError::bad_request("本地CookieCloud服务器未启用"));
    }
    if !update {
        return Ok(());
    }
    let expected = settings
        .cookiecloud_auth_header
        .as_deref()
        .map(mp_config::py_strip)
        .unwrap_or_default();
    if expected.is_empty() {
        return Ok(());
    }
    // 请求头按 Latin-1 解码。任一方含非 ASCII 字符时 Python 的比较函数抛出异常（500），这里照常比较。
    let provided: String = headers
        .get(AUTH_HEADER)
        .map(|value| value.as_bytes().iter().map(|b| char::from(*b)).collect())
        .unwrap_or_default();
    if mp_auth::lax::constant_time_eq(
        mp_config::py_strip(&provided).as_bytes(),
        expected.as_bytes(),
    ) {
        Ok(())
    } else {
        Err(ApiError::forbidden("CookieCloud认证失败"))
    }
}

fn too_large() -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大")
}

/// 读取请求体，`Content-Encoding: gzip` 时解压；读完后在阻塞线程上解析，`parse` 的第二个参数是内容类型。
///
/// `FastAPI` 不把没有 `Content-Type` 的请求体当作 JSON，这里换成空类型。
async fn parse_body<T: Send + 'static>(
    headers: &HeaderMap,
    body: Body,
    parse: impl FnOnce(&[u8], Option<&str>) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let body = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| too_large())?;
    let gzip = headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|value| value.as_bytes() == b"gzip");
    let kind = content_type(headers).unwrap_or_default().to_owned();
    tokio::task::spawn_blocking(move || {
        let unreadable = || ApiError::bad_request("There was an error parsing the body");
        let body: Cow<'_, [u8]> = if gzip {
            match store::gunzip(&body, MAX_BODY_BYTES) {
                Ok(body) => body.into(),
                Err(GunzipError::TooLarge) => return Err(too_large()),
                Err(GunzipError::Invalid) => return Err(unreadable()),
            }
        } else {
            body.as_ref().into()
        };
        if is_json_content_type(Some(&kind)) && std::str::from_utf8(&body).is_err() {
            return Err(unreadable());
        }
        Ok(parse(&body, Some(&kind)))
    })
    .await
    .map_err(|e| ApiError::internal(&e))?
}

/// 用户 KEY 的长度与字符校验（pydantic 先报长度，再报字符）。
fn uuid_issue(location: [&str; 2], uuid: &str) -> Option<ValidationIssue> {
    if uuid.is_empty() {
        return Some(ValidationIssue::new(
            &location,
            "String should have at least 1 character",
            "string_too_short",
        ));
    }
    if uuid.chars().count() > store::MAX_UUID_CHARS {
        return Some(ValidationIssue::new(
            &location,
            format!(
                "String should have at most {} characters",
                store::MAX_UUID_CHARS
            ),
            "string_too_long",
        ));
    }
    (!store::is_plain_uuid(uuid)).then(|| {
        ValidationIssue::new(
            &location,
            "String should match pattern '^[a-zA-Z0-9_-]+$'",
            "string_pattern_mismatch",
        )
    })
}

/// 路径参数解码后含斜杠时，Python 的路由不匹配。
fn plain_segment(uuid: &str) -> Result<(), ApiError> {
    if uuid.contains('/') {
        return Err(ApiError::not_found("Not Found"));
    }
    Ok(())
}

/// `GET|POST /cookiecloud/`。
async fn root() -> Response {
    let mut response = ROOT_TEXT.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// 上传内容（Python `CookieData`）：密文与用户 KEY。
fn cookie_data(body: &[u8], content_type: Option<&str>) -> Result<(String, String), ApiError> {
    let body = if no_body(body, content_type) {
        b""
    } else {
        body
    };
    let mut fields = Fields::parse_json_body(body, content_type);
    let encrypted = fields.required_str("encrypted");
    if let Some(encrypted) = &encrypted {
        if encrypted.is_empty() {
            fields.issues.push(ValidationIssue::new(
                &["body", "encrypted"],
                "String should have at least 1 character",
                "string_too_short",
            ));
        } else if encrypted.len() > MAX_ENCRYPTED_CHARS
            && encrypted.chars().count() > MAX_ENCRYPTED_CHARS
        {
            fields.issues.push(ValidationIssue::new(
                &["body", "encrypted"],
                format!("String should have at most {MAX_ENCRYPTED_CHARS} characters"),
                "string_too_long",
            ));
        }
    }
    let uuid = fields.required_str("uuid");
    if let Some(issue) = uuid
        .as_deref()
        .and_then(|uuid| uuid_issue(["body", "uuid"], uuid))
    {
        fields.issues.push(issue);
    }
    fields.finish()?;
    encrypted
        .zip(uuid)
        .ok_or_else(|| ApiError::internal(&"请求体无效"))
}

/// `POST /cookiecloud/update`：保存密文。
async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let (encrypted, uuid) = parse_body(&headers, body, cookie_data).await??;
    let (dir, open) = {
        let service = state.auth()?;
        let settings = service.settings();
        let header = settings.cookiecloud_auth_header.as_deref();
        let open = header.is_none_or(|value| mp_config::py_strip(value).is_empty());
        (settings.cookie_path(), open)
    };
    if open
        && !store::has_room(&dir, &uuid, &encrypted)
            .await
            .map_err(|e| ApiError::internal(&e))?
    {
        tracing::warn!(
            "本地 CookieCloud 没有设置认证头，保存的数据已到上限，拒绝新的上传；设置 COOKIECLOUD_AUTH_HEADER 后不再限制"
        );
        return Err(ApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "保存的数据已到上限，请在设定里填写 CookieCloud 认证头",
        ));
    }
    let same = store::save(&dir, &uuid, &encrypted)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let action = if same { "done" } else { "error" };
    Ok(response::raw(&json!({"action": action})))
}

/// 读取密文；没有保存过时为 404。
async fn load(state: &AppState, uuid: &str) -> Result<String, ApiError> {
    let dir = state.auth()?.settings().cookie_path();
    store::load(&dir, uuid)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(|| ApiError::not_found("Item not found"))
}

/// `GET /cookiecloud/get/{uuid}`：读取密文。
async fn read(
    State(state): State<AppState>,
    Path(uuid): Path<String>,
) -> Result<Response, ApiError> {
    plain_segment(&uuid)?;
    if let Some(issue) = uuid_issue(["path", "uuid"], &uuid) {
        return Err(ApiError::validation(vec![issue]));
    }
    let encrypted = load(&state, &uuid).await?;
    Ok(response::raw(&json!({"encrypted": encrypted})))
}

/// 没有请求体，或 JSON 请求体为 `null`；`FastAPI` 对两者同样处理。
fn no_body(body: &[u8], content_type: Option<&str>) -> bool {
    body.is_empty() || is_json_content_type(content_type) && body.trim_ascii() == b"null"
}

/// 可选的密码（Python `Optional[CookiePassword] = Body(None)`）：没有请求体时为 `None`。
fn password_fields(body: &[u8], content_type: Option<&str>) -> Option<(Option<String>, Fields)> {
    if no_body(body, content_type) {
        return None;
    }
    let mut fields = Fields::parse_json_body(body, content_type);
    let password = fields.required_str("password");
    Some((password, fields))
}

/// `POST /cookiecloud/get/{uuid}`：读取密文，带密码时解密。
async fn read_with_password(
    State(state): State<AppState>,
    Path(uuid): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    plain_segment(&uuid)?;
    let request = parse_body(&headers, body, password_fields).await?;
    let (password, body_issues) = match request {
        None => (None, Vec::new()),
        Some((password, fields)) => (password, fields.issues),
    };
    // JSON 语法错误在校验参数之前单独返回，其余问题先列路径参数。
    let syntax = body_issues
        .first()
        .is_some_and(|issue| issue.error_type == "json_invalid");
    let mut issues: Vec<ValidationIssue> = uuid_issue(["path", "uuid"], &uuid)
        .filter(|_| !syntax)
        .into_iter()
        .collect();
    issues.extend(body_issues);
    if !issues.is_empty() {
        return Err(ApiError::validation(issues));
    }
    let encrypted = load(&state, &uuid).await?;
    let Some(password) = password else {
        return Ok(response::raw(&json!({"encrypted": encrypted})));
    };
    let data =
        tokio::task::spawn_blocking(move || store::decrypt_payload(&uuid, &password, &encrypted))
            .await
            .map_err(|e| ApiError::internal(&e))?;
    Ok(response::raw(&data.unwrap_or(Value::Null)))
}
