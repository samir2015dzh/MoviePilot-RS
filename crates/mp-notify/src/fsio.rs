//! 本地文件读取，错误消息沿用 Python `OSError` 的格式。

use std::io::Read as _;
use std::path::PathBuf;

use crate::py;

/// `Path(path).expanduser()`：只展开开头的 `~`/`~/`。
#[must_use]
pub fn expanduser(path: &str) -> PathBuf {
    if (path == "~" || path.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        let mut out = PathBuf::from(home);
        if let Some(rest) = path.strip_prefix("~/") {
            out.push(rest);
        }
        return out;
    }
    PathBuf::from(path)
}

/// Python `OSError.__str__`：`[Errno N] 描述: 'path'`。
#[must_use]
pub fn os_error_message(error: &std::io::Error, path: &str) -> String {
    let (errno, text) = match error.kind() {
        std::io::ErrorKind::NotFound => (2, "No such file or directory"),
        std::io::ErrorKind::PermissionDenied => (13, "Permission denied"),
        std::io::ErrorKind::IsADirectory => (21, "Is a directory"),
        _ => return error.to_string(),
    };
    format!("[Errno {errno}] {text}: {}", py::repr_str(path))
}

/// `open(path, 'rb').read(limit)`；错误转成 Python 风格消息。
pub fn read_capped(path: &str, limit: usize) -> Result<Vec<u8>, String> {
    let expanded = expanduser(path);
    let file = std::fs::File::open(&expanded)
        .map_err(|e| os_error_message(&e, &expanded.to_string_lossy()))?;
    let mut out = Vec::new();
    file.take(limit as u64)
        .read_to_end(&mut out)
        .map_err(|e| os_error_message(&e, &expanded.to_string_lossy()))?;
    Ok(out)
}

/// `Path(name).name`。
#[must_use]
pub fn basename(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// 嗅探图片 MIME（企业微信 `_guess_mime_type`），无法识别时返回 `default`。
#[must_use]
pub fn guess_image_mime<'a>(content: &[u8], default: &'a str) -> &'a str {
    if content.is_empty() {
        return default;
    }
    if content.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if content.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if content.starts_with(b"GIF87a") || content.starts_with(b"GIF89a") {
        "image/gif"
    } else if content.starts_with(b"BM") {
        "image/bmp"
    } else if content.starts_with(b"RIFF")
        && content[..content.len().min(16)]
            .windows(4)
            .any(|w| w == b"WEBP")
    {
        "image/webp"
    } else {
        default
    }
}
