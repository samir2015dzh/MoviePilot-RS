//! 任务字段的读取。

use mp_config::py_strip;
use mp_downloader::pyfmt::{py_str, truthy};
use serde_json::Value;

/// 任务的一个文本字段，缺失或为空时是空串。
pub(crate) fn text(torrent: &Value, key: &str) -> String {
    torrent
        .get(key)
        .filter(|value| truthy(value))
        .map(py_str)
        .unwrap_or_default()
}

/// 以逗号分隔的标签，去掉空白与空项。
pub(crate) fn split_tags(tags: &str) -> Vec<String> {
    tags.split(',')
        .map(py_strip)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 任务上的标签。
pub(crate) fn tags_of(torrent: &Value) -> Vec<String> {
    split_tags(&text(torrent, "tags"))
}

/// 任务是否已有某个标签。标签里有逗号时，qBittorrent 会拆成几个，要逐个比较。
pub(crate) fn has_tag(existing: &[String], tag: &str) -> bool {
    split_tags(tag).iter().all(|part| existing.contains(part))
}

/// 任务哈希。空文本会让查询返回全部任务，`all` 会删除全部任务，只接受真正的哈希。
pub(crate) fn hash_of(torrent: &Value) -> Option<String> {
    let hash = text(torrent, "hash");
    let valid = matches!(hash.len(), 40 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    valid.then_some(hash)
}

/// 已完成（qbittorrentapi `is_complete`）。
pub(crate) fn is_complete(state: &str) -> bool {
    matches!(
        state,
        "uploading"
            | "stalledUP"
            | "checkingUP"
            | "pausedUP"
            | "stoppedUP"
            | "queuedUP"
            | "forcedUP"
    )
}

/// 已完成而且停着。
pub(crate) fn is_paused_complete(state: &str) -> bool {
    matches!(state, "pausedUP" | "stoppedUP")
}
