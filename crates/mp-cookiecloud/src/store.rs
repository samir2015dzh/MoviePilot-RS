//! 本地 `CookieCloud` 服务的数据部分（Python `app/api/servcookie.py`）。
//!
//! 每个用户 KEY 一个 `{uuid}.json`，内容为 `{"encrypted": "…"}`。KEY 只允许字母、数字、连字符与下划线，不能构成别的路径。

use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::crypto::{crypt_key, decrypt_json, parse_json};

/// 密文的字符数上限（Python `max_length=1024 * 1024 * 50`）。
pub const MAX_ENCRYPTED_CHARS: usize = 50 * 1024 * 1024;
/// 请求体上限，压缩前后都适用。Python 没有这一限制；密文上限之外留出 JSON 其余部分的余量，防止压缩炸弹。
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// 用户 KEY 的最大长度。
pub const MAX_UUID_CHARS: usize = 128;

/// 用户 KEY 是否只含 ASCII 字母、数字、连字符与下划线（Python `^[a-zA-Z0-9_-]+$`）。
#[must_use]
pub fn is_plain_uuid(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn data_file(dir: &Path, uuid: &str) -> std::io::Result<PathBuf> {
    if is_plain_uuid(uuid) {
        Ok(dir.join(format!("{uuid}.json")))
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "用户 KEY 只能包含字母、数字、连字符与下划线",
        ))
    }
}

/// 同时上传时各写各的临时文件。
fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// 没有设认证头时，最多保存的用户 KEY 数与总字节数：那时谁都能上传，不能任它写满磁盘。
pub const OPEN_MAX_FILES: usize = 20;
/// 见 [`OPEN_MAX_FILES`]。
pub const OPEN_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// 没有设认证头时，再保存这份密文是否仍在限额内；已有的 KEY 可以继续更新。
///
/// # Errors
///
/// KEY 不合法或目录无法读取。
pub async fn has_room(dir: &Path, uuid: &str, encrypted: &str) -> std::io::Result<bool> {
    let own = data_file(dir, uuid)?;
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let (mut files, mut bytes) = (1, u64::try_from(encrypted.len()).unwrap_or(u64::MAX));
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path == own || path.extension().is_none_or(|kind| kind != "json") {
            continue;
        }
        files += 1;
        // 期间被删掉的不算。
        let size = entry.metadata().await.map_or(0, |found| found.len());
        bytes = bytes.saturating_add(size);
    }
    Ok(files <= OPEN_MAX_FILES && bytes <= OPEN_MAX_BYTES)
}

/// 保存密文并回读核对，返回内容是否一致。
///
/// # Errors
///
/// KEY 不合法或文件读写失败。
pub async fn save(dir: &Path, uuid: &str, encrypted: &str) -> std::io::Result<bool> {
    let path = data_file(dir, uuid)?;
    let content = mp_core::pyjson::dumps_default(&json!({"encrypted": encrypted}));
    // 先写临时文件再改名：写到一半断电或磁盘满时，上一份还在。
    let partial = path.with_extension(format!("{:x}.tmp", rand_suffix()));
    let written = async {
        tokio::fs::write(&partial, &content).await?;
        tokio::fs::rename(&partial, &path).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    written?;
    Ok(tokio::fs::read(&path).await? == content.as_bytes())
}

/// 读取密文；没有保存过时为 `None`。
///
/// # Errors
///
/// KEY 不合法、文件读取失败或内容不是密文载荷。
pub async fn load(dir: &Path, uuid: &str) -> Result<Option<String>, String> {
    let path = data_file(dir, uuid).map_err(|e| e.to_string())?;
    // 与 Python `Path.exists()` 相同，名称过长等无法访问的路径视为不存在。
    if tokio::fs::metadata(&path).await.is_err() {
        return Ok(None);
    }
    let content = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
    match parse_json(String::from_utf8_lossy(&content).as_bytes())? {
        Value::Object(mut map) => match map.shift_remove("encrypted") {
            Some(Value::String(encrypted)) => Ok(Some(encrypted)),
            _ => Err("CookieCloud 数据文件缺少密文".to_owned()),
        },
        _ => Err("CookieCloud 数据文件不是 JSON 对象".to_owned()),
    }
}

/// 用密码解密载荷；密文为空、密码错误或内容没有 `cookie_data` 时为 `None`。
///
/// 返回对象的 `cookie_data` 在最前（Python 响应模型先输出声明字段，再输出其余字段）。
#[must_use]
pub fn decrypt_payload(uuid: &str, password: &str, encrypted: &str) -> Option<Value> {
    if encrypted.is_empty() {
        return None;
    }
    match decrypt_json(encrypted, &crypt_key(uuid, password)) {
        Ok(Value::Object(mut map)) => {
            let cookie_data = map.shift_remove("cookie_data")?;
            let mut out = Map::new();
            out.insert("cookie_data".to_owned(), cookie_data);
            out.extend(map);
            Some(Value::Object(out))
        }
        Ok(_) => None,
        Err(error) => {
            tracing::error!("解密Cookie数据失败：{error}");
            None
        }
    }
}

/// gzip 解压失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GunzipError {
    /// 不是有效的 gzip 数据
    Invalid,
    /// 解压后超过上限
    TooLarge,
}

