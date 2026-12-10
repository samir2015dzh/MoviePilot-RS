//! 企业微信回调加解密（Python `app/adapters/external/wechat.py` 的 `WXBizMsgCrypt`）。
//!
//! 算法：明文 = 16 位随机数字 + 大端 `u32` 消息长度 + 消息 + ReceiveId，PKCS#7 补齐到 32 字节，
//! AES-256-CBC（IV 为密钥前 16 字节）后 base64；签名为排序后
//! `[token, timestamp, nonce, encrypt]` 拼接的 SHA-1。解密完全沿用 Python 的宽松行为：
//! 非严格 base64、不校验填充字节、按切片截断越界长度。

use aes::Aes256;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
use sha1::{Digest, Sha1};

use crate::py;

/// 成功。
pub const OK: i32 = 0;
/// 签名校验失败。
pub const VALIDATE_SIGNATURE_ERROR: i32 = -40001;
/// XML 解析失败。
pub const PARSE_XML_ERROR: i32 = -40002;
/// 签名计算失败。
pub const COMPUTE_SIGNATURE_ERROR: i32 = -40003;
/// AES 密钥非法。
pub const ILLEGAL_AES_KEY: i32 = -40004;
/// `ReceiveId` 校验失败。
pub const VALIDATE_CORPID_ERROR: i32 = -40005;
/// AES 加密失败。
pub const ENCRYPT_AES_ERROR: i32 = -40006;
/// AES 解密失败。
pub const DECRYPT_AES_ERROR: i32 = -40007;
/// 解密后缓冲区非法。
pub const ILLEGAL_BUFFER: i32 = -40008;
/// base64 编码失败。
pub const ENCODE_BASE64_ERROR: i32 = -40009;
/// base64 解码失败。
pub const DECODE_BASE64_ERROR: i32 = -40010;
/// 生成回包 XML 失败。
pub const GEN_RETURN_XML_ERROR: i32 = -40011;

/// PKCS#7 块大小（企业微信固定 32）。
pub const BLOCK_SIZE: usize = 32;

/// `FormatException('[error]: EncodingAESKey unvalid !')`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatException;

impl std::fmt::Display for FormatException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[error]: EncodingAESKey unvalid !")
    }
}

impl std::error::Error for FormatException {}

/// 解密结果中 `ReceiveId` 不是合法 UTF-8（Python 未捕获的 `UnicodeDecodeError`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnicodeDecodeError(pub String);

impl std::fmt::Display for UnicodeDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnicodeDecodeError {}

/// 解密返回：`Ok((code, content))`，或 Python 会向上抛出的 `UnicodeDecodeError`。
pub type DecryptResult = Result<(i32, Option<Vec<u8>>), UnicodeDecodeError>;

/// `SHA1.getSHA1(token, timestamp, nonce, encrypt)`：任一为 `None` 时排序失败，返回 -40003。
#[must_use]
pub fn sha1_signature(
    token: Option<&str>,
    timestamp: Option<&str>,
    nonce: Option<&str>,
    encrypt: Option<&str>,
) -> (i32, Option<String>) {
    let (Some(token), Some(timestamp), Some(nonce), Some(encrypt)) =
        (token, timestamp, nonce, encrypt)
    else {
        return (COMPUTE_SIGNATURE_ERROR, None);
    };
    let mut parts = [token, timestamp, nonce, encrypt];
    parts.sort_unstable();
    let digest = Sha1::digest(parts.concat().as_bytes());
    (OK, Some(hex(&digest)))
}

fn hex(bytes: &[u8]) -> String {
    crate::py::hex_lower(bytes)
}

/// `PKCS7Encoder.encode`：补齐到 32 字节，已对齐时补整块。
#[must_use]
pub fn pkcs7_encode(text: &[u8]) -> Vec<u8> {
    let pad = BLOCK_SIZE - text.len() % BLOCK_SIZE;
    let mut out = text.to_vec();
    #[allow(clippy::cast_possible_truncation)]
    out.extend(std::iter::repeat_n(pad as u8, pad));
    out
}

