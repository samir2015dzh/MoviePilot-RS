//! `/mfa`：OTP 与通行密钥（Python `app/api/endpoints/mfa.py`）。

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::otp;
use mp_auth::store::{self, NewPasskey, UserRecord};
use mp_auth::webauthn::{self, ChallengePurpose, RegistrationError, StoredCredential};
use serde_json::{Value, json};

use crate::AppState;
use crate::extract::{CurrentActiveUser, is_https};
use crate::proxy::client_info;
use crate::query::PAGINATION;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields};
use crate::routes::login::token_with_cookie;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    let user = Guard::ActiveUser;
    vec![
        route(
            Method::POST,
            "/mfa/otp/generate",
            user,
            &[],
            post(otp_generate),
        ),
        route(Method::POST, "/mfa/otp/verify", user, &[], post(otp_verify)),
        route(
            Method::POST,
            "/mfa/otp/disable",
            user,
            &[],
            post(otp_disable),
        ),
        route(
            Method::POST,
            "/mfa/passkey/register/start",
            user,
            &[],
            post(passkey_register_start),
        ),
        route(
            Method::POST,
            "/mfa/passkey/register/finish",
            user,
            &[],
            post(passkey_register_finish),
        ),
        route(
            Method::POST,
            "/mfa/passkey/authenticate/start",
            Guard::Public,
            &[],
            post(passkey_authenticate_start),
        ),
        route(
            Method::POST,
            "/mfa/passkey/authenticate/finish",
            Guard::Public,
            &[],
            post(passkey_authenticate_finish),
        ),
        route(
            Method::GET,
            "/mfa/passkey/list",
            user,
            PAGINATION,
            get(passkey_list),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: None,
        }),
        route(
            Method::POST,
            "/mfa/passkey/delete",
            user,
            &[],
            post(passkey_delete),
        ),
    ]
}

fn content_type(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
}

fn json_fields(headers: &HeaderMap, body: &Bytes) -> Fields {
    Fields::parse_json_body(body, content_type(headers))
}

// ---------------------------------------------------------------------------
// OTP
// ---------------------------------------------------------------------------

/// `POST /mfa/otp/generate`：生成 OTP 密钥与 URI（尚未启用）。
async fn otp_generate(CurrentActiveUser(user): CurrentActiveUser) -> Response {
    let (secret, uri) = otp::generate_secret_key(&user.name);
    let success = !secret.is_empty();
    response::reply(success, "", json!({ "secret": secret, "uri": uri }))
}

/// `POST /mfa/otp/verify`：校验验证码后启用 OTP。
async fn otp_verify(
    State(state): State<AppState>,
    CurrentActiveUser(user): CurrentActiveUser,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let uri = fields.required_str("uri");
    let code = fields.required_str("otpPassword");
    fields.finish()?;
    let (uri, code) = (uri.unwrap_or_default(), code.unwrap_or_default());
    if !otp::is_legal(&uri, &code) {
        return Ok(response::fail("验证码错误"));
    }
    let service = state.auth()?;
    store::update_otp_by_name(service.pool(), &user.name, true, &otp::get_secret(&uri)).await?;
    Ok(response::ok(Value::Null))
}

/// `POST /mfa/otp/disable`：确认密码后关闭 OTP。
async fn otp_disable(
    State(state): State<AppState>,
    CurrentActiveUser(user): CurrentActiveUser,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let password = fields.required_str("password");
    fields.finish()?;
    let service = state.auth()?;
    if !service
        .verify_user_password(user.id, &password.unwrap_or_default())
        .await?
    {
        return Ok(response::fail("密码错误"));
    }
    store::update_otp_by_name(service.pool(), &user.name, false, "").await?;
    Ok(response::ok(Value::Null))
}

// ---------------------------------------------------------------------------
// 通行密钥
// ---------------------------------------------------------------------------

fn stored_credentials(passkeys: &[store::PasskeyRecord]) -> Vec<StoredCredential> {
    passkeys
        .iter()
        .map(|pk| StoredCredential {
            credential_id: pk.credential_id.clone(),
            transports: pk.transports.clone(),
        })
        .collect()
}

