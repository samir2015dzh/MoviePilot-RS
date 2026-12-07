//! COSE `凭证公钥：py_webauthn` `decode_credential_public_key`、
//! `decoded_public_key_to_cryptography` 与 `verify_signature` 的移植（签名校验用 ring）。
//!
//! 支持范围与 Python 版的差异：
//! - ECDSA 只支持 `-7`（SHA-256）配 P-256/P-384；`-36`（SHA-512）与 P-521 ring 不支持，视为不支持的算法。
//! - RSA PKCS#1 v1.5 支持 `-65535`/`-257`/`-258`/`-259`；RSA-PSS（`-37`/`-38`/`-39`）按 RFC 8230
//!   要求的盐长等于摘要长度校验，Python 版（`PSS.MAX_LENGTH`）要求最大盐长。
//! - Ed25519 要求 `alg = -8`、`crv = 6`，与 Python 版相同。

use ciborium::value::Value;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};

use super::cbor;

/// 椭圆曲线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curve {
    /// P-256（COSE crv 1）。
    P256,
    /// P-384（COSE crv 2）。
    P384,
    /// P-521（COSE crv 3）。
    P521,
}

impl Curve {
    /// 坐标字节长度。
    #[must_use]
    pub fn field_len(self) -> usize {
        match self {
            Self::P256 => 32,
            Self::P384 => 48,
            Self::P521 => 66,
        }
    }
}

/// 可用于验签的公钥。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicKey {
    /// 椭圆曲线公钥（未压缩点 `04 || x || y`）。
    Ec {
        /// 曲线。
        curve: Curve,
        /// 未压缩点。
        point: Vec<u8>,
    },
    /// RSA 公钥（去掉前导零的大端整数）。
    Rsa {
        /// 模数。
        n: Vec<u8>,
        /// 公开指数。
        e: Vec<u8>,
    },
    /// Ed25519 公钥。
    Ed25519(Vec<u8>),
}

fn strip_leading_zeros(bytes: &[u8]) -> Vec<u8> {
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    bytes[start..].to_vec()
}

impl PublicKey {
    /// 由大端整数构造 RSA 公钥。
    #[must_use]
    pub fn rsa(n: &[u8], e: &[u8]) -> Self {
        Self::Rsa {
            n: strip_leading_zeros(n),
            e: strip_leading_zeros(e),
        }
    }
}

/// 解码后的 COSE 公钥（字段保留原始 CBOR 值，类型检查推迟到使用处，与 Python 一致）。
#[derive(Debug, Clone, PartialEq)]
pub enum DecodedKey {
    /// OKP（kty 1）。
    Okp {
        /// 算法。
        alg: Value,
        /// 曲线。
        crv: Value,
        /// 公钥。
        x: Value,
    },
    /// EC2（kty 2）。
    Ec2 {
        /// 算法。
        alg: Value,
        /// 曲线。
        crv: Value,
        /// x 坐标。
        x: Value,
        /// y 坐标。
        y: Value,
    },
    /// RSA（kty 3）。
    Rsa {
        /// 算法。
        alg: Value,
        /// 模数。
        n: Value,
        /// 公开指数。
        e: Value,
    },
}

impl DecodedKey {
    /// 公钥声明的算法。
    #[must_use]
    pub fn alg(&self) -> &Value {
        match self {
            Self::Okp { alg, .. } | Self::Ec2 { alg, .. } | Self::Rsa { alg, .. } => alg,
        }
    }
}

/// 解码凭证公钥；失败时返回 Python 侧对应的异常类名。
pub fn decode_credential_public_key(key: &[u8]) -> Result<DecodedKey, &'static str> {
    let first = *key.first().ok_or("IndexError")?;
    if first == 0x04 {
        let slice = |from: usize, to: usize| {
            Value::Bytes(key[from.min(key.len())..to.min(key.len())].to_vec())
        };
        return Ok(DecodedKey::Ec2 {
            alg: cbor::int(-7),
            crv: cbor::int(1),
            x: slice(1, 33),
            y: slice(33, 65),
        });
    }
    let decoded = cbor::parse(key).ok_or("InvalidCBORData")?;
    let Value::Map(entries) = decoded else {
        return Err("TypeError");
    };
    let get = |label: i64| {
        cbor::map_get_int(&entries, label)
            .cloned()
            .ok_or("KeyError")
    };
    let kty = get(1)?;
    let alg = get(3)?;
    if !cbor::truthy(&kty) || !cbor::truthy(&alg) {
        return Err("InvalidPublicKeyStructure");
    }
    let require = |value: Value| {
        if cbor::truthy(&value) {
            Ok(value)
        } else {
            Err("InvalidPublicKeyStructure")
        }
    };
    match cbor::as_int(&kty) {
        Some(1) => {
            let crv = get(-1)?;
            let x = get(-2)?;
            Ok(DecodedKey::Okp {
                alg,
                crv: require(crv)?,
                x: require(x)?,
            })
        }
        Some(2) => {
            let crv = get(-1)?;
            let x = get(-2)?;
            let y = get(-3)?;
            Ok(DecodedKey::Ec2 {
                alg,
                crv: require(crv)?,
                x: require(x)?,
                y: require(y)?,
            })
        }
        Some(3) => {
            let n = get(-1)?;
            let e = get(-2)?;
            Ok(DecodedKey::Rsa {
                alg,
                n: require(n)?,
                e: require(e)?,
            })
        }
        _ => Err("UnsupportedPublicKeyType"),
    }
}

