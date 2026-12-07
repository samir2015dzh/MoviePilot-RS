//! bcrypt 密码哈希：Python `verify_password` / `get_password_hash` / `_encode_bcrypt_password`。
//!
//! Python 版用的 pyca/bcrypt 4.x 本身就基于 Rust `bcrypt` crate，这里直接用同一实现：
//!
//! - 校验既有哈希时按历史语义把密码截断到 72 字节（`allow_legacy_truncation=True`），接受
//!   `$2a$`/`$2b$`/`$2x$`/`$2y$` 前缀；哈希格式非法时返回 `false`（Python 捕获 `ValueError`）。
//! - 生成新哈希时密码超过 72 字节报 [`PasswordTooLongError`]，使用 `$2b$` 前缀与 cost 12。

use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use ring::rand::{SecureRandom, SystemRandom};

/// bcrypt 可安全处理的密码字节上限。
pub const BCRYPT_PASSWORD_MAX_BYTES: usize = 72;
/// 新哈希的 cost。
pub const BCRYPT_ROUNDS: u32 = 12;

/// 密码 UTF-8 编码后超过 72 字节（Python `PasswordTooLongError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("密码 UTF-8 编码后不能超过 {BCRYPT_PASSWORD_MAX_BYTES} 字节")]
pub struct PasswordTooLongError;

/// 校验密码与既有 bcrypt 哈希。
#[must_use]
pub fn verify_password(plain_password: &str, hashed_password: &str) -> bool {
    let bytes = plain_password.as_bytes();
    let truncated = &bytes[..bytes.len().min(BCRYPT_PASSWORD_MAX_BYTES)];
    bcrypt::verify(truncated, hashed_password).unwrap_or(false)
}

/// 生成 `$2b$`、cost 12 的哈希（随机盐）。
///
/// # Errors
///
/// 密码超过 72 字节时。
///
/// # Panics
///
/// 系统随机数源不可用时。
pub fn get_password_hash(password: &str) -> Result<String, PasswordTooLongError> {
    let mut salt = [0u8; 16];
    SystemRandom::new()
        .fill(&mut salt)
        .expect("系统随机数不可用");
    hash_with_salt(password, BCRYPT_ROUNDS, salt)
}

/// 用指定盐与 cost 生成 `$2b$` 哈希（测试与契约对拍用）。
///
/// # Errors
///
/// 密码超过 72 字节时。
///
/// # Panics
///
/// cost 超出 bcrypt 允许范围（4–31）时。
pub fn hash_with_salt(
    password: &str,
    cost: u32,
    salt: [u8; 16],
) -> Result<String, PasswordTooLongError> {
    if password.len() > BCRYPT_PASSWORD_MAX_BYTES {
        return Err(PasswordTooLongError);
    }
    let parts =
        bcrypt::hash_with_salt(password.as_bytes(), cost, salt).expect("cost 在 bcrypt 允许范围内");
    Ok(parts.format_for_version(bcrypt::Version::TwoB))
}

/// 解码 bcrypt 哈希里 22 个字符的盐（bcrypt 自有的 base64 字母表）。
#[must_use]
pub fn decode_salt(salt22: &str) -> Option<[u8; 16]> {
    const BCRYPT_B64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::BCRYPT,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    let bytes = BCRYPT_B64.decode(salt22).ok()?;
    bytes.try_into().ok()
}
