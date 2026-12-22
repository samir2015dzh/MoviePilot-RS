//! 只读资源（Python `app/agent/resources.py`）：领域 Skill 与公开文档，编译在程序里，不读服务器文件。
//!
//! 内容由 `scripts/export_mcp_resources.py` 从 Python 仓生成，删改逐条列在
//! `scripts/mcp_cases/resource_edits.py`。读取只在 [`FILES`] 里按名称查找，路径穿越、符号链接、
//! 隐藏文件和其他服务器文件都够不到。

use serde_json::{Value, json};

const SCHEME: &str = "moviepilot://";

macro_rules! files {
    ($($path:literal),+ $(,)?) => {
        /// 全部资源（相对路径与内容），按列出的顺序。
        const FILES: &[(&str, &str)] = &[
            $(($path, include_str!(concat!("../resources/", $path)))),+
        ];
    };
}

files![
    "skills/command-dispatch/SKILL.md",
    "skills/database-operation/SKILL.md",
    "skills/downloader-operation/SKILL.md",
    "skills/generate-identifiers/SKILL.md",
    "skills/mediaserver-operation/SKILL.md",
    "skills/moviepilot-api/SKILL.md",
    "skills/moviepilot-api/api/config.md",
    "skills/moviepilot-api/api/dashboard.md",
    "skills/moviepilot-api/api/database.md",
    "skills/moviepilot-api/api/download.md",
    "skills/moviepilot-api/api/filter.md",
    "skills/moviepilot-api/api/library.md",
    "skills/moviepilot-api/api/media.md",
    "skills/moviepilot-api/api/plugin.md",
    "skills/moviepilot-api/api/scheduler.md",
    "skills/moviepilot-api/api/search.md",
    "skills/moviepilot-api/api/site.md",
    "skills/moviepilot-api/api/slash.md",
    "skills/moviepilot-api/api/storage.md",
    "skills/moviepilot-api/api/subscription.md",
    "skills/moviepilot-api/api/system.md",
    "skills/moviepilot-api/api/torrent.md",
    "skills/moviepilot-api/api/transfer.md",
    "skills/organize-files/SKILL.md",
    "skills/transfer-failed-retry/SKILL.md",
    "docs/channel-authorization.md",
    "docs/external-agent-guide.md",
    "docs/mcp-api.md",
    "docs/media-server-query.md",
    "docs/subscribe-lifecycle.md",
    "docs/subscription-refresh.md",
];

fn description(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["docs", name] => format!("MoviePilot 文档：{}", name.trim_end_matches(".md")),
        [_, skill, "SKILL.md"] => {
            format!("领域 Skill「{skill}」的使用说明，调用相关工具前先读取")
        }
        [_, skill, ..] => format!("领域 Skill「{skill}」的附属文件"),
        _ => String::new(),
    }
}

/// `resources/list` 的条目。
#[must_use]
pub fn list() -> Vec<Value> {
    FILES
        .iter()
        .map(|(path, text)| {
            json!({
                "uri": format!("{SCHEME}{path}"),
                "name": path,
                "description": description(path),
                "mimeType": "text/markdown",
                "size": text.len(),
            })
        })
        .collect()
}

/// 按 URI 读取一个资源；地址不在清单里时返回空。
///
/// 与 Python 一样折叠重复的 `/` 和单独的 `.`，绝对路径与 `..` 直接拒绝，不解码 `%` 转义。
#[must_use]
pub fn read(uri: &str) -> Option<Value> {
    let relative = uri.strip_prefix(SCHEME)?;
    if relative.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.contains(&"..") {
        return None;
    }
    let path = parts.join("/");
    let (_, text) = FILES.iter().find(|(name, _)| *name == path)?;
    Some(json!({"uri": uri, "mimeType": "text/markdown", "text": text}))
}
