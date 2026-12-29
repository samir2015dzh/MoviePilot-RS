//! 与 Python 版对拍：`contracts/auth/*.json` 由 `scripts/export_auth_contract.py` 在 Python 仓导出。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mp_auth::throttle::{LoginThrottle, build_login_throttle_key};
use mp_auth::token::{
    Purpose, TokenClaims, TokenConfig, TokenError, create_access_token, decode_access_token,
    unix_now,
};
use mp_auth::webauthn::{self, RegistrationError, RelyingParty, StoredCredential};
use mp_auth::{b64, otp, password, permissions};
use serde_json::{Value, json};

fn load(name: &str) -> Value {
    let path = format!("{}/../../contracts/auth/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).expect("读取契约文件"))
        .expect("解析契约文件")
}

fn opt_str(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn token_config(doc: &Value) -> TokenConfig {
    let keys = &doc["keys"];
    TokenConfig {
        secret_key: keys["secret_key"].as_str().unwrap().to_owned(),
        resource_secret_key: keys["resource_secret_key"].as_str().unwrap().to_owned(),
        access_token_expire_minutes: keys["access_token_expire_minutes"].as_i64().unwrap(),
        resource_access_token_expire_seconds: keys["resource_access_token_expire_seconds"]
            .as_i64()
            .unwrap(),
    }
}

#[test]
fn tokens_encode_byte_identical() {
    let doc = load("tokens.json");
    let config = token_config(&doc);
    for case in doc["encode"].as_array().unwrap() {
        let input = &case["input"];
        let userid = match &input["userid"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let claims = TokenClaims {
            userid,
            username: input["username"].as_str().unwrap().to_owned(),
            super_user: input["super_user"].as_bool(),
            level: input["level"].as_i64(),
            purpose: if input["purpose"] == "resource" {
                Purpose::Resource
            } else {
                Purpose::Authentication
            },
            expires_delta: input["expires_delta_seconds"].as_i64(),
            agent_channel: opt_str(&input["agent_channel"]),
            agent_channel_user: opt_str(&input["agent_channel_user"]),
            agent_authorization_id: opt_str(&input["agent_authorization_id"]),
            agent_operation: opt_str(&input["agent_operation"]),
            agent_method: opt_str(&input["agent_method"]),
            agent_path: opt_str(&input["agent_path"]),
            credential: None,
        };
        #[allow(clippy::cast_precision_loss)]
        let now = case["now"].as_i64().unwrap() as f64;
        let result = create_access_token(&config, &claims, now);
        let id = &case["id"];
        match case["output"].get("token") {
            Some(token) => assert_eq!(result.as_deref().ok(), token.as_str(), "{id}"),
            None => assert_eq!(
                result.unwrap_err().to_string(),
                case["output"]["error"].as_str().unwrap(),
                "{id}"
            ),
        }
    }
}

#[test]
fn tokens_decode_like_python() {
    let doc = load("tokens.json");
    let config = token_config(&doc);
    let now = unix_now();
    for case in doc["decode"].as_array().unwrap() {
        let id = &case["id"];
        let purpose = if case["purpose"] == "resource" {
            Purpose::Resource
        } else {
            Purpose::Authentication
        };
        let result = decode_access_token(&config, case["token"].as_str(), purpose, now);
        let output = &case["output"];
        if let Some(payload) = output.get("payload") {
            let payload_json = serde_json::to_value(result.expect("应当解码成功")).unwrap();
            assert_eq!(&payload_json, payload, "{id}");
        } else if let Some(error) = output.get("error") {
            assert_eq!(
                result.unwrap_err().to_string(),
                error.as_str().unwrap(),
                "{id}"
            );
        } else {
            let Err(TokenError::Payload(kind)) = result else {
                panic!("{id}: 应当是载荷类型错误，实际 {result:?}");
            };
            assert_eq!(kind, output["error_type"].as_str().unwrap(), "{id}");
        }
    }
}

#[test]
fn bcrypt_hashes_and_legacy_truncation() {
    let doc = load("passwords.json");
    assert_eq!(doc["max_bytes"], password::BCRYPT_PASSWORD_MAX_BYTES);
    assert_eq!(doc["rounds"], password::BCRYPT_ROUNDS);
    for case in doc["hashes"].as_array().unwrap() {
        let id = &case["id"];
        let pw = case["password"].as_str().unwrap();
        let salt = password::decode_salt(case["salt"].as_str().unwrap()).unwrap();
        let primary = password::hash_with_salt(pw, password::BCRYPT_ROUNDS, salt);
        match case["get_password_hash"].get("hash") {
            Some(hash) => assert_eq!(primary.as_deref().ok(), hash.as_str(), "{id}"),
            None => assert_eq!(
                primary.unwrap_err().to_string(),
                case["get_password_hash"]["error"].as_str().unwrap(),
                "{id}"
            ),
        }
        // Python 的 cost 4 哈希用 bcrypt.hashpw 直接生成（不截断、不报错）：只能校验。
        assert!(
            password::verify_password(pw, case["cost4_hash"].as_str().unwrap()),
            "{id}"
        );
    }
    for case in doc["verify"].as_array().unwrap() {
        assert_eq!(
            password::verify_password(
                case["password"].as_str().unwrap(),
                case["hash"].as_str().unwrap()
            ),
            case["result"].as_bool().unwrap(),
            "{}",
            case["id"]
        );
    }
}

#[test]
fn otp_codes_uris_and_parsing() {
    let doc = load("otp.json");
    for entry in doc["codes"].as_array().unwrap() {
        let secret = entry["secret"].as_str().unwrap();
        for code in entry["codes"].as_array().unwrap() {
            let time = code["time"].as_i64().unwrap();
            assert_eq!(
                otp::code_at(secret, time).as_deref(),
                code["code"].as_str(),
                "{secret}@{time}"
            );
        }
    }
    for case in doc["verify"].as_array().unwrap() {
        #[allow(clippy::cast_precision_loss)]
        let time = case["time"].as_i64().unwrap() as f64;
        assert_eq!(
            otp::check_at(
                case["secret"].as_str().unwrap(),
                case["code"].as_str().unwrap(),
                time
            ),
            case["check_result"].as_bool().unwrap(),
            "{}",
            case["id"]
        );
    }
    for case in doc["provisioning"].as_array().unwrap() {
        let username = case["username"].as_str().unwrap();
        let uri = otp::provisioning_uri(case["secret"].as_str().unwrap(), username);
        assert_eq!(uri, case["uri"].as_str().unwrap(), "{username}");
        assert_eq!(
            otp::get_secret(&uri),
            case["get_secret"].as_str().unwrap(),
            "{username}"
        );
    }
    for case in doc["parse_uri"].as_array().unwrap() {
        let id = &case["id"];
        let uri = case["uri"].as_str().unwrap();
        let parsed = otp::parse_uri_secret(uri);
        assert_eq!(parsed.as_deref(), case["output"]["secret"].as_str(), "{id}");
        assert_eq!(
            otp::get_secret(uri),
            case["get_secret"].as_str().unwrap(),
            "{id}"
        );
    }
}

#[test]
fn login_throttle_sequences() {
    let doc = load("throttle.json");
    let constants = &doc["constants"];
    assert_eq!(
        constants["max_failures"],
        mp_auth::throttle::LOGIN_MAX_FAILURES
    );
    assert_eq!(
        constants["base_lock_seconds"],
        mp_auth::throttle::LOGIN_BASE_LOCK_SECONDS
    );
    assert_eq!(
        constants["max_lock_seconds"],
        mp_auth::throttle::LOGIN_MAX_LOCK_SECONDS
    );
    assert_eq!(
        constants["ttl_seconds"],
        mp_auth::throttle::LOGIN_THROTTLE_TTL_SECONDS
    );
    assert_eq!(
        constants["max_items"],
        mp_auth::throttle::LOGIN_THROTTLE_MAX_ITEMS
    );

    let run = |max_items: usize, sequence: &Value| {
        let clock = Arc::new(AtomicU64::new(0));
        let reader = clock.clone();
        let throttle = LoginThrottle::with_clock(max_items, move || {
            f64::from_bits(reader.load(Ordering::SeqCst))
        });
        for (index, step) in sequence.as_array().unwrap().iter().enumerate() {
            clock.store(step["at"].as_f64().unwrap().to_bits(), Ordering::SeqCst);
            let key = (
                step["key"][0].as_str().unwrap().to_owned(),
                step["key"][1].as_str().unwrap().to_owned(),
            );
            match step["op"].as_str().unwrap() {
                "fail" => assert_eq!(
                    throttle.record_failure(&key),
                    step["result"],
                    "第 {index} 步"
                ),
                "retry" => assert_eq!(throttle.retry_after(&key), step["result"], "第 {index} 步"),
                _ => throttle.record_success(&key),
            }
        }
    };
    run(
        mp_auth::throttle::LOGIN_THROTTLE_MAX_ITEMS,
        &doc["sequence"],
    );
    run(
        usize::try_from(doc["capacity"]["max_items"].as_u64().unwrap()).unwrap(),
        &doc["capacity"]["sequence"],
    );
    for case in doc["keys"].as_array().unwrap() {
        let key = build_login_throttle_key(case["client_host"].as_str(), case["username"].as_str());
        assert_eq!(json!([key.0, key.1]), case["key"]);
    }
}

#[test]
fn web_permissions() {
    let doc = load("web.json");
    for case in doc["permission_projection"].as_array().unwrap() {
        assert_eq!(
            Value::Object(permissions::project_token_permissions(Some(&case["input"]))),
            case["output"]
        );
    }
    for case in doc["has_web_permission"].as_array().unwrap() {
        assert_eq!(
            permissions::has_web_permission(
                false,
                Some(&case["permissions"]),
                case["category"].as_str().unwrap(),
                case["feature"].as_str(),
            ),
            case["result"].as_bool().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn resource_cookie_header_like_starlette() {
    let doc = load("web.json");
    for case in doc["cookies"].as_array().unwrap() {
        let header = mp_auth::service::resource_cookie_header(
            "MoviePilot",
            "aaa.bbb.ccc",
            case["secure"].as_bool().unwrap(),
        );
        assert_eq!(serde_json::json!([header]), case["set_cookie"]);
    }
}

#[test]
fn passkey_relying_party_and_options() {
    let doc = load("passkey.json");
    for case in doc["rp"].as_array().unwrap() {
        let domain = case["app_domain"].as_str().unwrap_or("");
        assert_eq!(
            webauthn::rp_id(domain).unwrap(),
            case["rp_id"].as_str().unwrap(),
            "{case}"
        );
        assert_eq!(
            webauthn::origin(domain, case["nginx_port"].as_i64().unwrap()),
            case["origin"].as_str().unwrap(),
            "{case}"
        );
    }
    for case in doc["options"].as_array().unwrap() {
        let rp = RelyingParty {
            rp_id: case["registration_options"]["rp"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
            origin: String::new(),
            require_uv: case["require_uv"].as_bool().unwrap(),
        };
        let existing: Vec<StoredCredential> = case["existing_credentials"]
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|c| StoredCredential {
                        credential_id: c["credential_id"].as_str().unwrap().to_owned(),
                        transports: opt_str(&c["transports"]),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let challenge = b64::base64url_to_bytes(case["challenge"].as_str().unwrap()).unwrap();
        let (registration, encoded) = webauthn::registration_options(
            &rp,
            case["user_id"].as_i64().unwrap(),
            case["username"].as_str().unwrap(),
            case["display_name"].as_str(),
            &existing,
            &challenge,
        );
        assert_eq!(encoded, case["challenge"].as_str().unwrap());
        assert_eq!(
            serde_json::to_string(&registration).unwrap(),
            serde_json::to_string(&case["registration_options"]).unwrap()
        );
        let (authentication, _) = webauthn::authentication_options(&rp, &existing, &challenge);
        assert_eq!(
            serde_json::to_string(&authentication).unwrap(),
            serde_json::to_string(&case["authentication_options"]).unwrap()
        );
    }
    for case in doc["standardize_credential_id"].as_array().unwrap() {
        assert_eq!(
            webauthn::standardize_credential_id(case["input"].as_str().unwrap()),
            case["output"].as_str().unwrap()
        );
    }
}

#[test]
fn passkey_registration_verification() {
    let doc = load("passkey.json");
    let section = &doc["registration"];
    for case in section["cases"].as_array().unwrap() {
        let id = &case["id"];
        let rp = RelyingParty {
            rp_id: section["rp_id"].as_str().unwrap().to_owned(),
            origin: section["origin"].as_str().unwrap().to_owned(),
            require_uv: case["require_uv"].as_bool().unwrap(),
        };
        let result = webauthn::verify_registration(
            &case["credential"],
            case["expected_challenge"].as_str().unwrap(),
            &rp,
        );
        let output = &case["output"];
        match output.get("error").and_then(Value::as_str) {
            None => {
                let registered = result.unwrap_or_else(|e| panic!("{id}: {e:?}"));
                assert_eq!(registered.credential_id, output["credential_id"], "{id}");
                assert_eq!(registered.public_key, output["public_key"], "{id}");
                assert_eq!(registered.sign_count, output["sign_count"], "{id}");
                assert_eq!(registered.aaguid, output["aaguid"], "{id}");
            }
            Some(expected) => {
                let actual = match result {
                    Ok(_) => "ok".to_owned(),
                    Err(RegistrationError::OriginMismatch) => "origin_mismatch".to_owned(),
                    Err(RegistrationError::Verification(_)) => "verification".to_owned(),
                    Err(RegistrationError::Other(name)) => format!("other:{name}"),
                };
                assert_eq!(actual, expected, "{id}");
            }
        }
    }
}

#[test]
fn passkey_authentication_verification() {
    let doc = load("passkey.json");
    let section = &doc["authentication"];
    for case in section["cases"].as_array().unwrap() {
        let rp = RelyingParty {
            rp_id: section["rp_id"].as_str().unwrap().to_owned(),
            origin: section["origin"].as_str().unwrap().to_owned(),
            require_uv: case["require_uv"].as_bool().unwrap(),
        };
        let (success, count) = webauthn::verify_authentication(
            &case["credential"],
            case["expected_challenge"].as_str().unwrap(),
            case["public_key"].as_str().unwrap(),
            case["current_sign_count"].as_i64().unwrap(),
            &rp,
        );
        let output = &case["output"];
        assert_eq!(
            (success, count),
            (
                output["success"].as_bool().unwrap(),
                output["sign_count"].as_i64().unwrap()
            ),
            "{}",
            case["id"]
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn mcp_keys_formats_permissions_limits_and_origins() {
    use mp_auth::mcpkey;
    let doc = load("mcpkey.json");
    for case in doc["tokens"].as_array().unwrap() {
        let token = case["token"].as_str().unwrap();
        assert_eq!(
            mcpkey::is_personal_mcp_key(Some(token)),
            case["is_personal"].as_bool().unwrap()
        );
        assert_eq!(
            mcpkey::secret_digest(token),
            case["digest"].as_str().unwrap()
        );
        let expected = match case["key_id"].as_str() {
            Some("invalid") | None => None,
            Some(id) => Some(id.to_owned()),
        };
        assert_eq!(mcpkey::parse_key_id(token), expected, "{token}");
    }
    for case in doc["owners"].as_array().unwrap() {
        assert_eq!(
            mcpkey::is_valid_owner(case["owner"].as_str().unwrap()),
            case["ok"].as_bool().unwrap()
        );
    }
    for case in doc["effective_permissions"].as_array().unwrap() {
        let scopes = match &case["scopes"] {
            Value::String(s) => mcpkey::split_scopes(Some(s)),
            Value::Array(items) => Some(
                items
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect(),
            ),
            _ => None,
        };
        // 导出时有一例用了整数键 3（Python 归一化会跳过非字符串键）；JSON 里键只能是字符串，
        // 数据库读出的权限不会出现这种情况，这里去掉它再对拍。
        let mut input = case["permissions"].clone();
        if let Some(features) = input.get_mut("features").and_then(Value::as_object_mut) {
            features.remove("3");
        }
        let permissions = if input.is_null() { None } else { Some(&input) };
        let (superuser, effective) = mcpkey::effective_mcp_permissions(
            case["is_superuser"].as_bool().unwrap(),
            permissions,
            case["read_only"].as_bool().unwrap(),
            scopes.as_deref(),
        );
        // 有意差异（工单 #120）：只含未知分类的密钥什么都不允许，Python 当成不限制。
        let unknown_only = scopes.as_ref().is_some_and(|scopes| {
            scopes.iter().any(|scope| !scope.is_empty())
                && mcpkey::normalize_scopes(Some(scopes)) == Some(Vec::new())
        });
        if unknown_only {
            assert!(!superuser, "{case}");
            for category in ["search", "subscribe", "manage"] {
                assert_eq!(effective[category], Value::Bool(false), "{case}");
            }
            continue;
        }
        assert_eq!(
            superuser,
            case["effective_superuser"].as_bool().unwrap(),
            "{case}"
        );
        assert_eq!(Value::Object(effective), case["effective"], "{case}");
    }
    let limiter_doc = &doc["rate_limiter"];
    let clock = Arc::new(AtomicU64::new(0));
    let reader = clock.clone();
    let limiter = mcpkey::McpKeyRateLimiter::new(
        usize::try_from(limiter_doc["max_requests"].as_u64().unwrap()).unwrap(),
        limiter_doc["window_seconds"].as_f64().unwrap(),
        16,
        move || f64::from_bits(reader.load(Ordering::SeqCst)),
    );
    for step in limiter_doc["sequence"].as_array().unwrap() {
        clock.store(step["at"].as_f64().unwrap().to_bits(), Ordering::SeqCst);
        assert_eq!(
            limiter.check(step["key"].as_str().unwrap()),
            step["result"].as_u64(),
            "{step}"
        );
    }
    let constants = &doc["constants"];
    assert_eq!(
        constants["rate_limit_requests"],
        mcpkey::MCP_API_KEY_RATE_LIMIT_REQUESTS
    );
    for (name, value) in mcpkey::MCP_KEY_CACHE_HEADERS {
        assert_eq!(constants["cache_headers"][name], value);
    }
    for case in doc["origin"].as_array().unwrap() {
        let headers = &case["headers"];
        let request = mcpkey::RequestOrigin {
            origin: headers["Origin"].as_str(),
            forwarded_proto: headers["X-Forwarded-Proto"].as_str(),
            forwarded_host: headers["X-Forwarded-Host"].as_str(),
            host: headers["Host"].as_str(),
            url_scheme: "http",
            url_netloc: case["url_netloc"].as_str().unwrap(),
        };
        assert_eq!(
            mcpkey::validate_mcp_origin(&request, case["app_domain"].as_str().unwrap_or("")),
            case["allowed"].as_bool().unwrap(),
            "{case}"
        );
    }
}

/// 同时发来的错误登录也受次数限制，不能趁前一次还没出结果就接着试。
#[test]
fn concurrent_attempts_share_the_limit() {
    let throttle = std::sync::Arc::new(LoginThrottle::default());
    let key = build_login_throttle_key(Some("192.0.2.1"), Some("admin"));
    let attempts: Vec<_> = (0..20).filter_map(|_| throttle.begin(&key).ok()).collect();
    assert_eq!(attempts.len(), 5);
    for _ in &attempts {
        throttle.record_failure(&key);
    }
    drop(attempts);
    assert!(throttle.begin(&key).is_err(), "已锁定");
    let other = build_login_throttle_key(Some("192.0.2.1"), Some("guest"));
    drop(throttle.begin(&other).unwrap());
    let attempt = throttle.begin(&other).unwrap();
    throttle.record_success(&other);
    drop(attempt);
    assert_eq!(throttle.retry_after(&other), 0);
}
