//! 文件响应：Python `mimetypes.guess_type`（仅内置表）与 Starlette `FileResponse` 的
//! `last-modified`、`etag` 响应头。

use std::fmt::Write as _;

use md5::{Digest, Md5};
use mp_fsworker::json::py_float_str;

use crate::tables::{ENCODINGS_MAP, SUFFIX_MAP, TYPES_MAP};

fn lookup(table: &'static [(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// `posixpath.splitext`：最后一个 `.` 之后为扩展名（忽略文件名开头的连续 `.`）。
#[must_use]
pub fn splitext(path: &str) -> (String, String) {
    let sep = path.rfind('/').map_or(0, |i| i + 1);
    let Some(dot) = path.rfind('.') else {
        return (path.to_owned(), String::new());
    };
    if dot <= sep {
        return (path.to_owned(), String::new());
    }
    if path[sep..dot].chars().all(|c| c == '.') {
        return (path.to_owned(), String::new());
    }
    (path[..dot].to_owned(), path[dot..].to_owned())
}

/// `urllib.parse.urlparse(url).scheme`（仅判断是否存在长度大于 1 的协议名）。
fn url_scheme(url: &str) -> Option<&str> {
    let colon = url.find(':')?;
    let scheme = &url[..colon];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    (first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && scheme.len() > 1)
        .then_some(scheme)
}

/// `mimetypes.guess_type(path)`（严格表）：返回 `(类型, 编码)`。
///
/// 带协议名的 URL（如 `data:`）不在本地文件场景内，按无法识别处理。
#[must_use]
pub fn guess_type(path: &str) -> (Option<&'static str>, Option<&'static str>) {
    if url_scheme(path).is_some() {
        return (None, None);
    }
    let (mut base, mut ext) = splitext(path);
    while let Some(mapped) = lookup(SUFFIX_MAP, &ext.to_lowercase()) {
        (base, ext) = splitext(&format!("{base}{mapped}"));
    }
    let encoding = lookup(ENCODINGS_MAP, &ext);
    if encoding.is_some() {
        (_, ext) = splitext(&base);
    }
    (lookup(TYPES_MAP, &ext.to_lowercase()), encoding)
}

/// `FileResponse` 的 `content-type`：`guess_type` 失败时为 `application/octet-stream`；
/// `text/*` 追加 `; charset=utf-8`。
#[must_use]
pub fn file_media_type(path: &str) -> String {
    let media = guess_type(path).0.unwrap_or("application/octet-stream");
    if media.starts_with("text/") {
        format!("{media}; charset=utf-8")
    } else {
        media.to_owned()
    }
}

/// `email.utils.formatdate(seconds, usegmt=True)`。
#[must_use]
pub fn http_date(seconds: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let secs = seconds.floor() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]
        [usize::try_from(days.rem_euclid(7)).unwrap_or(0)];
    let month_name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][usize::try_from(month - 1).unwrap_or(0)];
    format!(
        "{weekday}, {day:02} {month_name} {year:04} {:02}:{:02}:{:02} GMT",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `FileResponse` 的 `etag`：`md5(str(st_mtime) + "-" + str(st_size))`，带双引号。
#[must_use]
pub fn etag(st_mtime: f64, size: u64) -> String {
    let digest = Md5::digest(format!("{}-{size}", py_float_str(st_mtime)).as_bytes());
    let hex = digest.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    });
    format!("\"{hex}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(http_date(0.0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_700_000_000.9), "Tue, 14 Nov 2023 22:13:20 GMT");
    }

    #[test]
    fn splitext_matches_posixpath() {
        assert_eq!(splitext("/a/.hidden"), ("/a/.hidden".into(), String::new()));
        assert_eq!(splitext("/a/b.tar.gz"), ("/a/b.tar".into(), ".gz".into()));
        assert_eq!(splitext("a..b"), ("a.".into(), ".b".into()));
        assert_eq!(splitext("/x.d/b"), ("/x.d/b".into(), String::new()));
    }
}
