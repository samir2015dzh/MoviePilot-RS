//! 通行密钥（WebAuthn）：Python `app/application/security/passkey.py`（`PassKeyHelper`、
//! `PasskeyChallengeStore`）与其依赖的 `py_webauthn` 2.x 注册/认证校验的移植。
//!
//! 与 Python 版的差异：
//! - 证明格式只支持 `none`、`packed`、`fido-u2f`；`tpm`、`apple`、`android-key`、
//!   `android-safetynet` 视为校验失败（注册选项固定 `attestation: "none"`，浏览器通常回 `none`）。
//! - 签名算法范围见 [`cose`]：ES512（`-36`）与 P-521 无法验签，RSA-PSS 盐长按 RFC 8230。
//! - `x5c` 只取叶子证书公钥（Python 版未配置根证书时同样不校验证书链）。
//! - `clientDataJSON` 只按 UTF-8（可带 BOM）解析；Python `json.loads` 还会识别 UTF-16/32。
//! - CBOR 重新编码规则见 [`cbor`]；`undefined` 按 `null` 编码。

pub mod cbor;
pub mod cose;
mod der;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ciborium::value::Value as Cbor;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};

use crate::b64;
pub use cose::{DecodedKey, PublicKey, SignatureError};

/// 挑战值有效期（秒）。
pub const PASSKEY_CHALLENGE_TTL_SECONDS: u64 = 5 * 60;
/// 挑战缓存容量（Python `TTLCache(maxsize=4096)`）。
pub const PASSKEY_CHALLENGE_MAX_ITEMS: usize = 4096;
/// 依赖方名称。
pub const RP_NAME: &str = "MoviePilot";
/// 选项里的超时（毫秒）。
pub const TIMEOUT_MS: u64 = 60_000;
/// `py_webauthn` 默认支持的凭证公钥算法。
pub const DEFAULT_SUPPORTED_ALGS: [i64; 9] = [-7, -8, -36, -37, -38, -39, -257, -258, -259];
const AUTHENTICATOR_TRANSPORTS: [&str; 7] = [
    "usb",
    "nfc",
    "ble",
    "smart-card",
    "internal",
    "cable",
    "hybrid",
];
const BAD_EDDSA_CBOR: [u8; 17] = [
    0xa3, 0x01, 0x63, 0x4f, 0x4b, 0x50, 0x03, 0x27, 0x20, 0x67, 0x45, 0x64, 0x32, 0x35, 0x35, 0x31,
    0x39,
];

/// 由 `APP_DOMAIN` 推导依赖方 ID（Python `PassKeyHelper.get_rp_id`）。
///
/// 返回 `Err` 时对应 Python `urlparse` 抛出的 `ValueError`（方括号不配对或括号内不是 IPv6 地址）。
pub fn rp_id(app_domain: &str) -> Result<String, String> {
    if app_domain.is_empty() {
        return Ok("localhost".to_owned());
    }
    let mut url = app_domain.trim().to_owned();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        url = format!("https://{url}");
    }
    if let Some(host) = url_hostname(&url)? {
        return Ok(host);
    }
    let host = app_domain.replace("https://", "").replace("http://", "");
    Ok(match host.split_once(':') {
        Some((head, _)) => head.to_owned(),
        None => host,
    })
}

