//! `/login`：密码登录与首次初始化（Python `app/api/endpoints/login.py`）。
//!
//! `/login/github-auth/*` 属于 `github.py`，不在本模块。

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use mp_auth::service::{AuthService, InitializationRequest, LoginError};
use mp_auth::throttle::build_login_throttle_key;
use serde_json::{Value, json};

use crate::AppState;
use crate::extract::{is_https, request_cookie};
use crate::proxy::{client_info, outer_proxy};
use crate::registry::{Guard, Route, route};
use crate::response::{self, ApiError, Fields, ValidationIssue};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::POST,
            "/login/access-token",
            Guard::Public,
            &[],
            post(access_token),
        ),
        route(
            Method::GET,
            "/login/initialization",
            Guard::Public,
            &[],
            get(initialization_status),
        ),
        route(
            Method::POST,
            "/login/initialization",
            Guard::Public,
            &[],
            post(initialize),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 表单
// ---------------------------------------------------------------------------

/// 读取表单字段（`multipart/form-data` 或 `application/x-www-form-urlencoded`），同名取最后一个。
pub(crate) async fn read_form(request: Request) -> Result<Vec<(String, String)>, ApiError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let parse_error = || {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "There was an error parsing the body",
        )
    };
    if content_type.starts_with("multipart/form-data") {
        let mut multipart = Multipart::from_request(request, &())
            .await
            .map_err(|_| parse_error())?;
        let mut fields = Vec::new();
        while let Some(field) = multipart.next_field().await.map_err(|_| parse_error())? {
            let name = field.name().unwrap_or_default().to_owned();
            let value = field.text().await.map_err(|_| parse_error())?;
            fields.push((name, value));
        }
        Ok(fields)
    } else if content_type.starts_with("application/x-www-form-urlencoded") {
        let body = Bytes::from_request(request, &())
            .await
            .map_err(|_| parse_error())?;
        Ok(form_urlencoded::parse(&body)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect())
    } else {
        // Starlette 对其他类型返回空表单。
        Ok(Vec::new())
    }
}

/// `FastAPI` 表单字段：空串按未提供处理。
fn form_value(form: &[(String, String)], name: &str) -> Option<String> {
    form.iter()
        .rev()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty())
}

struct LoginForm {
    username: String,
    password: String,
    otp_password: Option<String>,
}

/// `OAuth2PasswordRequestForm` + `otp_password` 的校验（按声明顺序报告问题）。
fn parse_login_form(form: &[(String, String)]) -> Result<LoginForm, ApiError> {
    let mut issues = Vec::new();
    if form_value(form, "grant_type").is_some_and(|g| g != "password") {
        issues.push(ValidationIssue::new(
            &["body", "grant_type"],
            "String should match pattern '^password$'",
            "string_pattern_mismatch",
        ));
    }
    let username = form_value(form, "username");
    if username.is_none() {
        issues.push(ValidationIssue::new(
            &["body", "username"],
            "Field required",
            "missing",
        ));
    }
    let password = form_value(form, "password");
    if password.is_none() {
        issues.push(ValidationIssue::new(
            &["body", "password"],
            "Field required",
            "missing",
        ));
    }
    match (username, password) {
        (Some(username), Some(password)) if issues.is_empty() => Ok(LoginForm {
            username,
            password,
            otp_password: form_value(form, "otp_password"),
        }),
        _ => Err(ApiError::validation(issues)),
    }
}

// ---------------------------------------------------------------------------
// 登录
// ---------------------------------------------------------------------------

/// 外层还有反向代理却没有列入可信地址时提示一次：登录限流会把所有访客当成同一个人，别人连续输错就会连带锁住主人。
fn note_outer_proxy(state: &AppState, request: &Request) {
    static NOTED: std::sync::Once = std::sync::Once::new();
    let found = outer_proxy(
        state.trusted_proxies(),
        request.extensions(),
        request.headers(),
    );
    if let Some(address) = found {
        NOTED.call_once(|| {
            tracing::warn!(
                "登录请求经过了外层反向代理 {address}，所有访客都会算作这一个地址，别人连续输错密码会连带锁住你。\
                 它若是你自己的代理，请把环境变量 FORWARDED_ALLOW_IPS 设为 127.0.0.1,{address}"
            );
        });
    }
}

/// `POST /login/access-token`：密码（+ OTP）登录，原样返回 `Token`。
async fn access_token(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let client = client_info(
        state.trusted_proxies(),
        request.extensions(),
        request.headers(),
    );
    note_outer_proxy(&state, &request);
    let headers = request.headers().clone();
    let form = parse_login_form(&read_form(request).await?)?;

    // 连续失败后按指数退避拒绝，先于任何凭据校验。
    let throttle = service.throttle();
    let key = build_login_throttle_key(client.host.as_deref(), Some(&form.username));
    let _attempt = throttle.begin(&key).map_err(|retry_after| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "登录尝试过于频繁，请稍后重试",
        )
        .with_header("retry-after", retry_after.to_string())
    })?;
    let user = match service
        .authenticate_password(&form.username, &form.password, form.otp_password.as_deref())
        .await
    {
        Ok(user) => user,
        Err(LoginError::MfaRequired) => {
            // 密码已通过才提示二次验证；不计入失败次数。
            let body = json!({
                "success": false,
                "message": "需要二次验证",
                "data": { "mfa_methods": ["otp"] },
            });
            return Ok((
                StatusCode::UNAUTHORIZED,
                [("x-mfa-required", "true")],
                Json(body),
            )
                .into_response());
        }
        Err(LoginError::Invalid) => {
            throttle.record_failure(&key);
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "用户名或密码错误"));
        }
        Err(error @ LoginError::Busy) => {
            return Err(
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, error.to_string())
                    .with_header("retry-after", "2"),
            );
        }
        Err(LoginError::Db(error)) => return Err(ApiError::internal(&error)),
    };
    throttle.record_success(&key);
    token_with_cookie(&service, &user, &headers, is_https(&client, &headers))
}

