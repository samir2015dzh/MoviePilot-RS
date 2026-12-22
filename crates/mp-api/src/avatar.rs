//! 用户头像的检查：按内容识别类型，限制大小，保存成 `data:` 地址（前端直接显示）。
//!
//! 规则与前端上传控件一致：JPEG、PNG、GIF、WebP，不超过 800 KiB。Python 版只在前端限制，接口原样保存任何内容。

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// 图片内容的字节上限。
pub(crate) const MAX_BYTES: usize = 800 * 1024;
/// 超过上限的提示。
pub(crate) const TOO_LARGE: &str = "头像图片不能超过 800 KB";
const UNSUPPORTED: &str = "头像仅支持 JPG、PNG、GIF、WEBP 图片";
const INVALID: &str = "头像地址不正确";
/// 图片地址的字节上限。
const MAX_URL: usize = 2048;

/// 图片内容换成 `data:` 地址，类型取自内容。
pub(crate) fn data_url(content: &[u8]) -> Result<String, &'static str> {
    if content.len() > MAX_BYTES {
        return Err(TOO_LARGE);
    }
    match mp_image::format::identify(content, true) {
        Some(mime @ ("image/jpeg" | "image/png" | "image/gif" | "image/webp")) => {
            Ok(format!("data:{mime};base64,{}", STANDARD.encode(content)))
        }
        _ => Err(UNSUPPORTED),
    }
}

/// 资料里提交的头像：空值与空串表示恢复默认，与 `current` 相同的旧值原样保留；`data:` 地址按内容检查并改成真实类型，
/// 另外只接受 `http(s)` 地址与站内路径。
pub(crate) fn submitted(
    value: Option<String>,
    current: Option<&str>,
) -> Result<Option<String>, &'static str> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() || Some(value.as_str()) == current {
        return Ok(Some(value));
    }
    if let Some(rest) = strip_prefix(&value, "data:") {
        let (header, payload) = rest.split_once(',').ok_or(UNSUPPORTED)?;
        if !header.to_ascii_lowercase().ends_with(";base64") {
            return Err(UNSUPPORTED);
        }
        // base64 每 4 个字符对应 3 个字节，明显超限的不再解码。
        if payload.len() / 4 * 3 > MAX_BYTES + 3 {
            return Err(TOO_LARGE);
        }
        let content = STANDARD.decode(payload).map_err(|_| UNSUPPORTED)?;
        return data_url(&content).map(Some);
    }
    let site_path = value.starts_with('/') && !value.starts_with("//") && !value.contains('\\');
    let remote = ["http://", "https://"]
        .iter()
        .any(|scheme| strip_prefix(&value, scheme).is_some_and(|rest| !rest.is_empty()));
    if (site_path || remote) && value.len() <= MAX_URL && !value.contains(char::is_control) {
        Ok(Some(value))
    } else {
        Err(INVALID)
    }
}

/// 不分大小写去掉前缀。
fn strip_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIF: &str = "R0lGODlhAQABAIAAAP///wAAACH5BAAAAAAALAAAAAABAAEAAAICRAEAOw==";

    fn check(value: &str) -> Result<Option<String>, &'static str> {
        submitted(Some(value.to_owned()), Some("data:image/ico;base64,旧值"))
    }

    #[test]
    fn declared_type_is_replaced_by_the_real_one() {
        let expected = Some(format!("data:image/gif;base64,{GIF}"));
        for declared in [
            "image/gif",
            "image/svg+xml",
            "text/html",
            "",
            "image/png;x=1",
        ] {
            assert_eq!(
                check(&format!("data:{declared};base64,{GIF}")),
                Ok(expected.clone())
            );
        }
        assert_eq!(check(&format!("DATA:image/gif;BASE64,{GIF}")), Ok(expected));
    }

    #[test]
    fn only_images_and_plain_addresses_are_accepted() {
        for kept in [
            "",
            "data:image/ico;base64,旧值",
            "https://img.example/a.png",
            "HTTP://img.example/a.png",
            "/avatar.png",
        ] {
            assert_eq!(check(kept), Ok(Some(kept.to_owned())), "{kept}");
        }
        assert_eq!(submitted(None, Some("x")), Ok(None));
        let svg = STANDARD.encode("<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>");
        let bmp = STANDARD.encode(b"BM not an image");
        for refused in [
            format!("data:image/svg+xml;base64,{svg}"),
            format!("data:image/png;base64,{svg}"),
            format!("data:image/png;base64,{bmp}"),
            "data:image/svg+xml,<svg/>".to_owned(),
            "data:image/png;base64,%%%".to_owned(),
            "data:".to_owned(),
        ] {
            assert_eq!(check(&refused), Err(UNSUPPORTED), "{refused}");
        }
        for refused in [
            "javascript:alert(1)",
            "//evil.example/a.png",
            "/\\evil.example/a.png",
            "https://",
            "ftp://img.example/a",
            "头像",
            "https://img.example/\n",
        ] {
            assert_eq!(check(refused), Err(INVALID), "{refused}");
        }
        assert_eq!(check(&format!("/{}", "a".repeat(MAX_URL))), Err(INVALID));
    }

    #[test]
    fn size_is_limited() {
        let mut content = STANDARD.decode(GIF).unwrap();
        content.resize(MAX_BYTES, 0);
        assert!(data_url(&content).is_ok());
        assert!(
            check(&format!(
                "data:image/gif;base64,{}",
                STANDARD.encode(&content)
            ))
            .is_ok()
        );
        content.push(0);
        assert_eq!(data_url(&content), Err(TOO_LARGE));
        for size in [MAX_BYTES + 1, MAX_BYTES + 3, MAX_BYTES * 2] {
            content.resize(size, 0);
            let url = format!("data:image/gif;base64,{}", STANDARD.encode(&content));
            assert_eq!(check(&url), Err(TOO_LARGE));
        }
    }
}