/// Python `urlsplit(url).hostname`（只处理带 `scheme://` 的输入）。
fn url_hostname(url: &str) -> Result<Option<String>, String> {
    let url: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let Some((_, rest)) = url.split_once("://") else {
        return Ok(None);
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    let (open, close) = (netloc.contains('['), netloc.contains(']'));
    if open != close {
        return Err("Invalid IPv6 URL".to_owned());
    }
    if open {
        let bracketed = netloc
            .split_once('[')
            .map_or("", |(_, b)| b.split_once(']').map_or(b, |(h, _)| h));
        let address = bracketed.split_once('%').map_or(bracketed, |(a, _)| a);
        if !bracketed.starts_with('v') && address.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!(
                "'{bracketed}' does not appear to be an IPv4 or IPv6 address"
            ));
        }
    }
    let hostinfo = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let hostname = match hostinfo.split_once('[') {
        Some((_, bracketed)) => bracketed.split_once(']').map_or(bracketed, |(h, _)| h),
        None => hostinfo.split_once(':').map_or(hostinfo, |(h, _)| h),
    };
    if hostname.is_empty() {
        return Ok(None);
    }
    Ok(Some(match hostname.split_once('%') {
        Some((host, zone)) => format!("{}%{zone}", host.to_lowercase()),
        None => hostname.to_lowercase(),
    }))
}

/// 期望的来源（Python `PassKeyHelper.get_origin`）。
#[must_use]
pub fn origin(app_domain: &str, nginx_port: i64) -> String {
    if app_domain.is_empty() {
        format!("http://localhost:{nginx_port}")
    } else {
        app_domain.trim_end_matches('/').to_owned()
    }
}

/// 依赖方配置：每次请求按当前配置计算。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelyingParty {
    /// 依赖方 ID。
    pub rp_id: String,
    /// 期望来源。
    pub origin: String,
    /// 是否要求用户验证（`PASSKEY_REQUIRE_UV`）。
    pub require_uv: bool,
}

impl RelyingParty {
    /// 从配置构造；`APP_DOMAIN` 无法解析时返回 Python 侧的 `ValueError` 文案。
    pub fn from_settings(settings: &mp_config::Settings) -> Result<Self, String> {
        Ok(Self {
            rp_id: rp_id(&settings.app_domain)?,
            origin: origin(&settings.app_domain, settings.nginx_port),
            require_uv: settings.passkey_require_uv,
        })
    }

    fn user_verification(&self) -> &'static str {
        if self.require_uv {
            "required"
        } else {
            "preferred"
        }
    }
}

/// 已保存的凭证（用于 `excludeCredentials`/`allowCredentials`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCredential {
    /// 凭证 ID（base64url）。
    pub credential_id: String,
    /// 逗号分隔的传输方式。
    pub transports: Option<String>,
}

