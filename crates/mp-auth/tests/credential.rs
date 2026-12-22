//! 令牌的凭据指纹与用户记录的脱敏（工单 #86）；令牌失效的完整流程见 `crates/mp-api/tests/user_http.rs`。

use mp_auth::store::UserRecord;
use mp_auth::token::{
    TokenClaims, TokenConfig, create_access_token, credential_fingerprint, decode_access_token,
};

const KEY: &str = "synthetic-key";

/// 指纹随密码、账号编号、账号标识与密钥变化，相同输入得到相同结果，且不含密码哈希。
#[test]
fn fingerprint_follows_the_credential() {
    let base = credential_fingerprint(KEY, 1, "identity", Some("hash-value"));
    assert_eq!(
        base,
        credential_fingerprint(KEY, 1, "identity", Some("hash-value"))
    );
    assert_eq!(base.len(), 22);
    assert!(!base.contains("hash"));
    for other in [
        credential_fingerprint("other-key", 1, "identity", Some("hash-value")),
        credential_fingerprint(KEY, 2, "identity", Some("hash-value")),
        credential_fingerprint(KEY, 1, "another", Some("hash-value")),
        credential_fingerprint(KEY, 1, "identity", Some("hash-other")),
        credential_fingerprint(KEY, 1, "identity", Some("")),
        credential_fingerprint(KEY, 1, "identity", None),
    ] {
        assert_ne!(base, other);
    }
}

/// 调试输出不带密码哈希、OTP 密钥与个人设置。
#[test]
fn user_debug_hides_secrets() {
    let user = UserRecord {
        id: 7,
        name: "alice".into(),
        hashed_password: Some("secret-hash".into()),
        otp_secret: Some("secret-otp".into()),
        settings: Some(serde_json::json!({"token": "secret-setting"})),
        ..UserRecord::default()
    };
    let text = format!("{user:?}");
    assert!(text.contains("alice"));
    assert!(!text.contains("secret"), "{text}");
}

/// 指纹随令牌往返；没有指纹时不写这个声明，与 Python 版签发的令牌逐字节一致。
#[test]
fn token_carries_the_credential() {
    let config = TokenConfig {
        secret_key: KEY.into(),
        resource_secret_key: "synthetic-resource-key".into(),
        access_token_expire_minutes: 10,
        resource_access_token_expire_seconds: 600,
    };
    let now = 1_772_716_029.0;
    for credential in [None, Some("fingerprint".to_owned())] {
        let claims = TokenClaims {
            credential: credential.clone(),
            ..TokenClaims::new(1, "admin", true, 1)
        };
        let token = create_access_token(&config, &claims, now).unwrap();
        let payload = decode_access_token(&config, Some(&token), claims.purpose, now).unwrap();
        assert_eq!(payload.credential, credential);
    }
}
