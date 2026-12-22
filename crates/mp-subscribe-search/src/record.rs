//! 检查点里识别结果与候选的存取（Python `SearchScan` 的 `identity`、`candidates` 与 `stored_meta`）。
//!
//! Python 保存的是识别对象已赋值的属性，另有以下划线开头的内部状态；Rust 写出全部字段。两边都能读对方写的内容。

use indexmap::IndexMap;
use mp_download::submission::TorrentInfo;
use mp_meta::MetaInfo;
use mp_search::collection::Targets;
use mp_search::result::IdentityRecord;
use mp_subscribe_queue::checkpoint::torrent_snapshot;
use serde_json::{Map, Value, json};

/// 解析种子文件得到的离散集号。
const EXPLICIT_EPISODES: &str = "_explicit_episodes";

/// 一个候选资源及其所在的来源页。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    /// 可保存的公开字段
    pub(crate) torrent: Map<String, Value>,
    /// 来源键
    pub(crate) source: String,
    /// 来源页号，重取临时票据时使用
    pub(crate) page: i64,
}

impl Candidate {
    pub(crate) fn new(torrent: &TorrentInfo, source: &str, page: i64) -> Self {
        Self {
            torrent: torrent_snapshot(torrent),
            source: source.to_owned(),
            page,
        }
    }

    pub(crate) fn encode(&self) -> Value {
        json!({"torrent": self.torrent, "source": self.source, "page": self.page})
    }

    fn decode(value: &Value) -> Option<Self> {
        Some(Self {
            torrent: value.get("torrent")?.as_object()?.clone(),
            source: value.get("source")?.as_str()?.to_owned(),
            page: value.get("page")?.as_i64()?,
        })
    }
}

/// 由保存的属性恢复元数据，不重跑识别词解析；未知属性忽略，缺少的取默认值。
fn stored_meta(value: &Value) -> Option<MetaInfo> {
    let saved = value.as_object()?;
    let mut fields = serde_json::to_value(MetaInfo::default()).ok()?;
    for (name, field) in fields.as_object_mut()? {
        if let Some(value) = saved.get(name) {
            // 年份在 Python 里可能是整数
            *field = match value {
                Value::Number(year) if name == "year" => Value::String(year.to_string()),
                Value::Null if !field.is_null() => continue,
                value => value.clone(),
            };
        }
    }
    let mut meta: MetaInfo = serde_json::from_value(fields).ok()?;
    match saved.get(EXPLICIT_EPISODES) {
        None | Some(Value::Null) => {}
        Some(episodes) => {
            let episodes = episodes.as_array()?.iter().map(Value::as_i64);
            meta.set_explicit_episodes(Some(episodes.collect::<Option<_>>()?));
        }
    }
    Some(meta)
}

fn meta_snapshot(meta: &MetaInfo) -> Value {
    let mut value = serde_json::to_value(meta).unwrap_or_default();
    if let Some(episodes) = meta.explicit_episodes() {
        value[EXPLICIT_EPISODES] = json!(episodes);
    }
    value
}

pub(crate) fn encode_identity(record: &IdentityRecord) -> Value {
    json!({
        "targets": record.targets,
        "source": record.source,
        "meta": meta_snapshot(&record.meta),
        "latest": record.latest,
    })
}

fn decode_identity(value: &Value) -> Option<IdentityRecord> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let targets = match value.get("targets")? {
        Value::Null => None,
        targets => Some(
            targets
                .as_array()?
                .iter()
                .map(text)
                .collect::<Option<Targets>>()?,
        ),
    };
    let latest = value.get("latest").and_then(Value::as_array);
    Some(IdentityRecord {
        targets,
        source: match value.get("source")? {
            Value::Null => None,
            source => Some(text(source)?),
        },
        meta: stored_meta(value.get("meta")?)?,
        latest: latest
            .into_iter()
            .flatten()
            .map(|item| Some((text(item.get(0)?)?, item.get(1)?.as_i64()?)))
            .collect::<Option<_>>()?,
    })
}

/// 逐项转换；任何一项结构不对都视为检查点损坏。
pub(crate) fn decode_all<T>(
    items: &Map<String, Value>,
    what: &str,
    decode: impl Fn(&Value) -> Option<T>,
) -> Result<IndexMap<String, T>, String> {
    items
        .iter()
        .map(|(key, value)| Some((key.clone(), decode(value)?)))
        .collect::<Option<_>>()
        .ok_or_else(|| what.to_owned())
}

pub(crate) fn decode_identities(
    items: &Map<String, Value>,
) -> Result<IndexMap<String, IdentityRecord>, String> {
    decode_all(items, "identity", decode_identity)
}

pub(crate) fn decode_candidates(
    items: &Map<String, Value>,
) -> Result<IndexMap<String, Candidate>, String> {
    decode_all(items, "candidates", Candidate::decode)
}

#[cfg(test)]
mod tests {
    use mp_meta::{MediaType, ParseOptions, parse_metainfo};

    use super::*;

    #[test]
    fn metadata_survives_a_round_trip() {
        let mut meta = parse_metainfo(
            "Show S01E02-E03 2026 1080p WEB-DL",
            Some("第2-3集"),
            None,
            &ParseOptions::default_shared(),
        );
        meta.set_explicit_episodes(Some(vec![2, 3, 5]));
        let restored = stored_meta(&meta_snapshot(&meta)).unwrap();
        assert_eq!(restored.explicit_episodes(), Some(&[2, 3, 5][..]));
        assert_eq!(restored.season_list(), vec![1]);
        assert_eq!(restored.year.as_deref(), Some("2026"));
        assert_eq!(restored.media_type, MediaType::Tv);
    }

    #[test]
    fn python_attributes_are_accepted_and_damage_is_reported() {
        let saved = json!({"_subtitle_flag": true, "type": "电视剧", "begin_season": 1, "begin_episode": 5,
                           "total_episode": 1, "year": 2026, "total_season": null, "title": "剧"});
        let meta = stored_meta(&saved).unwrap();
        assert_eq!(meta.episode_list(), vec![5]);
        assert_eq!(meta.year.as_deref(), Some("2026"));
        for broken in [
            json!([]),
            json!({"begin_season": "一"}),
            json!({"type": "未知类型"}),
            json!({"_explicit_episodes": ["x"]}),
        ] {
            assert!(stored_meta(&broken).is_none(), "{broken}");
        }
    }
}