/// Python `_parse_credential_list`：凭证 ID 无法解码或含未知传输方式的条目被丢弃。
fn credential_descriptors(credentials: &[StoredCredential]) -> Vec<Value> {
    let mut out = Vec::new();
    for credential in credentials {
        let Some(id) = b64::py_urlsafe_b64decode(&format!("{}==", credential.credential_id)) else {
            tracing::warn!("解析凭证失败: Incorrect padding");
            continue;
        };
        let mut transports = Vec::new();
        let mut valid = true;
        if let Some(raw) = credential.transports.as_deref().filter(|t| !t.is_empty()) {
            for item in raw.split(',').filter(|t| !t.is_empty()) {
                if AUTHENTICATOR_TRANSPORTS.contains(&item) {
                    transports.push(Value::String(item.to_owned()));
                } else {
                    tracing::warn!("解析凭证失败: '{item}' is not a valid AuthenticatorTransport");
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            continue;
        }
        let mut descriptor = Map::new();
        descriptor.insert("id".to_owned(), Value::String(b64::encode(&id)));
        descriptor.insert("type".to_owned(), Value::String("public-key".to_owned()));
        if !transports.is_empty() {
            descriptor.insert("transports".to_owned(), Value::Array(transports));
        }
        out.push(Value::Object(descriptor));
    }
    out
}

/// 生成 64 字节随机挑战值。
///
/// # Panics
///
/// 系统随机数源不可用时。
#[must_use]
pub fn random_challenge() -> Vec<u8> {
    let mut challenge = vec![0u8; 64];
    SystemRandom::new()
        .fill(&mut challenge)
        .expect("系统随机数不可用");
    challenge
}

/// 注册选项（Python `generate_registration_options` + `options_to_json`），返回选项与编码后的挑战值。
#[must_use]
pub fn registration_options(
    rp: &RelyingParty,
    user_id: i64,
    username: &str,
    display_name: Option<&str>,
    existing: &[StoredCredential],
    challenge: &[u8],
) -> (Value, String) {
    let encoded = b64::encode(challenge);
    let mut rp_json = Map::new();
    rp_json.insert("name".to_owned(), Value::String(RP_NAME.to_owned()));
    if !rp.rp_id.is_empty() {
        rp_json.insert("id".to_owned(), Value::String(rp.rp_id.clone()));
    }
    let display_name = display_name.filter(|d| !d.is_empty()).unwrap_or(username);
    let options = json!({
        "rp": rp_json,
        "user": {
            "id": b64::encode(user_id.to_string().as_bytes()),
            "name": username,
            "displayName": display_name,
        },
        "challenge": encoded,
        "pubKeyCredParams": [
            {"type": "public-key", "alg": -7},
            {"type": "public-key", "alg": -257},
        ],
        "timeout": TIMEOUT_MS,
        "excludeCredentials": credential_descriptors(existing),
        "authenticatorSelection": {
            "residentKey": "required",
            "requireResidentKey": true,
            "userVerification": rp.user_verification(),
        },
        "attestation": "none",
    });
    (options, encoded)
}

/// 认证选项（Python `generate_authentication_options` + `options_to_json`）。
#[must_use]
pub fn authentication_options(
    rp: &RelyingParty,
    existing: &[StoredCredential],
    challenge: &[u8],
) -> (Value, String) {
    let encoded = b64::encode(challenge);
    let options = json!({
        "challenge": encoded,
        "timeout": TIMEOUT_MS,
        "rpId": rp.rp_id,
        "allowCredentials": credential_descriptors(existing),
        "userVerification": rp.user_verification(),
    });
    (options, encoded)
}

/// 标准化凭证 ID（Python `standardize_credential_id`）：宽松解码后重新编码为无填充 base64url，
/// 解码失败时原样返回。
#[must_use]
pub fn standardize_credential_id(credential_id: &str) -> String {
    if let Some(bytes) = b64::py_urlsafe_b64decode(&format!("{credential_id}==")) {
        b64::encode(&bytes)
    } else {
        tracing::error!("标准化凭证ID失败: Incorrect padding");
        credential_id.to_owned()
    }
}

// ---------------------------------------------------------------------------
// 挑战值缓存
// ---------------------------------------------------------------------------

/// 挑战用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengePurpose {
    /// 登录。
    Authentication,
    /// 注册。
    Registration,
}

/// 服务端保存的一次性挑战（Python `PasskeyChallenge`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyChallenge {
    /// 编码后的挑战值。
    pub challenge: String,
    /// 用途。
    pub purpose: ChallengePurpose,
    /// 绑定的用户；无用户名登录时为 `None`。
    pub user_id: Option<i64>,
}

/// 进程内挑战缓存：5 分钟有效、原子领取、容量 4096（超出时淘汰最早签发的）。
#[derive(Debug)]
pub struct ChallengeStore {
    ttl: Duration,
    max_items: usize,
    entries: Mutex<HashMap<String, (PasskeyChallenge, Instant)>>,
}

