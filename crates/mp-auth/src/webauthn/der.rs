//! 只为取出 X.509 证书公钥的最小 DER 解析（packed / fido-u2f 证明的 `x5c` 叶子证书）。
//!
//! Python 版用 `cryptography` 完整解析证书；这里只走到 `tbsCertificate.subjectPublicKeyInfo`，
//! 支持 EC（P-256/P-384/P-521）、RSA 与 Ed25519 公钥，其余算法视为不支持。

use super::cose::{Curve, PublicKey};

struct Tlv<'a> {
    tag: u8,
    body: &'a [u8],
}

/// 读取一个 TLV，返回它和剩余字节（只支持单字节标签与定长长度）。
fn read_tlv(data: &[u8]) -> Option<(Tlv<'_>, &[u8])> {
    let (&tag, rest) = data.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let mut len = 0usize;
        for &b in &rest[..count] {
            len = (len << 8) | usize::from(b);
        }
        rest = &rest[count..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some((
        Tlv {
            tag,
            body: &rest[..len],
        },
        &rest[len..],
    ))
}

fn expect(data: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (tlv, rest) = read_tlv(data)?;
    (tlv.tag == tag).then_some((tlv.body, rest))
}

const SEQUENCE: u8 = 0x30;
const OID: u8 = 0x06;
const BIT_STRING: u8 = 0x03;
const INTEGER: u8 = 0x02;

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_P521: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x23];

/// 解析 DER 证书，返回主体公钥；结构无法识别时返回 `None`（对应 Python 的 `ValueError`）。
#[must_use]
pub fn certificate_public_key(der: &[u8]) -> Option<PublicKey> {
    let (certificate, _) = expect(der, SEQUENCE)?;
    let (tbs, _) = expect(certificate, SEQUENCE)?;
    let mut rest = tbs;
    // 可选的显式版本号 [0]。
    if rest.first() == Some(&0xa0) {
        rest = read_tlv(rest)?.1;
    }
    // serialNumber、signature、issuer、validity、subject。
    for _ in 0..5 {
        rest = read_tlv(rest)?.1;
    }
    let (spki, _) = expect(rest, SEQUENCE)?;
    let (algorithm, rest) = expect(spki, SEQUENCE)?;
    let (key_bits, _) = expect(rest, BIT_STRING)?;
    let (&unused_bits, key) = key_bits.split_first()?;
    if unused_bits != 0 {
        return None;
    }
    let (oid, params) = expect(algorithm, OID)?;
    if oid == OID_EC_PUBLIC_KEY {
        let (curve_oid, _) = expect(params, OID)?;
        let curve = match curve_oid {
            OID_P256 => Curve::P256,
            OID_P384 => Curve::P384,
            OID_P521 => Curve::P521,
            _ => return None,
        };
        if key.first() != Some(&0x04) || key.len() != 1 + 2 * curve.field_len() {
            return None;
        }
        Some(PublicKey::Ec {
            curve,
            point: key.to_vec(),
        })
    } else if oid == OID_RSA_ENCRYPTION {
        let (rsa_key, _) = expect(key, SEQUENCE)?;
        let (n, rest) = expect(rsa_key, INTEGER)?;
        let (e, _) = expect(rest, INTEGER)?;
        Some(PublicKey::rsa(n, e))
    } else if oid == OID_ED25519 {
        (key.len() == 32).then(|| PublicKey::Ed25519(key.to_vec()))
    } else {
        None
    }
}
