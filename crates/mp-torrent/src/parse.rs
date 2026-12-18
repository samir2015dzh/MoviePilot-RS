//! 种子内容解析：根目录名与文件清单（`TorrentHelper.get_fileinfo_from_torrent_content`）、
//! 实际下载身份（`app/domain/torrent.py` 的 `download_hashes`）。

use std::collections::BTreeSet;

use sha1::{Digest as _, Sha1};
use sha2::Sha256;

use crate::bencode::{Decoded, PyVal, decode_lenient, dictionary_slices};
use crate::pyurl;

/// `is_magnet_link`：以 `magnet:` 开头（区分大小写）。
#[must_use]
pub fn is_magnet_link(content: &[u8]) -> bool {
    content.starts_with(b"magnet:")
}

/// `os.path.join(base, *parts)`（POSIX）。
fn posix_join(base: &str, parts: &[String]) -> String {
    let mut path = base.to_owned();
    for part in parts {
        if part.starts_with('/') {
            path.clone_from(part);
        } else if path.is_empty() || path.ends_with('/') {
            path.push_str(part);
        } else {
            path.push('/');
            path.push_str(part);
        }
    }
    path
}

/// `PurePosixPath(text).parts`。
fn pure_parts(text: &str) -> Vec<String> {
    let root = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let mut parts: Vec<String> = Vec::new();
    if !root.is_empty() {
        parts.push(root.to_owned());
    }
    parts.extend(
        text.split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .map(str::to_owned),
    );
    parts
}

