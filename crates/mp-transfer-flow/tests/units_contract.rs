//! 单元契约回放（`contracts/transfer_workflow/units.json`）：集数定位模板、回收站/隐藏路径、整理屏蔽词与
//! 文件名主干判定与 Python 版逐值一致。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use common::{assert_json_eq, contract};
use mp_meta::{ParseOptions, parse_metainfo};
use mp_storage::FileItem;
use mp_transfer_flow::files::{
    exclude_words, file_stem, is_blocked_by_exclude_words, is_recycle_or_hidden,
    subtitle_media_stem,
};
use mp_transfer_flow::format::FormatParser;
use serde_json::{Value, json};

fn opt(value: &Value) -> Option<&str> {
    value.as_str()
}

#[test]
fn format_parser_matches_python() {
    let doc = contract("units.json");
    let options = ParseOptions::default();
    for case in doc["formats"].as_array().unwrap() {
        let parser = FormatParser::new(
            case["format"].as_str().unwrap(),
            opt(&case["detail"]),
            opt(&case["part"]),
            opt(&case["offset"]),
        );
        let parser = match parser {
            Ok(parser) => parser,
            Err(error) => panic!("{case} 构造失败：{error:?}"),
        };
        for expected in case["results"].as_array().unwrap() {
            let file = expected["file"].as_str().unwrap();
            let matched = parser
                .matches(file)
                .map_or_else(|e| json!({"error": "error", "message": e.0}), Value::Bool);
            let meta = parse_metainfo(file, None, None, &options);
            let split = parser.split_episode(file, &meta).map_or_else(
                |e| json!({"error": "error", "message": e.0}),
                |(start, end, part)| json!([start, end, part]),
            );
            let actual = json!({"file": file, "match": matched, "split": split});
            assert_json_eq(
                &actual,
                expected,
                &format!("模板 {} / {file}", case["format"]),
            );
        }
    }
}

#[test]
fn path_rules_match_python() {
    let doc = contract("units.json");
    let words = exclude_words(&doc["exclude_words"]);
    for expected in doc["paths"].as_array().unwrap() {
        let path = expected["path"].as_str().unwrap();
        let actual = json!({
            "path": path,
            "recycle_or_hidden": is_recycle_or_hidden(path),
            "excluded": is_blocked_by_exclude_words(path, &words),
        });
        assert_json_eq(&actual, expected, path);
    }
}

#[test]
fn stems_match_python() {
    let doc = contract("units.json");
    for expected in doc["stems"].as_array().unwrap() {
        let name = expected["name"].as_str().unwrap();
        let path = std::path::Path::new(name);
        let item = FileItem {
            storage: Some("local".into()),
            kind: Some("file".into()),
            path: Some(format!("/downloads/{name}").into()),
            name: Some(name.into()),
            basename: path.file_stem().map(Into::into),
            extension: path.extension().map(Into::into),
            ..FileItem::default()
        };
        let actual = json!({
            "name": name,
            "file_stem": file_stem(&item),
            "subtitle_media_stem": subtitle_media_stem(&item),
        });
        assert_json_eq(&actual, expected, name);
    }
}