fn bytes_of(value: &Value) -> Result<&[u8], &'static str> {
    match value {
        Value::Bytes(b) => Ok(b),
        _ => Err("TypeError"),
    }
}

/// 转为可验签公钥；失败时返回 Python 侧对应的异常类名。
pub fn to_public_key(key: &DecodedKey) -> Result<PublicKey, &'static str> {
    match key {
        DecodedKey::Ec2 { crv, x, y, .. } => {
            let x = strip_leading_zeros(bytes_of(x)?);
            let y = strip_leading_zeros(bytes_of(y)?);
            let curve = match cbor::as_int(crv) {
                Some(1) => Curve::P256,
                Some(2) => Curve::P384,
                Some(3) => Curve::P521,
                _ => return Err("UnsupportedEC2Curve"),
            };
            let len = curve.field_len();
            if x.len() > len || y.len() > len {
                return Err("ValueError");
            }
            let mut point = vec![0u8; 1 + 2 * len];
            point[0] = 0x04;
            point[1 + len - x.len()..=len].copy_from_slice(&x);
            point[1 + 2 * len - y.len()..].copy_from_slice(&y);
            Ok(PublicKey::Ec { curve, point })
        }
        DecodedKey::Rsa { n, e, .. } => Ok(PublicKey::rsa(bytes_of(n)?, bytes_of(e)?)),
        DecodedKey::Okp { alg, crv, x } => {
            if cbor::as_int(alg) != Some(-8) || cbor::as_int(crv) != Some(6) {
                return Err("UnsupportedPublicKey");
            }
            let x = bytes_of(x)?;
            if x.len() != 32 {
                return Err("ValueError");
            }
            Ok(PublicKey::Ed25519(x.to_vec()))
        }
    }
}

/// 验签失败的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureError {
    /// 签名不正确（Python `InvalidSignature`）。
    Invalid,
    /// 算法或曲线不受支持（Python `UnsupportedAlgorithm` 等），附异常类名。
    Unsupported(&'static str),
}

/// 按 COSE 算法校验签名（Python `verify_signature`）。
pub fn verify_signature(
    key: &PublicKey,
    alg: &Value,
    signature_bytes: &[u8],
    data: &[u8],
) -> Result<(), SignatureError> {
    let alg = cbor::as_int(alg);
    let result = match key {
        PublicKey::Ec { curve, point } => {
            let algorithm: &dyn signature::VerificationAlgorithm = match (alg, curve) {
                (Some(-7), Curve::P256) => &signature::ECDSA_P256_SHA256_ASN1,
                (Some(-7), Curve::P384) => &signature::ECDSA_P384_SHA256_ASN1,
                _ => return Err(SignatureError::Unsupported("UnsupportedAlgorithm")),
            };
            UnparsedPublicKey::new(algorithm, point).verify(data, signature_bytes)
        }
        PublicKey::Rsa { n, e } => {
            let params: &signature::RsaParameters = match alg {
                Some(-65535) => &signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
                Some(-257) => &signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY,
                Some(-258) => &signature::RSA_PKCS1_2048_8192_SHA384,
                Some(-259) => &signature::RSA_PKCS1_1024_8192_SHA512_FOR_LEGACY_USE_ONLY,
                Some(-37) => &signature::RSA_PSS_2048_8192_SHA256,
                Some(-38) => &signature::RSA_PSS_2048_8192_SHA384,
                Some(-39) => &signature::RSA_PSS_2048_8192_SHA512,
                _ => return Err(SignatureError::Unsupported("UnsupportedAlgorithm")),
            };
            RsaPublicKeyComponents { n, e }.verify(params, data, signature_bytes)
        }
        PublicKey::Ed25519(x) => {
            UnparsedPublicKey::new(&signature::ED25519, x).verify(data, signature_bytes)
        }
    };
    result.map_err(|_| SignatureError::Invalid)
}