/// 种子 `info.files[*].path` 展开为路径片段（Python 迭代该值的结果）；类型不支持时为 `None`。
fn path_parts(path: &PyVal) -> Option<Vec<String>> {
    match path {
        PyVal::List(items) => items
            .iter()
            .map(|item| match item {
                PyVal::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        PyVal::Str(s) => Some(s.chars().map(String::from).collect()),
        PyVal::Dict(items) => items
            .iter()
            .map(|(k, _)| match k {
                PyVal::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        PyVal::Bytes(b) if b.is_empty() => Some(Vec::new()),
        _ => None,
    }
}

/// `Torrent.files` 的文件名列表；Python 会抛异常的结构返回 `None`。
fn torrent_file_names(info: &PyVal) -> Option<Vec<String>> {
    let PyVal::Dict(_) = info else {
        return None;
    };
    let Some(files) = info.get("files") else {
        let name = info.get("name")?;
        info.get("length")?;
        return match name {
            PyVal::Str(s) => Some(vec![s.clone()]),
            // Python 原样返回非文本名称；这里无法表示，按解析失败处理
            _ => None,
        };
    };
    let base = info.get("name")?;
    let entries: Vec<&PyVal> = match files {
        PyVal::List(items) => items.iter().collect(),
        PyVal::Dict(items) if items.is_empty() => Vec::new(),
        PyVal::Str(s) if s.is_empty() => Vec::new(),
        PyVal::Bytes(b) if b.is_empty() => Vec::new(),
        _ => return None,
    };
    let PyVal::Str(base) = base else {
        return if entries.is_empty() {
            Some(Vec::new())
        } else {
            None
        };
    };
    let mut names = Vec::with_capacity(entries.len());
    for entry in entries {
        if !matches!(entry, PyVal::Dict(_)) {
            return None;
        }
        let parts = path_parts(entry.get("path")?)?;
        entry.get("length")?;
        names.push(posix_join(base, &parts));
    }
    Some(names)
}

/// `TorrentHelper.get_fileinfo_from_torrent_content`：（根目录名, 文件清单）。
///
/// 单文件种子根目录名为空；多文件种子去掉与根目录同名的第一级目录。磁力链接或解析失败返回空。
#[must_use]
pub fn torrent_file_info(content: &[u8]) -> (String, Vec<String>) {
    torrent_file_info_inner(content).unwrap_or_default()
}

fn torrent_file_info_inner(content: &[u8]) -> Option<(String, Vec<String>)> {
    if content.is_empty() || is_magnet_link(content) {
        return Some((String::new(), Vec::new()));
    }
    let structure = match decode_lenient(content).ok()? {
        Decoded::One(value) if value.truthy() => value,
        Decoded::One(_) | Decoded::Stack { empty: true } => return Some(Default::default()),
        Decoded::Stack { empty: false } => return None,
    };
    if !matches!(structure, PyVal::Dict(_)) {
        return None;
    }
    let Some(info) = structure.get("info").filter(|i| i.truthy()) else {
        return Some(Default::default());
    };
    let files = torrent_file_names(info)?;
    if files.is_empty() {
        return Some(Default::default());
    }
    let name = match info.get("name") {
        Some(PyVal::Str(s)) => s.clone(),
        _ => return None,
    };
    if files.len() == 1 && files[0] == name {
        return Some((String::new(), vec![name]));
    }
    let mut list = Vec::with_capacity(files.len());
    for file in files {
        let parts = pure_parts(&file);
        let root = parts.first()?;
        if *root == name {
            let rest = &parts[1..];
            list.push(if rest.is_empty() {
                ".".to_owned()
            } else {
                rest.join("/")
            });
        } else {
            list.push(file);
        }
    }
    Some((name, list))
}

fn magnet_hashes(url: &str) -> Option<BTreeSet<String>> {
    let parts = pyurl::urlsplit_raw(url).ok()?;
    let mut hashes = BTreeSet::new();
    for value in pyurl::query_values(parts.query.as_deref().unwrap_or(""), "xt") {
        if let Some(hash) = value.strip_prefix("urn:btih:") {
            if hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                hashes.insert(hash.to_ascii_lowercase());
                continue;
            }
            if hash.len() == 32
                && hash
                    .chars()
                    .all(|c| c.is_ascii_alphabetic() || ('2'..='7').contains(&c))
            {
                let decoded = data_encoding::BASE32
                    .decode(hash.to_ascii_uppercase().as_bytes())
                    .ok()?;
                hashes.insert(hex::encode(decoded));
            }
        } else if let Some(digest) = value.strip_prefix("urn:btmh:1220")
            && digest.len() == 64
            && digest.chars().all(|c| c.is_ascii_hexdigit())
        {
            let digest = digest.to_ascii_lowercase();
            hashes.insert(digest[..40].to_owned());
            hashes.insert(digest);
        }
    }
    Some(hashes)
}

/// `download_hashes`（字节内容）：种子的 v1（info 的 SHA-1）与 v2（SHA-256 及其 40 位截断）身份，
/// 磁力链接取 `xt` 中的 btih/btmh。解析失败返回空集合。
#[must_use]
pub fn download_hashes(content: &[u8]) -> BTreeSet<String> {
    if is_magnet_link(content) {
        return std::str::from_utf8(content)
            .ok()
            .and_then(magnet_hashes)
            .unwrap_or_default();
    }
    info_hashes(content).unwrap_or_default()
}

/// `download_hashes`（文本内容）：只有磁力链接产生身份。
#[must_use]
pub fn download_hashes_text(content: &str) -> BTreeSet<String> {
    if content.starts_with("magnet:") {
        magnet_hashes(content).unwrap_or_default()
    } else {
        BTreeSet::new()
    }
}

fn info_hashes(content: &[u8]) -> Option<BTreeSet<String>> {
    let top = dictionary_slices(content).ok()?;
    let info = top
        .iter()
        .find(|(k, _)| *k == b"info")
        .map_or(&b""[..], |(_, v)| *v);
    let fields = dictionary_slices(info).ok()?;
    let mut hashes = BTreeSet::new();
    if fields.iter().any(|(k, _)| *k == b"pieces") {
        hashes.insert(hex::encode(Sha1::digest(info)));
    }
    if fields
        .iter()
        .any(|(k, v)| *k == b"meta version" && *v == b"i2e")
    {
        let digest = hex::encode(Sha256::digest(info));
        hashes.insert(digest[..40].to_owned());
        hashes.insert(digest);
    }
    Some(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_and_multi_file() {
        let single = b"d4:infod6:lengthi5e4:name5:a.mkv6:pieces0:ee";
        assert_eq!(
            torrent_file_info(single),
            (String::new(), vec!["a.mkv".to_owned()])
        );
        let multi = b"d4:infod5:filesld6:lengthi1e4:pathl4:S01E5:1.mkveed6:lengthi1e4:pathl3:sub5:x.asseee4:name4:Showee";
        assert_eq!(
            torrent_file_info(multi),
            (
                "Show".to_owned(),
                vec!["S01E/1.mkv".to_owned(), "sub/x.ass".to_owned()]
            )
        );
        assert_eq!(torrent_file_info(b"magnet:?xt=1"), (String::new(), vec![]));
        assert_eq!(torrent_file_info(b"<html>"), (String::new(), vec![]));
    }

    #[test]
    fn hashes() {
        let single = b"d4:infod6:lengthi5e4:name5:a.mkv6:pieces0:ee";
        let set = download_hashes(single);
        assert_eq!(set.len(), 1);
        let magnet = b"magnet:?xt=urn:btih:ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD&dn=x";
        assert_eq!(
            download_hashes(magnet).into_iter().collect::<Vec<_>>(),
            ["abcdefabcdefabcdefabcdefabcdefabcdefabcd"]
        );
        assert!(download_hashes_text("not magnet").is_empty());
    }
}