impl Default for ChallengeStore {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(PASSKEY_CHALLENGE_TTL_SECONDS),
            max_items: PASSKEY_CHALLENGE_MAX_ITEMS,
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl ChallengeStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (PasskeyChallenge, Instant)>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 保存挑战并返回随机事务令牌（`token_urlsafe(32)`）。
    pub fn issue(
        &self,
        challenge: String,
        purpose: ChallengePurpose,
        user_id: Option<i64>,
    ) -> String {
        let token = mp_config::token_urlsafe(32);
        let now = Instant::now();
        let mut entries = self.lock();
        entries.retain(|_, (_, at)| now.duration_since(*at) < self.ttl);
        while entries.len() >= self.max_items {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(
            token.clone(),
            (
                PasskeyChallenge {
                    challenge,
                    purpose,
                    user_id,
                },
                now,
            ),
        );
        token
    }

    /// 原子领取挑战：无论用途是否匹配都会作废该事务。
    pub fn consume(&self, token: &str, purpose: ChallengePurpose) -> Option<PasskeyChallenge> {
        if token.is_empty() {
            return None;
        }
        let (challenge, at) = self.lock().remove(token)?;
        if at.elapsed() >= self.ttl || challenge.purpose != purpose {
            return None;
        }
        Some(challenge)
    }
}

// ---------------------------------------------------------------------------
// 共用解析
// ---------------------------------------------------------------------------

struct ClientData {
    kind: Value,
    challenge: Vec<u8>,
    origin: Value,
    token_binding_status: Option<Value>,
}

fn parse_client_data(bytes: &[u8]) -> Option<ClientData> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let Value::Object(mut data) = serde_json::from_slice::<Value>(bytes).ok()? else {
        return None;
    };
    let kind = data.remove("type")?;
    let challenge = data.remove("challenge")?;
    let origin = data.remove("origin")?;
    let challenge = b64::base64url_to_bytes(challenge.as_str()?)?;
    let token_binding_status = match data.get("tokenBinding") {
        Some(Value::Object(binding)) => Some(binding.get("status")?.clone()),
        _ => None,
    };
    Some(ClientData {
        kind,
        challenge,
        origin,
        token_binding_status,
    })
}

enum ClientDataError {
    Malformed,
    OriginMismatch,
    Invalid,
}

fn check_client_data(
    bytes: &[u8],
    expected_type: &str,
    expected_challenge: &[u8],
    expected_origin: &str,
) -> Result<(), ClientDataError> {
    let data = parse_client_data(bytes).ok_or(ClientDataError::Malformed)?;
    if data.kind.as_str() != Some(expected_type) || data.challenge != expected_challenge {
        return Err(ClientDataError::Invalid);
    }
    if data.origin.as_str() != Some(expected_origin) {
        return Err(ClientDataError::OriginMismatch);
    }
    if let Some(status) = data.token_binding_status
        && !matches!(status.as_str(), Some("supported" | "present"))
    {
        return Err(ClientDataError::Invalid);
    }
    Ok(())
}

struct AttestedData {
    aaguid: Vec<u8>,
    credential_id: Vec<u8>,
    public_key: Vec<u8>,
}

#[allow(clippy::struct_excessive_bools)]
struct AuthenticatorData {
    rp_id_hash: Vec<u8>,
    up: bool,
    uv: bool,
    be: bool,
    bs: bool,
    sign_count: i64,
    attested: Option<AttestedData>,
}

fn slice(data: &[u8], from: usize, to: usize) -> &[u8] {
    let len = data.len();
    &data[from.min(len)..to.min(len).max(from.min(len))]
}

/// Python `parse_authenticator_data`（含 `EdDSA` 错误 CBOR 头修正与尾随字节检查）。
fn parse_authenticator_data(val: &[u8]) -> Option<AuthenticatorData> {
    if val.len() < 37 {
        return None;
    }
    let flags = val[32];
    let mut data = AuthenticatorData {
        rp_id_hash: val[..32].to_vec(),
        up: flags & 0x01 != 0,
        uv: flags & 0x04 != 0,
        be: flags & 0x08 != 0,
        bs: flags & 0x10 != 0,
        sign_count: i64::from(u32::from_be_bytes(val[33..37].try_into().ok()?)),
        attested: None,
    };
    let mut val = val.to_vec();
    let mut pointer = 37usize;
    if flags & 0x40 != 0 {
        let aaguid = slice(&val, pointer, pointer + 16).to_vec();
        pointer += 16;
        let len_bytes = slice(&val, pointer, pointer + 2);
        let id_len = len_bytes
            .iter()
            .fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
        pointer += 2;
        let credential_id = slice(&val, pointer, pointer + id_len).to_vec();
        pointer += id_len;
        if slice(&val, pointer, pointer + BAD_EDDSA_CBOR.len()) == BAD_EDDSA_CBOR {
            val[pointer] = 0xa4;
        }
        let key = cbor::parse(slice(&val, pointer, val.len()))?;
        let public_key = cbor::encode(&key);
        pointer += public_key.len();
        data.attested = Some(AttestedData {
            aaguid,
            credential_id,
            public_key,
        });
    }
    if flags & 0x80 != 0 {
        let extensions = cbor::parse(slice(&val, pointer, val.len()))?;
        pointer += cbor::encode(&extensions).len();
    }
    if val.len() > pointer {
        return None;
    }
    Some(data)
}

