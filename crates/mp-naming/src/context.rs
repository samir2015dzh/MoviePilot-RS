//! 模板上下文（Python `app/application/messaging/message.py` 的 `TemplateContextBuilder` 与
//! `TransHandler.get_naming_dict`）。
//!
//! 上下文分两部分：可序列化的变量（[`NamingContext::values`]，`None` 值已剔除）与原始对象引用
//! （`__meta__`、`__mediainfo__`、`__episodes_info__`）。原始对象只在渲染时展开成模板值：
//! 元数据为字段加派生属性（`season_episode`、`name` 等），媒体信息为全部字段加 `title_year`、
//! `detail_link`，集信息为 TMDB 集详情列表。
//!
//! 种子（`torrentinfo`）与整理结果（`transferinfo`）两类来源属于通知模板，由 `mp-message` 的模板渲染补齐。

use minijinja::value::Value as TemplateValue;
use mp_media::text::{py_str, truthy};
use mp_meta::{MediaType, MetaInfo, MetaKind};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

use crate::category::CategoryResolver;
use crate::jinja;

/// 一次渲染使用的模板上下文。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NamingContext {
    /// 模板变量（不含原始对象，`None` 值已剔除）。
    pub values: Map<String, Value>,
    /// `__meta__`：文件元数据。
    pub meta: Option<MetaInfo>,
    /// `__mediainfo__`：识别到的媒体信息。
    pub media: Option<MediaInfo>,
    /// `__episodes_info__`：当前季全部集详情（TMDB 集 JSON）。
    pub episodes: Option<Vec<Value>>,
}

impl NamingContext {
    /// 只含变量的上下文（插件构造或测试用）。
    #[must_use]
    pub fn from_values(values: Map<String, Value>) -> Self {
        Self {
            values,
            ..Self::default()
        }
    }

    /// 变量加原始对象类型标记（与 Python 契约 `_plain_context` 相同的形式）。
    #[must_use]
    pub fn plain(&self) -> Map<String, Value> {
        let mut out = self.values.clone();
        if let Some(meta) = &self.meta {
            let name = match meta.kind {
                MetaKind::Video => "MetaVideo",
                MetaKind::Anime => "MetaAnime",
            };
            out.insert("__meta__".into(), json!({"__object__": name}));
        }
        if self.media.is_some() {
            out.insert("__mediainfo__".into(), json!({"__object__": "MediaInfo"}));
        }
        if let Some(episodes) = &self.episodes {
            out.insert(
                "__episodes_info__".into(),
                json!({"__object__": "list", "len": episodes.len()}),
            );
        }
        out
    }

    /// 渲染用的模板值。
    #[must_use]
    pub fn template_value(&self) -> TemplateValue {
        let mut map = self.values.clone();
        if let Some(meta) = &self.meta {
            map.insert("__meta__".into(), meta_object(meta));
        }
        if let Some(media) = &self.media {
            let mut fields = media.fields().clone();
            fields.insert("title_year".into(), media.title_year());
            fields.insert("detail_link".into(), Value::String(media.detail_link()));
            map.insert("__mediainfo__".into(), Value::Object(fields));
        }
        if let Some(episodes) = &self.episodes {
            map.insert("__episodes_info__".into(), Value::Array(episodes.clone()));
        }
        jinja::json_value(&Value::Object(map))
    }
}

/// 元数据原始对象：序列化字段加派生属性。
fn meta_object(meta: &MetaInfo) -> Value {
    let mut out = match serde_json::to_value(meta) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    if let Ok(Value::Object(derived)) = serde_json::to_value(meta.derived()) {
        out.extend(derived);
    }
    Value::Object(out)
}