fn nickname(user: &UserRecord) -> Option<String> {
    user.settings
        .as_ref()
        .and_then(|s| s.get("nickname"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// `POST /mfa/passkey/register/start`：生成注册选项与一次性事务令牌。
async fn passkey_register_start(
    State(state): State<AppState>,
    CurrentActiveUser(user): CurrentActiveUser,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let result: Result<Value, String> = async {
        let existing = store::passkeys_by_user(service.pool(), user.id, None)
            .await
            .map_err(|e| e.to_string())?;
        let rp = service.relying_party()?;
        let (options, challenge) = webauthn::registration_options(
            &rp,
            user.id,
            &user.name,
            nickname(&user).as_deref(),
            &stored_credentials(&existing),
            &webauthn::random_challenge(),
        );
        let token =
            service
                .challenges()
                .issue(challenge, ChallengePurpose::Registration, Some(user.id));
        Ok(json!({ "options": options, "transaction_token": token }))
    }
    .await;
    Ok(match result {
        Ok(data) => response::ok(data),
        Err(error) => {
            tracing::error!("生成PassKey注册选项失败: {error}");
            response::fail(&format!("生成注册选项失败: {error}"))
        }
    })
}

/// 注册响应里的 `transports`：必须是全为字符串的列表。
fn registration_transports(credential: &Value) -> Option<String> {
    let items = credential.get("response")?.get("transports")?.as_array()?;
    let values: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
    (values.len() == items.len()).then(|| values.join(","))
}

/// `POST /mfa/passkey/register/finish`：校验注册响应并保存凭证。
async fn passkey_register_finish(
    State(state): State<AppState>,
    CurrentActiveUser(user): CurrentActiveUser,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let credential = fields.required_object("credential");
    let transaction_token = fields.required_str("transaction_token");
    let name = fields.defaulted_str("name");
    fields.finish()?;
    let credential = credential.unwrap_or_default();
    let transaction_token = transaction_token.unwrap_or_default();
    let name = name.flatten().unwrap_or_else(|| "通行密钥".to_owned());
    let service = state.auth()?;

    let challenge = service
        .challenges()
        .consume(&transaction_token, ChallengePurpose::Registration);
    let Some(challenge) = challenge.filter(|c| c.user_id == Some(user.id)) else {
        return Ok(response::fail("注册请求已失效，请重新发起注册"));
    };
    let verified = service
        .relying_party()
        .map_err(|_| RegistrationError::Other("ValueError"))
        .and_then(|rp| webauthn::verify_registration(&credential, &challenge.challenge, &rp));
    let registered = match verified {
        Ok(registered) => registered,
        Err(RegistrationError::OriginMismatch) => {
            return Ok(response::fail(
                "访问域名与系统配置不一致，请使用配置的域名重试",
            ));
        }
        Err(RegistrationError::Verification(reason)) => {
            tracing::warn!("PassKey注册验证失败: {reason}");
            return Ok(response::fail("通行密钥注册验证失败，请重新发起注册后重试"));
        }
        Err(RegistrationError::Other(reason)) => {
            tracing::error!("注册PassKey失败: {reason}");
            return Ok(response::fail("通行密钥注册失败，请稍后重试"));
        }
    };
    let transports = registration_transports(&credential);
    let stored_name = if name.is_empty() {
        "通行密钥"
    } else {
        name.as_str()
    };
    let saved = store::create_passkey(
        service.pool(),
        &NewPasskey {
            user_id: user.id,
            credential_id: &registered.credential_id,
            public_key: &registered.public_key,
            sign_count: registered.sign_count,
            name: stored_name,
            aaguid: Some(&registered.aaguid),
            transports: transports.as_deref(),
        },
    )
    .await;
    if let Err(error) = saved {
        tracing::error!("注册PassKey失败: {error}");
        return Ok(response::fail("通行密钥注册失败，请稍后重试"));
    }
    tracing::info!("用户 {} 成功注册PassKey: {name}", user.name);
    Ok(response::reply(true, "通行密钥注册成功", Value::Null))
}

/// `POST /mfa/passkey/authenticate/start`：生成认证选项（可选限定用户名）。
async fn passkey_authenticate_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let username = fields.optional_str("username");
    fields.finish()?;
    let username = username.flatten().filter(|u| !u.is_empty());
    let service = state.auth()?;
    let result: Result<Option<Value>, String> = async {
        let mut existing = Vec::new();
        let mut user_id = None;
        if let Some(username) = username {
            let user = store::user_by_name(service.pool(), &username)
                .await
                .map_err(|e| e.to_string())?;
            let Some(user) = user else {
                return Ok(None);
            };
            let passkeys = store::passkeys_by_user(service.pool(), user.id, None)
                .await
                .map_err(|e| e.to_string())?;
            if passkeys.is_empty() {
                return Ok(None);
            }
            existing = stored_credentials(&passkeys);
            user_id = Some(user.id);
        }
        let rp = service.relying_party()?;
        let (options, challenge) =
            webauthn::authentication_options(&rp, &existing, &webauthn::random_challenge());
        let token =
            service
                .challenges()
                .issue(challenge, ChallengePurpose::Authentication, user_id);
        Ok(Some(
            json!({ "options": options, "transaction_token": token }),
        ))
    }
    .await;
    Ok(match result {
        Ok(Some(data)) => response::ok(data),
        Ok(None) => response::fail("认证失败"),
        Err(error) => {
            tracing::error!("生成PassKey认证选项失败: {error}");
            response::fail("认证失败")
        }
    })
}

/// 认证断言请求体上限；正常只有几 KB。
const MAX_ASSERTION_BYTES: usize = 256 * 1024;

/// `POST /mfa/passkey/authenticate/finish`：校验断言，原样返回 `Token` 并写资源令牌 Cookie。
async fn passkey_authenticate_finish(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    // 不用登录就能调用，限制正文大小。
    let body = axum::body::to_bytes(body, MAX_ASSERTION_BYTES)
        .await
        .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大"))?;
    let mut fields = json_fields(&parts.headers, &body);
    let credential = fields.required_object("credential");
    let transaction_token = fields.required_str("transaction_token");
    fields.finish()?;
    let credential = credential.unwrap_or_default();
    let transaction_token = transaction_token.unwrap_or_default();
    let service = state.auth()?;
    let failed = || ApiError::new(StatusCode::UNAUTHORIZED, "认证失败");

    let Some(challenge) = service
        .challenges()
        .consume(&transaction_token, ChallengePurpose::Authentication)
    else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "认证请求已失效"));
    };
    // credential.get("id") or credential.get("rawId")：取第一个真值。
    let raw_id = [credential.get("id"), credential.get("rawId")]
        .into_iter()
        .flatten()
        .find(|v| mp_auth::lax::py_truthy(v));
    let Some(Value::String(raw_id)) = raw_id else {
        tracing::warn!("PassKey认证失败，提供的凭证无效: 无效的凭证");
        return Err(failed());
    };
    let credential_id = webauthn::standardize_credential_id(raw_id);

    let result: Result<Option<UserRecord>, sqlx::Error> = async {
        let Some(passkey) = store::passkey_by_credential_id(service.pool(), &credential_id).await?
        else {
            return Ok(None);
        };
        let Some(user) = store::user_by_id(service.pool(), passkey.user_id)
            .await?
            .filter(|u| u.is_active)
        else {
            return Ok(None);
        };
        if challenge.user_id.is_some_and(|id| id != user.id) {
            return Ok(None);
        }
        let Ok(rp) = service.relying_party() else {
            return Ok(None);
        };
        let (ok, new_count) = webauthn::verify_authentication(
            &credential,
            &challenge.challenge,
            &passkey.public_key,
            passkey.sign_count,
            &rp,
        );
        if !ok
            || !store::compare_and_update_sign_count(
                service.pool(),
                passkey.id,
                passkey.sign_count,
                new_count,
            )
            .await?
        {
            return Ok(None);
        }
        Ok(Some(user))
    }
    .await;
    let user = match result {
        Ok(Some(user)) => user,
        Ok(None) => return Err(failed()),
        Err(error) => {
            tracing::error!("PassKey认证失败: {error}");
            return Err(failed());
        }
    };
    tracing::info!("用户 {} 通过PassKey认证成功", user.name);
    let client = client_info(state.trusted_proxies(), &parts.extensions, &parts.headers);
    let secure = is_https(&client, &parts.headers);
    token_with_cookie(&service, &user, &parts.headers, secure).map_err(|error| {
        tracing::error!("PassKey认证失败: {}", error.message);
        failed()
    })
}

