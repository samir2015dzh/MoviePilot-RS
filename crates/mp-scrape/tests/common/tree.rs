//! 刮削契约的目录树：建树、采集与比较前的归一，供本 crate 与 mp-api 的契约回放共用。

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// 按契约的 `tree` 建目录与文件（同导出脚本的 `_build_tree`）。
pub fn build_tree(root: &Path, tree: &Map<String, Value>) {
    for (rel, content) in tree {
        let path = root.join(rel);
        match content {
            Value::Null => std::fs::create_dir_all(&path).unwrap(),
            Value::String(text) => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, text).unwrap();
            }
            other => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let bytes = STANDARD.decode(other["base64"].as_str().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
        }
    }
}

/// 场景结束时的目录树（同导出脚本的 `_tree`）。
pub fn tree(root: &Path) -> Vec<Value> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            out.push(path.clone());
            if path.is_dir() {
                walk(&path, out);
            }
        }
    }
    let mut paths = Vec::new();
    walk(root, &mut paths);
    let mut entries: Vec<(String, PathBuf)> = paths
        .into_iter()
        .map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            (rel, path)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .map(|(rel, path)| {
            if path.is_dir() {
                return json!({"path": rel, "type": "dir"});
            }
            let content = std::fs::read(&path).unwrap();
            let mut entry = json!({
                "path": rel,
                "type": "file",
                "size": content.len(),
                "sha256": hex(&Sha256::digest(&content)),
            });
            match path.extension().and_then(|e| e.to_str()) {
                Some("nfo") => {
                    entry["text"] = Value::String(String::from_utf8(content).unwrap());
                }
                Some("png") => entry["png"] = png_info(&content),
                _ => {}
            }
            entry
        })
        .collect()
}

/// PNG 的模式、尺寸与像素摘要（Pillow `tobytes()` 的 SHA-256）；不是 PNG 时为 `null`。
fn png_info(content: &[u8]) -> Value {
    let decoder = png::Decoder::new(std::io::Cursor::new(content));
    let Ok(mut reader) = decoder.read_info() else {
        return Value::Null;
    };
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let Ok(frame) = reader.next_frame(&mut buf) else {
        return Value::Null;
    };
    let mode = match (frame.color_type, frame.bit_depth) {
        (png::ColorType::Rgb, png::BitDepth::Eight) => "RGB",
        (png::ColorType::Rgba, png::BitDepth::Eight) => "RGBA",
        other => panic!("测试未覆盖的 PNG 类型 {other:?}"),
    };
    json!({
        "mode": mode,
        "size": [frame.width, frame.height],
        "pixels_sha256": hex(&Sha256::digest(&buf[..frame.buffer_size()])),
    })
}

/// WebP 转出的 PNG：压缩字节不比较，只比较 PNG 信息。
pub fn normalize_tree(expected: &[Value], actual: &mut [Value], materials: &HashSet<String>) {
    for (want, got) in expected.iter().zip(actual.iter_mut()) {
        let converted = want.get("png").is_some_and(|png| !png.is_null())
            && !materials.contains(want["sha256"].as_str().unwrap_or_default());
        if converted && want["path"] == got["path"] {
            got["size"] = want["size"].clone();
            got["sha256"] = want["sha256"].clone();
        }
    }
}

/// 契约里的图片素材（名称 → 字节）。
pub fn images(document: &Value) -> HashMap<String, Vec<u8>> {
    let images = document["images"].as_object().unwrap();
    images
        .iter()
        .map(|(name, data)| {
            let content = STANDARD.decode(data.as_str().unwrap()).unwrap();
            (name.clone(), content)
        })
        .collect()
}