/// `XMLParse.extract`：解析 XML，取根元素的直接子元素 `Encrypt` 的文本。
#[must_use]
pub fn extract_encrypt(xml: &str) -> (i32, Option<String>) {
    let Ok(doc) = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..roxmltree::ParsingOptions::default()
        },
    ) else {
        return (PARSE_XML_ERROR, None);
    };
    let Some(encrypt) = doc.root_element().children().find(|n| {
        n.is_element() && n.tag_name().name() == "Encrypt" && n.tag_name().namespace().is_none()
    }) else {
        return (PARSE_XML_ERROR, None);
    };
    let text = element_text(encrypt);
    (OK, text)
}

/// `ElementTree` `.text`：首个子元素之前的文本（含 CDATA），没有时为 `None`。
fn element_text(node: roxmltree::Node<'_, '_>) -> Option<String> {
    let mut out: Option<String> = None;
    for child in node.children() {
        if child.is_element() {
            break;
        }
        if child.is_text() {
            out.get_or_insert_with(String::new)
                .push_str(child.text().unwrap_or(""));
        }
    }
    out
}

/// `XMLParse.generate`：被动回复包。
#[must_use]
pub fn generate_reply(encrypt: &str, signature: &str, timestamp: &str, nonce: &str) -> String {
    format!(
        "<xml>\n<Encrypt><![CDATA[{encrypt}]]></Encrypt>\n<MsgSignature><![CDATA[{signature}]]></MsgSignature>\n<TimeStamp>{timestamp}</TimeStamp>\n<Nonce><![CDATA[{nonce}]]></Nonce>\n</xml>"
    )
}

/// 企业微信消息加解密器（`WXBizMsgCrypt`）。
#[derive(Clone)]
pub struct WxBizMsgCrypt {
    key: [u8; 32],
    token: Option<String>,
    receive_id: Option<String>,
}

impl std::fmt::Debug for WxBizMsgCrypt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WxBizMsgCrypt")
            .field("receive_id", &self.receive_id)
            .finish_non_exhaustive()
    }
}

impl WxBizMsgCrypt {
    /// `WXBizMsgCrypt(sToken, sEncodingAESKey, sReceiveId)`：密钥为 `b64decode(key + "=")`，
    /// 必须恰好 32 字节，否则 [`FormatException`]。
    pub fn new(
        token: Option<&str>,
        encoding_aes_key: Option<&str>,
        receive_id: Option<&str>,
    ) -> Result<Self, FormatException> {
        let encoding_aes_key = encoding_aes_key.ok_or(FormatException)?;
        let decoded = py::b64decode_lenient(format!("{encoding_aes_key}=").as_bytes())
            .map_err(|_| FormatException)?;
        let key: [u8; 32] = decoded.try_into().map_err(|_| FormatException)?;
        Ok(Self {
            key,
            token: token.map(str::to_owned),
            receive_id: receive_id.map(str::to_owned),
        })
    }

    /// `Prpcrypt.encrypt`：返回 base64 密文。
    #[must_use]
    pub fn encrypt_with_prefix(&self, message: &str, random_prefix: &[u8]) -> String {
        let receive_id = self.receive_id.as_deref().unwrap_or("");
        let body = message.as_bytes();
        let mut plain = random_prefix.to_vec();
        #[allow(clippy::cast_possible_truncation)]
        plain.extend_from_slice(&(body.len() as u32).to_be_bytes());
        plain.extend_from_slice(body);
        plain.extend_from_slice(receive_id.as_bytes());
        let mut buffer = pkcs7_encode(&plain);
        let len = buffer.len();
        let iv: [u8; 16] = self.key[..16].try_into().unwrap_or([0; 16]);
        let ciphertext = cbc::Encryptor::<Aes256>::new(&self.key.into(), &iv.into())
            .encrypt_padded::<NoPadding>(&mut buffer, len)
            .map_or_else(|_| Vec::new(), <[u8]>::to_vec);
        py::b64encode(&ciphertext)
    }