/// 生成 `Token` 并按需写资源令牌 Cookie（登录、通行密钥登录共用）。
pub(crate) fn token_with_cookie(
    service: &AuthService,
    user: &mp_auth::store::UserRecord,
    headers: &HeaderMap,
    secure: bool,
) -> Result<Response, ApiError> {
    let (body, level) = service.token_response(user)?;
    let payload = service.login_payload(user, level);
    let existing = request_cookie(headers, &service.cookie_name());
    let mut response = response::raw(&body);
    if let Some(cookie) = service.resource_cookie(existing.as_deref(), &payload, secure)
        && let Ok(value) = cookie.parse()
    {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// 首次初始化
// ---------------------------------------------------------------------------

/// `GET /login/initialization`。
async fn initialization_status(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let (initialized, configured_username) = service.initialization_status().await?;
    Ok(response::ok(json!({
        "initialized": initialized,
        "configured_username": configured_username,
    })))
}

const PASSWORD_SHAPE_MESSAGE: &str =
    "密码需要同时包含字母、数字、特殊字符中的至少两项，且长度为 6-50 位";

/// Python 正则 `^(?![a-zA-Z]+$)(?!\d+$)(?![^\da-zA-Z\s]+$).{6,50}$`（`re.match`，`$` 可匹配结尾换行前）。
#[must_use]
pub fn password_shape_ok(value: &str) -> bool {
    let body = value.strip_suffix('\n').unwrap_or(value);
    if body.contains('\n') {
        return false;
    }
    let len = body.chars().count();
    if !(6..=50).contains(&len) {
        return false;
    }
    // Python `\d` 还包括其他文字的十进制数字，这里只认 ASCII 数字（见 crate 文档）。
    let is_digit = |c: char| c.is_ascii_digit();
    let all_letters = body.chars().all(|c| c.is_ascii_alphabetic());
    let all_digits = body.chars().all(is_digit);
    let all_special = body
        .chars()
        .all(|c| !is_digit(c) && !c.is_ascii_alphabetic() && !c.is_whitespace());
    !(all_letters || all_digits || all_special)
}

fn length_message(kind: &str, limit: usize) -> String {
    let plural = if limit == 1 { "" } else { "s" };
    format!("String should have {kind} {limit} character{plural}")
}

/// `InitializationRequest` 的字段校验。
fn check_string(
    fields: &mut Fields,
    name: &'static str,
    strip: bool,
    min: usize,
    max: usize,
    shape: bool,
) -> Option<String> {
    let value = if let Some(Value::String(s)) = fields.raw(name).cloned() {
        if strip { s.trim().to_owned() } else { s }
    } else {
        fields.required_str(name)?;
        return None;
    };
    let len = value.chars().count();
    let issue = if len < min {
        Some(ValidationIssue::new(
            &["body", name],
            length_message("at least", min),
            "string_too_short",
        ))
    } else if len > max {
        Some(ValidationIssue::new(
            &["body", name],
            length_message("at most", max),
            "string_too_long",
        ))
    } else if shape && !password_shape_ok(&value) {
        Some(ValidationIssue::new(
            &["body", name],
            format!("Value error, {PASSWORD_SHAPE_MESSAGE}"),
            "value_error",
        ))
    } else {
        None
    };
    if let Some(issue) = issue {
        fields.issues.push(issue);
        return None;
    }
    Some(value)
}

fn parse_initialization(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<InitializationRequest, ApiError> {
    let mut fields = Fields::parse_json_body(body, content_type);
    if !fields.body_ok() {
        return Err(ApiError::validation(fields.issues));
    }
    let username = check_string(&mut fields, "username", true, 1, 50, false);
    let password = check_string(&mut fields, "password", false, 6, 50, true);
    let confirm = check_string(&mut fields, "confirm_password", false, 6, 50, true);
    let api_key = check_string(&mut fields, "api_key", true, 16, 256, false);
    match (username, password, confirm, api_key) {
        (Some(username), Some(password), Some(confirm), Some(api_key))
            if fields.issues.is_empty() =>
        {
            if password != confirm {
                return Err(ApiError::validation(vec![ValidationIssue::new(
                    &["body"],
                    "Value error, 两次输入的密码不一致",
                    "value_error",
                )]));
            }
            Ok(InitializationRequest {
                username,
                password,
                api_key,
            })
        }
        _ => Err(ApiError::validation(fields.issues)),
    }
}

/// `POST /login/initialization`：创建首个超级管理员并保存 API 密钥。
async fn initialize(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let request = parse_initialization(&body, content_type)?;
    service.initialize(&request).await.map_err(|e| {
        ApiError::new(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST),
            e.message,
        )
    })?;
    Ok(response::ok(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_shape_matches_python_regex() {
        // 期望值由 Python `re.match` 得出。
        let long_ok = "a1".repeat(25);
        let long_bad = "a1".repeat(26);
        let cases = [
            ("abcdef", false),
            ("123456", false),
            ("!@#$%^", false),
            ("abc123", true),
            ("abc!@#", true),
            ("123!@#", true),
            ("abcde", false),
            ("abc 123", true),
            ("      ", true),
            ("abcdef\n", false),
            ("abc123\n", true),
            ("abc\n123", false),
            (long_ok.as_str(), true),
            (long_bad.as_str(), false),
            ("пароль1", true),
            ("пароль", false),
            ("١٢٣abc", true),
        ];
        for (value, expected) in cases {
            assert_eq!(password_shape_ok(value), expected, "{value:?}");
        }
    }
}