/// 把文件名非法字符 `\/:*?"<>|` 换成全角字符（空值原样返回）。
#[must_use]
pub fn convert_invalid_characters(text: &str) -> String {
    text.chars()
        .map(|c| {
            if r#"\/:*?"<>|"#.contains(c) {
                char::from_u32(c as u32 + 0xFEE0).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

fn converted(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(text)) if !text.is_empty() => {
            Value::String(convert_invalid_characters(text))
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

fn opt_str(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |s| Value::String(s.clone()))
}

fn opt_int(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::from)
}

/// `Python truthy(value) or fallback`。
fn or(value: Value, fallback: Value) -> Value {
    if truthy(Some(&value)) {
        value
    } else {
        fallback
    }
}

fn field(media: &MediaInfo, name: &str) -> Value {
    media.get(name).cloned().unwrap_or(Value::Null)
}

/// 元数据部分（`_add_episode_details`）。
fn add_episode_details(
    context: &mut Map<String, Value>,
    meta: &MetaInfo,
    episodes: Option<&[Value]>,
) {
    let mut episode_title = Value::Null;
    let mut episode_date = Value::Null;
    let episodes = episodes.unwrap_or_default();
    if let Some(begin) = meta.begin_episode.filter(|n| *n != 0)
        && !episodes.is_empty()
        && let Some(episode) = episodes
            .iter()
            .find(|e| e["episode_number"].as_i64() == Some(begin))
    {
        let name = episode["name"].as_str().unwrap_or_default();
        episode_title = Value::String(convert_invalid_characters(name));
        episode_date = or(episode["air_date"].clone(), Value::Null);
    }
    let name = meta.name();
    let year = meta.year.clone().filter(|y| !y.is_empty());
    let title_year = match &year {
        Some(year) => or(
            context.get("title_year").cloned().unwrap_or(Value::Null),
            Value::String(format!("{name} ({year})")),
        ),
        None => Value::String(name.clone()),
    };
    let entries = [
        ("original_name", Value::String(meta.title.clone())),
        ("name", Value::String(name)),
        ("en_name", opt_str(meta.en_name.as_ref())),
        ("year", opt_str(meta.year.as_ref())),
        ("title_year", title_year),
        ("season", Value::String(meta.season_seq())),
        ("season_fmt", Value::String(meta.season())),
        ("episode", Value::String(meta.episode_seqs())),
        ("total_episodes", Value::from(episodes.len())),
        (
            "season_episode",
            Value::String(format!("{}{}", meta.season(), meta.episode())),
        ),
        ("part", opt_str(meta.part.as_ref())),
        ("customization", opt_str(meta.customization.as_ref())),
        ("variant", opt_str(meta.content_variant.as_ref())),
        ("fps", opt_int(meta.fps)),
        ("resourceType", opt_str(meta.resource_type.as_ref())),
        ("effect", opt_str(meta.resource_effect.as_ref())),
        ("edition", Value::String(meta.edition())),
        ("videoFormat", opt_str(meta.resource_pix.as_ref())),
        ("resource_term", Value::String(meta.resource_term())),
        ("releaseGroup", opt_str(meta.resource_team.as_ref())),
        ("videoCodec", opt_str(meta.video_encode.as_ref())),
        ("videoBit", opt_str(meta.video_bit.as_ref())),
        ("audioCodec", opt_str(meta.audio_encode.as_ref())),
        ("webSource", opt_str(meta.web_source.as_ref())),
        ("episode_title", episode_title),
        ("episode_date", episode_date),
    ];
    for (key, value) in entries {
        context.insert(key.into(), value);
    }
}

/// 媒体信息部分（`_add_media_info`）。
fn add_media_info(context: &mut Map<String, Value>, media: &MediaInfo) {
    let get = |key: &str| context.get(key).cloned().unwrap_or(Value::Null);
    let media_season = field(media, "season");
    let season_fmt = media_season
        .as_i64()
        .map_or(Value::Null, |s| Value::String(format!("S{s:02}")));
    let meta_season = get("season");
    let season_years = field(media, "season_years");
    let season_year = if truthy(Some(&season_years)) && truthy(Some(&meta_season)) {
        py_str(&meta_season)
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|season| season_years.get(season.to_string()).cloned())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let image = |key: &str| match media.get(key) {
        Some(Value::String(path)) if !path.is_empty() => {
            Value::String(path.replace("original", "w500"))
        }
        _ => Value::String(String::new()),
    };
    let actors: Vec<String> = media
        .get("actors")
        .and_then(Value::as_array)
        .map(|actors| {
            actors
                .iter()
                .take(5)
                .map(|actor| py_str(&actor["name"]))
                .collect()
        })
        .unwrap_or_default();
    let media_id = match media.get("media_id") {
        None | Some(Value::Null) => Value::Null,
        Some(value) => Value::String(py_str(value)),
    };
    let entries = [
        ("title", converted(media.get("title"))),
        ("en_title", converted(media.get("en_title"))),
        ("original_title", converted(media.get("original_title"))),
        ("season", or(get("season"), media_season)),
        ("season_fmt", or(get("season_fmt"), season_fmt)),
        ("year", or(field(media, "year"), get("year"))),
        ("title_year", or(media.title_year(), get("title_year"))),
        (
            "type",
            Value::String(media.media_type().map_or("", MediaType::as_str).to_owned()),
        ),
        ("category", field(media, "category")),
        ("vote_average", field(media, "vote_average")),
        ("poster", image("poster_path")),
        ("backdrop", image("backdrop_path")),
        ("season_year", season_year),
        ("actors", Value::String(actors.join("、 "))),
        ("overview", field(media, "overview")),
        ("tmdbid", field(media, "tmdb_id")),
        ("imdbid", field(media, "imdb_id")),
        ("doubanid", field(media, "douban_id")),
        ("bangumiid", field(media, "bangumi_id")),
        ("anilistid", field(media, "anilist_id")),
        ("media_source", field(media, "media_source")),
        ("media_id", media_id),
    ];
    for (key, value) in entries {
        context.insert(key.into(), value);
    }
}

/// `TemplateContextBuilder.build`：依次写入元数据、媒体信息、扩展名、额外变量与实例名，剔除 `None` 值，
/// 并附上原始对象。
#[must_use]
pub fn build_context(
    meta: Option<&MetaInfo>,
    media: Option<&MediaInfo>,
    file_extension: Option<&str>,
    episodes: Option<&[Value]>,
    kwargs: &Map<String, Value>,
    instance_name: &str,
) -> NamingContext {
    let mut values = Map::new();
    if let Some(meta) = meta {
        add_episode_details(&mut values, meta, episodes);
    }
    if let Some(media) = media {
        add_media_info(&mut values, media);
    }
    if let Some(ext) = file_extension.filter(|e| !e.is_empty()) {
        values.insert("fileExt".into(), Value::String(ext.to_owned()));
    }
    for (key, value) in kwargs {
        values.insert(key.clone(), value.clone());
    }
    values.insert(
        "instance_name".into(),
        Value::String(instance_name.to_owned()),
    );
    values.retain(|_, value| !value.is_null());
    NamingContext {
        values,
        meta: meta.cloned(),
        media: media.cloned(),
        episodes: episodes.map(<[Value]>::to_vec),
    }
}

/// `TransHandler.get_naming_dict`：构造命名上下文并写入安全分类路径（`/` 连接），去掉通用
/// `media_source`/`media_id`；媒体分类路径无效时报错（Python `ValueError`）。
pub fn naming_dict(
    meta: &MetaInfo,
    media: &MediaInfo,
    file_ext: Option<&str>,
    episodes: Option<&[Value]>,
    resolver: &CategoryResolver,
    instance_name: &str,
) -> Result<NamingContext, String> {
    let mut context = build_context(
        Some(meta),
        Some(media),
        file_ext,
        episodes,
        &Map::new(),
        instance_name,
    );
    let resolution = resolver.resolve_media(Some(media));
    if resolution.state == "invalid_path" {
        return Err(resolution
            .message
            .unwrap_or_else(|| "媒体分类目录路径无效".into()));
    }
    context
        .values
        .insert("category".into(), Value::String(resolution.path.join("/")));
    context.values.remove("media_source");
    context.values.remove("media_id");
    Ok(context)
}