    /// `Prpcrypt.decrypt`。
    pub fn decrypt(&self, text: &str) -> DecryptResult {
        let Ok(cipher) = py::b64decode_lenient(text.as_bytes()) else {
            return Ok((DECRYPT_AES_ERROR, None));
        };
        if cipher.len() % 16 != 0 {
            return Ok((DECRYPT_AES_ERROR, None));
        }
        let iv: [u8; 16] = self.key[..16].try_into().unwrap_or([0; 16]);
        let mut buffer = cipher;
        let Ok(plain) = cbc::Decryptor::<Aes256>::new(&self.key.into(), &iv.into())
            .decrypt_padded::<NoPadding>(&mut buffer)
        else {
            return Ok((DECRYPT_AES_ERROR, None));
        };
        let Some(&pad) = plain.last() else {
            return Ok((ILLEGAL_BUFFER, None));
        };
        // plain_text[16:-pad]：pad 为 0 时切片为空。
        let end = if pad == 0 {
            0
        } else {
            plain.len().saturating_sub(usize::from(pad))
        };
        let content = if end > 16 { &plain[16..end] } else { &[][..] };
        let Some(len_bytes) = content.get(..4) else {
            return Ok((ILLEGAL_BUFFER, None));
        };
        let xml_len =
            u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        let rest = &content[4..];
        let split = xml_len.min(rest.len());
        let (xml, from_id) = rest.split_at(split);
        let from_id = std::str::from_utf8(from_id).map_err(|e| utf8_error(from_id, &e))?;
        if self.receive_id.as_deref() != Some(from_id) {
            return Ok((VALIDATE_CORPID_ERROR, None));
        }
        Ok((OK, Some(xml.to_vec())))
    }

    /// `VerifyURL`：校验签名后解密 echostr。
    pub fn verify_url(
        &self,
        msg_signature: &str,
        timestamp: &str,
        nonce: &str,
        echo_str: &str,
    ) -> DecryptResult {
        let (code, signature) = sha1_signature(
            self.token.as_deref(),
            Some(timestamp),
            Some(nonce),
            Some(echo_str),
        );
        if code != OK {
            return Ok((code, None));
        }
        if signature.as_deref() != Some(msg_signature) {
            return Ok((VALIDATE_SIGNATURE_ERROR, None));
        }
        self.decrypt(echo_str)
    }

    /// `EncryptMsg`：加密回复并生成 XML 回包。`random_prefix` 为 16 位数字字节。
    #[must_use]
    pub fn encrypt_msg(
        &self,
        reply: &str,
        nonce: &str,
        timestamp: &str,
        random_prefix: &[u8],
    ) -> (i32, Option<String>) {
        let encrypt = self.encrypt_with_prefix(reply, random_prefix);
        let (code, signature) = sha1_signature(
            self.token.as_deref(),
            Some(timestamp),
            Some(nonce),
            Some(&encrypt),
        );
        let Some(signature) = signature.filter(|_| code == OK) else {
            return (code, None);
        };
        (
            OK,
            Some(generate_reply(&encrypt, &signature, timestamp, nonce)),
        )
    }

    /// `DecryptMsg`：从 XML 取 `Encrypt`、校验签名并解密。
    pub fn decrypt_msg(
        &self,
        post_data: &str,
        msg_signature: &str,
        timestamp: &str,
        nonce: &str,
    ) -> DecryptResult {
        let (code, encrypt) = extract_encrypt(post_data);
        if code != OK {
            return Ok((code, None));
        }
        let (code, signature) = sha1_signature(
            self.token.as_deref(),
            Some(timestamp),
            Some(nonce),
            encrypt.as_deref(),
        );
        if code != OK {
            return Ok((code, None));
        }
        if signature.as_deref() != Some(msg_signature) {
            return Ok((VALIDATE_SIGNATURE_ERROR, None));
        }
        self.decrypt(encrypt.as_deref().unwrap_or(""))
    }
}

/// 复现 `CPython` `UnicodeDecodeError` 消息。
pub(crate) fn utf8_error(bytes: &[u8], error: &std::str::Utf8Error) -> UnicodeDecodeError {
    let position = error.valid_up_to();
    let byte = bytes[position];
    let reason = match error.error_len() {
        None => "unexpected end of data",
        Some(_) if byte >= 0x80 && !(0xC2..=0xF4).contains(&byte) => "invalid start byte",
        Some(_) => "invalid continuation byte",
    };
    let end = position + error.error_len().unwrap_or(bytes.len() - position);
    if end - position > 1 {
        return UnicodeDecodeError(format!(
            "'utf-8' codec can't decode bytes in position {position}-{}: {reason}",
            end - 1
        ));
    }
    UnicodeDecodeError(format!(
        "'utf-8' codec can't decode byte 0x{byte:02x} in position {position}: {reason}"
    ))
}