fn sha256(data: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, data).as_ref().to_vec()
}

fn aaguid_to_string(aaguid: &[u8]) -> Option<String> {
    if aaguid.len() != 16 {
        return None;
    }
    let hex = crate::lax::hex(aaguid);
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn json_str<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn valid_attachment(object: &Map<String, Value>) -> bool {
    match object.get("authenticatorAttachment") {
        Some(Value::String(s)) => matches!(s.as_str(), "platform" | "cross-platform"),
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// 注册
// ---------------------------------------------------------------------------

/// 注册校验通过后需要保存的凭证信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredCredential {
    /// 凭证 ID（无填充 base64url）。
    pub credential_id: String,
    /// 重新编码后的 COSE 公钥（无填充 base64url）。
    pub public_key: String,
    /// 初始签名计数。
    pub sign_count: i64,
    /// 认证器型号（UUID 字符串）。
    pub aaguid: String,
}

/// 注册校验失败的类别（决定接口返回的提示）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    /// 浏览器来源与配置不一致（Python `PassKeyRegistrationOriginMismatchError`）。
    #[error("origin mismatch")]
    OriginMismatch,
    /// WebAuthn 校验未通过（Python `PassKeyRegistrationVerificationError`），附原因。
    #[error("verification failed: {0}")]
    Verification(&'static str),
    /// 其他异常，附 Python 侧异常类名。
    #[error("{0}")]
    Other(&'static str),
}

use RegistrationError::{Other, Verification};

fn cbor_bytes(value: Option<&Cbor>) -> Option<&[u8]> {
    match value {
        Some(Cbor::Bytes(b)) => Some(b),
        _ => None,
    }
}

fn present(value: Option<&Cbor>) -> bool {
    !matches!(value, None | Some(Cbor::Null))
}

fn truthy(value: Option<&Cbor>) -> bool {
    value.is_some_and(cbor::truthy)
}

/// 校验注册响应（Python `PassKeyHelper.verify_registration_response`）。
#[allow(clippy::too_many_lines)] // 按 py_webauthn 的校验顺序逐步展开，拆分反而难以对照
pub fn verify_registration(
    credential: &Value,
    expected_challenge: &str,
    rp: &RelyingParty,
) -> Result<RegisteredCredential, RegistrationError> {
    let challenge =
        b64::py_urlsafe_b64decode(&format!("{expected_challenge}==")).ok_or(Other("Error"))?;
    // parse_registration_credential_json：结构错误是 InvalidJSONStructure（归入“其他”）。
    let object = credential
        .as_object()
        .ok_or(Other("InvalidJSONStructure"))?;
    let structure = Other("InvalidJSONStructure");
    let id = json_str(object, "id").ok_or(structure.clone())?;
    let raw_id = json_str(object, "rawId").ok_or(structure.clone())?;
    let response = object
        .get("response")
        .and_then(Value::as_object)
        .ok_or(structure.clone())?;
    let client_data_b64 = json_str(response, "clientDataJSON").ok_or(structure.clone())?;
    let attestation_b64 = json_str(response, "attestationObject").ok_or(structure.clone())?;
    if json_str(object, "type") != Some("public-key") || !valid_attachment(object) {
        return Err(structure);
    }
    let malformed = Verification("could not parse registration credential");
    let raw_id = b64::base64url_to_bytes(raw_id).ok_or(malformed.clone())?;
    let client_data = b64::base64url_to_bytes(client_data_b64).ok_or(malformed.clone())?;
    let attestation = b64::base64url_to_bytes(attestation_b64).ok_or(malformed)?;

    if b64::encode(&raw_id) != id {
        return Err(Verification("id and raw_id were not equivalent"));
    }
    match check_client_data(&client_data, "webauthn.create", &challenge, &rp.origin) {
        Ok(()) => {}
        Err(ClientDataError::OriginMismatch) => return Err(RegistrationError::OriginMismatch),
        Err(_) => return Err(Verification("client data")),
    }

    let malformed = Verification("attestationObject was malformed");
    let Some(Cbor::Map(attestation_map)) = cbor::parse(&attestation) else {
        return Err(malformed);
    };
    let fmt = cbor::map_get_text(&attestation_map, "fmt").ok_or(malformed.clone())?;
    let auth_data_bytes =
        cbor_bytes(cbor::map_get_text(&attestation_map, "authData")).ok_or(malformed.clone())?;
    let statement: &[(Cbor, Cbor)] = match cbor::map_get_text(&attestation_map, "attStmt") {
        Some(Cbor::Map(entries)) => entries,
        Some(Cbor::Null) | None => &[],
        Some(_) => return Err(malformed),
    };
    let stmt = |key: &str| cbor::map_get_text(statement, key);
    let auth_data = parse_authenticator_data(auth_data_bytes)
        .ok_or(Verification("attestationObject was malformed"))?;

    if auth_data.rp_id_hash != sha256(rp.rp_id.as_bytes()) {
        return Err(Verification("Unexpected RP ID hash"));
    }
    if !auth_data.up {
        return Err(Verification("User presence was required"));
    }
    if rp.require_uv && !auth_data.uv {
        return Err(Verification("User verification is required"));
    }
    let attested = auth_data
        .attested
        .as_ref()
        .ok_or(Verification("no attested credential data"))?;
    if attested.credential_id.is_empty() || attested.aaguid.is_empty() {
        return Err(Verification("missing credential ID or AAGUID"));
    }
    let decoded = cose::decode_credential_public_key(&attested.public_key).map_err(Other)?;
    if !cbor::as_int(decoded.alg())
        .and_then(|a| i64::try_from(a).ok())
        .is_some_and(|a| DEFAULT_SUPPORTED_ALGS.contains(&a))
    {
        return Err(Verification("Unsupported credential public key alg"));
    }

    match fmt {
        Cbor::Text(f) if f == "none" => {
            const FIELDS: [&str; 7] = [
                "sig", "x5c", "response", "alg", "ver", "certInfo", "pubArea",
            ];
            if FIELDS.iter().any(|k| present(stmt(k))) {
                return Err(Verification(
                    "None attestation had unexpected attestation statement",
                ));
            }
        }
        Cbor::Text(f) if f == "packed" => verify_packed(
            stmt("sig"),
            stmt("alg"),
            stmt("x5c"),
            auth_data_bytes,
            &client_data,
            &attested.public_key,
        )?,
        Cbor::Text(f) if f == "fido-u2f" => verify_fido_u2f(
            stmt("sig"),
            stmt("x5c"),
            &client_data,
            &auth_data.rp_id_hash,
            attested,
        )?,
        _ => return Err(Verification("Unsupported attestation type")),
    }

    if auth_data.bs && !auth_data.be {
        return Err(Other("InvalidBackupFlags"));
    }
    let aaguid = aaguid_to_string(&attested.aaguid).ok_or(Other("ValueError"))?;
    Ok(RegisteredCredential {
        credential_id: b64::encode(&attested.credential_id),
        public_key: b64::encode(&attested.public_key),
        sign_count: auth_data.sign_count,
        aaguid,
    })
}

fn first_certificate(x5c: Option<&Cbor>) -> Result<PublicKey, RegistrationError> {
    let Some(Cbor::Array(certs)) = x5c else {
        return Err(Other("TypeError"));
    };
    let Some(Cbor::Bytes(leaf)) = certs.first() else {
        return Err(Other("TypeError"));
    };
    der::certificate_public_key(leaf).ok_or(Other("ValueError"))
}

fn map_signature(
    result: Result<(), SignatureError>,
    what: &'static str,
) -> Result<(), RegistrationError> {
    match result {
        Ok(()) => Ok(()),
        Err(SignatureError::Invalid) => Err(Verification(what)),
        Err(SignatureError::Unsupported(name)) => Err(Other(name)),
    }
}

fn verify_packed(
    sig: Option<&Cbor>,
    alg: Option<&Cbor>,
    x5c: Option<&Cbor>,
    auth_data: &[u8],
    client_data: &[u8],
    credential_public_key: &[u8],
) -> Result<(), RegistrationError> {
    if !truthy(sig) {
        return Err(Verification(
            "Attestation statement was missing signature (Packed)",
        ));
    }
    let Some(alg) = alg.filter(|a| cbor::truthy(a)) else {
        return Err(Verification(
            "Attestation statement was missing algorithm (Packed)",
        ));
    };
    let sig = cbor_bytes(sig).ok_or(Other("TypeError"))?;
    let mut data = auth_data.to_vec();
    data.extend(sha256(client_data));
    if truthy(x5c) {
        let key = first_certificate(x5c)?;
        map_signature(
            cose::verify_signature(&key, alg, sig, &data),
            "Could not verify attestation statement signature (Packed)",
        )
    } else {
        let decoded = cose::decode_credential_public_key(credential_public_key).map_err(Other)?;
        if decoded.alg() != alg {
            return Err(Verification(
                "Credential public key alg did not equal attestation statement alg",
            ));
        }
        let key = cose::to_public_key(&decoded).map_err(Other)?;
        map_signature(
            cose::verify_signature(&key, alg, sig, &data),
            "Could not verify attestation statement signature (Packed|Self)",
        )
    }
}

fn verify_fido_u2f(
    sig: Option<&Cbor>,
    x5c: Option<&Cbor>,
    client_data: &[u8],
    rp_id_hash: &[u8],
    attested: &AttestedData,
) -> Result<(), RegistrationError> {
    if !truthy(sig) {
        return Err(Verification(
            "Attestation statement was missing signature (FIDO-U2F)",
        ));
    }
    if !truthy(x5c) {
        return Err(Verification(
            "Attestation statement was missing certificate (FIDO-U2F)",
        ));
    }
    if let Some(Cbor::Array(certs)) = x5c
        && certs.len() > 1
    {
        return Err(Verification(
            "Attestation statement contained too many certificates (FIDO-U2F)",
        ));
    }
    let aaguid = aaguid_to_string(&attested.aaguid).ok_or(Other("ValueError"))?;
    if aaguid != "00000000-0000-0000-0000-000000000000" {
        return Err(Verification("AAGUID was not expected (FIDO-U2F)"));
    }
    let leaf = first_certificate(x5c)?;
    match &leaf {
        PublicKey::Ec { curve, .. } if *curve == cose::Curve::P256 => {}
        PublicKey::Ec { .. } => {
            return Err(Verification("Leaf cert did not use P-256 curve (FIDO-U2F)"));
        }
        _ => {
            return Err(Verification(
                "Leaf cert was not an EC2 certificate (FIDO-U2F)",
            ));
        }
    }
    let decoded = cose::decode_credential_public_key(&attested.public_key).map_err(Other)?;
    let DecodedKey::Ec2 { x, y, .. } = &decoded else {
        return Err(Verification("Credential public key was not EC2 (FIDO-U2F)"));
    };
    let (Cbor::Bytes(x), Cbor::Bytes(y)) = (x, y) else {
        return Err(Other("TypeError"));
    };
    let sig = cbor_bytes(sig).ok_or(Other("TypeError"))?;
    let mut data = vec![0x00];
    data.extend(rp_id_hash);
    data.extend(sha256(client_data));
    data.extend(&attested.credential_id);
    data.push(0x04);
    data.extend(x);
    data.extend(y);
    map_signature(
        cose::verify_signature(&leaf, &cbor::int(-7), sig, &data),
        "Could not verify attestation statement signature (FIDO-U2F)",
    )
}

// ---------------------------------------------------------------------------
// 认证
// ---------------------------------------------------------------------------

/// 校验认证断言（Python `PassKeyHelper.verify_authentication_response`）。
///
/// 返回 `(是否通过, 签名计数)`：通过时为新计数，失败时为原计数。
#[must_use]
pub fn verify_authentication(
    credential: &Value,
    expected_challenge: &str,
    credential_public_key: &str,
    current_sign_count: i64,
    rp: &RelyingParty,
) -> (bool, i64) {
    if let Some(count) = authenticate(
        credential,
        expected_challenge,
        credential_public_key,
        current_sign_count,
        rp,
    ) {
        (true, count)
    } else {
        tracing::error!("验证认证响应失败");
        (false, current_sign_count)
    }
}

fn authenticate(
    credential: &Value,
    expected_challenge: &str,
    credential_public_key: &str,
    current_sign_count: i64,
    rp: &RelyingParty,
) -> Option<i64> {
    let challenge = b64::py_urlsafe_b64decode(&format!("{expected_challenge}=="))?;
    let public_key = b64::py_urlsafe_b64decode(&format!("{credential_public_key}=="))?;
    let object = credential.as_object()?;
    let id = json_str(object, "id")?;
    let raw_id = json_str(object, "rawId")?;
    let response = object.get("response")?.as_object()?;
    let client_data = json_str(response, "clientDataJSON")?;
    let authenticator_data = json_str(response, "authenticatorData")?;
    let signature = json_str(response, "signature")?;
    if json_str(object, "type") != Some("public-key") || !valid_attachment(object) {
        return None;
    }
    match response.get("userHandle") {
        None | Some(Value::Null) => {}
        Some(Value::String(handle)) => {
            b64::base64url_to_bytes(handle)?;
        }
        Some(_) => return None,
    }
    let raw_id = b64::base64url_to_bytes(raw_id)?;
    let client_data = b64::base64url_to_bytes(client_data)?;
    let authenticator_data = b64::base64url_to_bytes(authenticator_data)?;
    let signature = b64::base64url_to_bytes(signature)?;

    if b64::encode(&raw_id) != id {
        return None;
    }
    check_client_data(&client_data, "webauthn.get", &challenge, &rp.origin).ok()?;
    let auth_data = parse_authenticator_data(&authenticator_data)?;
    if auth_data.rp_id_hash != sha256(rp.rp_id.as_bytes()) || !auth_data.up {
        return None;
    }
    if rp.require_uv && !auth_data.uv {
        return None;
    }
    if (auth_data.sign_count > 0 || current_sign_count > 0)
        && auth_data.sign_count <= current_sign_count
    {
        return None;
    }
    let mut data = authenticator_data;
    data.extend(sha256(&client_data));
    let decoded = cose::decode_credential_public_key(&public_key).ok()?;
    let key = cose::to_public_key(&decoded).ok()?;
    cose::verify_signature(&key, decoded.alg(), &signature, &data).ok()?;
    if auth_data.bs && !auth_data.be {
        return None;
    }
    Some(auth_data.sign_count)
}
