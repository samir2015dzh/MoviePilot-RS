//! 契约目录树的建立与读取（`contracts/storage/*.json` 回放共用）：路径与内容按 UTF-8 文本或
//! `{"fs_hex": ...}` 原始字节编码，根目录写成 `<root>`，与导出脚本的 `_build_tree`/`_tree_state` 一致。

#![allow(dead_code, clippy::missing_panics_doc)]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// 契约中文件的默认修改时间（纳秒）。
pub const FILE_MTIME_NS: i64 = 1_700_000_000_123_456_789;
/// 未显式指定的目录修改时间（纳秒）。
pub const DIR_MTIME_NS: i64 = 1_600_000_000_000_000_000;
pub const ROOT: &str = "<root>";

pub fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
            out
        })
}

pub fn replace_bytes(haystack: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < haystack.len() {
        if haystack[index..].starts_with(needle) {
            out.extend_from_slice(with);
            index += needle.len();
        } else {
            out.push(haystack[index]);
            index += 1;
        }
    }
    out
}

/// 契约文本解码为原始字节（`<root>`/`<relroot>` 替换为临时根目录）。
pub fn decode(value: &Value, root: &Path) -> OsString {
    let raw = match value {
        Value::String(s) => s.as_bytes().to_vec(),
        Value::Object(map) => unhex(map["fs_hex"].as_str().unwrap()),
        other => panic!("无法解码：{other}"),
    };
    let root_bytes = root.as_os_str().as_bytes();
    let with_rel = replace_bytes(&raw, b"<relroot>", &root_bytes[1..]);
    OsString::from_vec(replace_bytes(&with_rel, ROOT.as_bytes(), root_bytes))
}

/// 原始字节编码为契约文本（根目录换成 `<root>`，非 UTF-8 写成 `fs_hex`）。
pub fn encode(value: &OsStr, root: &Path) -> Value {
    let replaced = replace_bytes(
        value.as_bytes(),
        root.as_os_str().as_bytes(),
        ROOT.as_bytes(),
    );
    match String::from_utf8(replaced) {
        Ok(text) => Value::String(text),
        Err(err) => json!({"fs_hex": hex(err.as_bytes())}),
    }
}

pub fn set_mtime(path: &Path, ns: i64) {
    let ts = rustix::fs::Timespec {
        tv_sec: ns.div_euclid(1_000_000_000),
        tv_nsec: ns.rem_euclid(1_000_000_000),
    };
    rustix::fs::utimensat(
        rustix::fs::CWD,
        path,
        &rustix::fs::Timestamps {
            last_access: ts,
            last_modification: ts,
        },
        rustix::fs::AtFlags::empty(),
    )
    .unwrap();
}

pub fn build_tree(root: &Path, tree: &Value) {
    let mut explicit: Vec<(PathBuf, i64)> = Vec::new();
    for entry in tree.as_array().unwrap() {
        let rel = match &entry["path"] {
            Value::String(s) => s.as_bytes().to_vec(),
            other => unhex(other["fs_hex"].as_str().unwrap()),
        };
        let mut full = root.as_os_str().as_bytes().to_vec();
        full.push(b'/');
        full.extend_from_slice(&rel);
        let path = PathBuf::from(OsString::from_vec(full));
        match entry["type"].as_str().unwrap() {
            "dir" => {
                if !path.is_dir() {
                    fs::create_dir(&path).unwrap();
                }
                if let Some(mode) = entry.get("mode").and_then(Value::as_u64) {
                    fs::set_permissions(
                        &path,
                        fs::Permissions::from_mode(u32::try_from(mode).unwrap()),
                    )
                    .unwrap();
                }
                if let Some(ns) = entry.get("mtime_ns").and_then(Value::as_i64) {
                    explicit.push((path.clone(), ns));
                }
            }
            "file" => {
                fs::write(
                    &path,
                    entry
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
                .unwrap();
                let mode = entry.get("mode").and_then(Value::as_u64).unwrap_or(0o644);
                fs::set_permissions(
                    &path,
                    fs::Permissions::from_mode(u32::try_from(mode).unwrap()),
                )
                .unwrap();
                set_mtime(
                    &path,
                    entry
                        .get("mtime_ns")
                        .and_then(Value::as_i64)
                        .unwrap_or(FILE_MTIME_NS),
                );
            }
            _ => {
                let target = decode(&entry["target"], root);
                std::os::unix::fs::symlink(target, &path).unwrap();
            }
        }
    }
    let mut dirs = Vec::new();
    collect_dirs(root, &mut dirs);
    for dir in dirs {
        if !explicit.iter().any(|(p, _)| *p == dir) {
            set_mtime(&dir, DIR_MTIME_NS);
        }
    }
    explicit.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
    for (path, ns) in explicit {
        set_mtime(&path, ns);
    }
}

pub fn collect_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            collect_dirs(&path, out);
            out.push(path);
        }
    }
}

pub fn tree_state(root: &Path) -> Value {
    let mut entries: BTreeMap<Vec<u8>, Value> = BTreeMap::new();
    walk_state(root, root, &mut entries);
    Value::Array(entries.into_values().collect())
}

pub fn walk_state(root: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, Value>) {
    for entry in fs::read_dir(dir).unwrap() {
        let full = entry.unwrap().path();
        let rel = full.as_os_str().as_bytes()[root.as_os_str().len() + 1..].to_vec();
        let meta = fs::symlink_metadata(&full).unwrap();
        let mut value = Map::new();
        value.insert("path".into(), encode(OsStr::from_bytes(&rel), root));
        if meta.file_type().is_symlink() {
            value.insert("type".into(), json!("symlink"));
            value.insert(
                "target".into(),
                encode(fs::read_link(&full).unwrap().as_os_str(), root),
            );
        } else if meta.is_dir() {
            value.insert("type".into(), json!("dir"));
            value.insert("mode".into(), json!(meta.mode() & 0o7777));
            walk_state(root, &full, out);
        } else {
            value.insert("type".into(), json!("file"));
            value.insert("mode".into(), json!(meta.mode() & 0o7777));
            let content = fs::read(&full).unwrap();
            let content = match String::from_utf8(content) {
                Ok(text) => json!(text),
                Err(err) => json!({"fs_hex": hex(err.as_bytes())}),
            };
            value.insert("content".into(), content);
            value.insert(
                "mtime_ns".into(),
                json!(i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())),
            );
            value.insert("nlink".into(), json!(meta.nlink()));
        }
        out.insert(rel, Value::Object(value));
    }
}