/// 解压 gzip 请求体（可由多段组成），解压后不超过 `limit` 字节。
///
/// # Errors
///
/// 数据无效或超过上限。
pub fn gunzip(body: &[u8], limit: usize) -> Result<Vec<u8>, GunzipError> {
    // Python `gzip.decompress(b"")` 得到空内容。
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    flate2::read::MultiGzDecoder::new(body)
        .take(cap)
        .read_to_end(&mut out)
        .map_err(|_| GunzipError::Invalid)?;
    if out.len() > limit {
        return Err(GunzipError::TooLarge);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[tokio::test]
    async fn open_uploads_are_bounded() {
        let dir = std::env::temp_dir().join(format!("mp-cookiecloud-room-{}", std::process::id()));
        assert!(has_room(&dir, "a", "x").await.unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..OPEN_MAX_FILES {
            assert!(has_room(&dir, &format!("k{index}"), "x").await.unwrap());
            save(&dir, &format!("k{index}"), "x").await.unwrap();
        }
        assert!(!has_room(&dir, "other", "x").await.unwrap());
        // 已有的照常更新；总量也有上限。
        assert!(has_room(&dir, "k0", "xx").await.unwrap());
        let big = std::fs::File::create(dir.join("k1.json")).unwrap();
        big.set_len(OPEN_MAX_BYTES).unwrap();
        assert!(!has_room(&dir, "k0", "xx").await.unwrap());
        assert!(has_room(&dir, "k1", "xx").await.unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn gunzip_is_bounded() {
        let mut two = gzip(b"ab");
        two.extend(gzip(b"cd"));
        assert_eq!(gunzip(&two, 4).unwrap(), b"abcd");
        assert_eq!(gunzip(&two, 3), Err(GunzipError::TooLarge));
        assert_eq!(
            gunzip(&gzip(&vec![0; 1 << 20]), 1000),
            Err(GunzipError::TooLarge)
        );
        assert_eq!(gunzip(b"plain", 100), Err(GunzipError::Invalid));
        assert_eq!(gunzip(&gzip(b"abc")[..10], 100), Err(GunzipError::Invalid));
        assert_eq!(gunzip(b"", 100).unwrap(), b"");
    }

    #[tokio::test]
    async fn uuid_cannot_escape_the_directory() {
        let dir = std::env::temp_dir();
        for uuid in ["../abcde", "a/b", "", "abc.d", "用户标识符", "abcde\n"] {
            assert!(save(&dir, uuid, "x").await.is_err(), "{uuid}");
            assert!(load(&dir, uuid).await.is_err(), "{uuid}");
        }
        assert_eq!(load(&dir, &"a".repeat(5000)).await, Ok(None));
    }
}