/// `GET /mfa/passkey/list`：当前用户的通行密钥（可选分页，`X-Total-Count` 为总数）。
async fn passkey_list(
    State(state): State<AppState>,
    CurrentActiveUser(user): CurrentActiveUser,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let window = response::resolve_pagination(ctx.query.int("page"), ctx.query.int("count"));
    let result: Result<(Vec<Value>, i64), sqlx::Error> = async {
        let passkeys = store::passkeys_by_user(service.pool(), user.id, window).await?;
        let total = store::count_passkeys_by_user(service.pool(), user.id).await?;
        let items = passkeys
            .iter()
            .map(|pk| {
                json!({
                    "id": pk.id,
                    "name": pk.name,
                    "created_at": pk.created_at,
                    "last_used_at": pk.last_used_at,
                    "aaguid": pk.aaguid,
                    "transports": pk.transports,
                })
            })
            .collect();
        Ok((items, total))
    }
    .await;
    let (items, total) = match result {
        Ok(found) => found,
        Err(error) => {
            tracing::error!("获取PassKey列表失败: {error}");
            return Ok(response::fail(&format!("获取列表失败: {error}")));
        }
    };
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

/// `POST /mfa/passkey/delete`：确认密码后删除自己的通行密钥。
async fn passkey_delete(
    State(state): State<AppState>,
    CurrentActiveUser(user): CurrentActiveUser,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let passkey_id = fields.required_int("passkey_id");
    let password = fields.required_str("password");
    fields.finish()?;
    let (passkey_id, password) = (passkey_id.unwrap_or_default(), password.unwrap_or_default());
    let service = state.auth()?;
    let result: Result<Option<bool>, sqlx::Error> = async {
        if !service.verify_user_password(user.id, &password).await? {
            return Ok(None);
        }
        Ok(Some(
            store::delete_passkey(service.pool(), passkey_id, user.id).await?,
        ))
    }
    .await;
    Ok(match result {
        Ok(None) => response::fail("密码错误"),
        Ok(Some(true)) => {
            tracing::info!("用户 {} 删除了PassKey: {passkey_id}", user.name);
            response::reply(true, "通行密钥已删除", Value::Null)
        }
        Ok(Some(false)) => response::fail("通行密钥不存在或无权删除"),
        Err(error) => {
            tracing::error!("删除PassKey失败: {error}");
            response::fail(&format!("删除失败: {error}"))
        }
    })
}
