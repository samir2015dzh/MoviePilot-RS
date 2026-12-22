//! 只读资源：条目与读取规则对拍 Python，内容不提未开放的能力。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mp_mcp::{catalog, resources};
use ring::digest::{SHA256, digest};
use serde_json::Value;

fn contract() -> Value {
    serde_json::from_str(include_str!("../../../contracts/mcp/resources.json")).expect("契约")
}

fn files(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).expect("目录") {
        let entry = entry.expect("条目");
        let kind = entry.file_type().expect("类型");
        assert!(!kind.is_symlink(), "{}", entry.path().display());
        if kind.is_dir() {
            files(&entry.path(), found);
        } else {
            found.push(entry.path());
        }
    }
}

fn texts() -> Vec<(String, String)> {
    resources::list()
        .iter()
        .map(|item| {
            let uri = item["uri"].as_str().expect("地址");
            let content = resources::read(uri).expect("内容");
            let text = content["text"].as_str().expect("文本").to_owned();
            (uri.trim_start_matches("moviepilot://").to_owned(), text)
        })
        .collect()
}

#[test]
fn listing_and_reading_match_python() {
    let contract = contract();
    assert_eq!(Value::from(resources::list()), contract["resources"]);
    for case in contract["reads"].as_array().expect("用例") {
        let uri = case["uri"].as_str().expect("地址");
        let content = resources::read(uri);
        if case.get("error").is_some() {
            assert_eq!(content, None, "{uri:?}");
            continue;
        }
        let content = content.unwrap_or_else(|| panic!("读不到 {uri:?}"));
        assert_eq!(content["uri"], case["content"]["uri"]);
        assert_eq!(content["mimeType"], case["content"]["mimeType"]);
        let text = content["text"].as_str().expect("文本");
        let sum = digest(&SHA256, text.as_bytes());
        assert_eq!(mp_auth::lax::hex(sum.as_ref()), case["sha256"], "{uri:?}");
    }
}

/// 生成目录里的文件都已编译进程序，且都是上限以内的普通 Markdown。
#[test]
fn every_generated_file_is_compiled_in() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources");
    let mut found = Vec::new();
    files(&root, &mut found);
    let found: BTreeSet<String> = found
        .iter()
        .map(|path| {
            let size = path.metadata().expect("大小").len();
            assert!(size <= 512 * 1024, "{}", path.display());
            let name = path.strip_prefix(&root).expect("前缀");
            name.to_str().expect("名称").replace('\\', "/")
        })
        .collect();
    let served: BTreeSet<String> = texts().into_iter().map(|(name, _)| name).collect();
    assert_eq!(served, found);
    assert!(served.iter().all(|name| {
        Path::new(name)
            .extension()
            .is_some_and(|extension| extension == "md")
            && !name.split('/').any(|part| part.starts_with('.'))
    }));
}

/// 只写开放的操作，且分类文件恰好覆盖全部开放的操作。
#[test]
fn documents_cover_exactly_the_open_operations() {
    let mut documented = BTreeSet::new();
    for (name, text) in texts() {
        for closed in catalog::REMOVED
            .iter()
            .chain(&catalog::HIDDEN_UNTIL_PLUGINS)
        {
            let mentioned = text.match_indices(closed).any(|(at, _)| {
                let rest = &text[at + closed.len()..];
                !rest.starts_with(|next: char| next.is_ascii_alphanumeric() || "._".contains(next))
            });
            assert!(!mentioned, "{name} 提到了没有开放的 {closed}");
        }
        if name.starts_with("skills/moviepilot-api/api/") {
            documented.extend(text.lines().filter_map(|line| {
                let operation = line.strip_prefix("### `")?.strip_suffix('`')?;
                operation.contains('.').then(|| operation.to_owned())
            }));
        }
    }
    let open: BTreeSet<String> = catalog::operations()
        .iter()
        .map(|operation| operation.id.clone())
        .collect();
    assert_eq!(documented, open);
}

/// 不带脚本用法、其他服务商和本机路径；相互引用的资源都读得到。
#[test]
fn documents_do_not_mention_what_is_not_available() {
    for (name, text) in texts() {
        let lower = text.to_lowercase();
        for word in [
            "python",
            ".py",
            "plex",
            "jellyfin",
            "transmission",
            "execute_command",
            "read_skill",
            "ask_user_choice",
            "](../",
            "/home/",
        ] {
            assert!(!lower.contains(word), "{name} 含 {word}");
        }
        for reference in text.split("moviepilot://").skip(1) {
            let path: String = reference
                .chars()
                .take_while(|next| next.is_ascii_alphanumeric() || "/._-".contains(*next))
                .collect();
            if Path::new(&path).extension().is_some() {
                let uri = format!("moviepilot://{path}");
                assert!(resources::read(&uri).is_some(), "{name} 引用了 {uri}");
            }
        }
    }
}
