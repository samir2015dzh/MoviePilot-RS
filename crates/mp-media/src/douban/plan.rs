//! 豆瓣模块的纯决策与投影规则（Python `DoubanModule` 的静态方法与计划对象）。
//!
//! 所有函数都不发请求；需要原地修改响应的函数接收 `&mut Value`，由调用方决定修改的是缓存里的
//! 共享对象（与 Python 一致）还是副本。

use mp_meta::{MediaSource, MediaType, MetaInfo, ParseOptions, parse_metainfo};
use serde_json::Value;

use super::error::DoubanError;
use crate::text::{Record, py_repr, py_str, truthy};
use crate::tmdb::MatchMeta;
use crate::zh::ChineseConverter;

/// `MediaPerson` 的字段（定义顺序，即 `model_dump` 的输出顺序）。
pub const MEDIA_PERSON_FIELDS: [&str; 25] = [
    "source",
    "id",
    "type",
    "name",
    "character",
    "images",
    "profile_path",
    "gender",
    "original_name",
    "credit_id",
    "also_known_as",
    "birthday",
    "deathday",
    "imdb_id",
    "known_for_department",
    "place_of_birth",
    "popularity",
    "biography",
    "roles",
    "title",
    "url",
    "avatar",
    "latin_name",
    "career",
    "relation",
];

/// `MediaImageSet` 的字段（定义顺序）。
pub const IMAGE_SET_FIELDS: [&str; 6] = ["large", "common", "medium", "normal", "small", "grid"];

fn image_set(map: &Record) -> Value {
    let mut out = Record::new();
    for field in IMAGE_SET_FIELDS {
        if let Some(value) = map.get(field) {
            out.insert(field.to_owned(), value.clone());
        }
    }
    Value::Object(out)
}

/// `MediaPerson(**fields).model_dump(exclude_unset=True)`：只保留模型字段并按定义顺序输出，
/// 后传入的同名字段覆盖先传入的；`images` 与对象形式的 `avatar` 转成图片尺寸集合（同样只保留
/// 显式给出的尺寸）。
#[must_use]
pub fn media_person<'a>(fields: impl IntoIterator<Item = (&'a str, Value)>) -> Record {
    let mut given = Record::new();
    for (name, value) in fields {
        if MEDIA_PERSON_FIELDS.contains(&name) {
            given.insert(name.to_owned(), value);
        }
    }
    let mut out = Record::new();
    for field in MEDIA_PERSON_FIELDS {
        let Some(value) = given.remove(field) else {
            continue;
        };
        let value = match (field, value) {
            ("images" | "avatar", Value::Object(map)) => image_set(&map),
            (_, other) => other,
        };
        out.insert(field.to_owned(), value);
    }
    out
}

/// `MetaBase.name`：中文名全是中文时取中文名，否则英文名，再否则中文名。
#[must_use]
pub fn meta_name(meta: &MatchMeta) -> String {
    let mut info = MetaInfo::default();
    info.cn_name.clone_from(&meta.cn_name);
    info.en_name.clone_from(&meta.en_name);
    info.name()
}

/// 搜索计划（`_DoubanSearchPlan`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPlan {
    /// 本次来源选择是否允许豆瓣响应
    pub enabled: bool,
    /// 去掉首尾空白后的查询文本；未启用或输入为空时为 `None`
    pub query: Option<String>,
}

/// `is_media_source_enabled(media_source, Douban)`：请求级来源非空时只看是否包含豆瓣；否则按
/// `SEARCH_SOURCE`（逗号分隔，忽略大小写与首尾空白）判断；两者都为空时启用。
#[must_use]
pub fn is_douban_enabled(media_source: Option<&[MediaSource]>, search_source: &str) -> bool {
    if let Some(selected) = media_source.filter(|selected| !selected.is_empty()) {
        return selected.contains(&MediaSource::Douban);
    }
    if search_source.is_empty() {
        return true;
    }
    search_source
        .split(',')
        .any(|item| MediaSource::normalize(item) == Some(MediaSource::Douban))
}

/// `_search_plan`。
#[must_use]
pub fn search_plan(
    query: Option<&str>,
    media_source: Option<&[MediaSource]>,
    search_source: &str,
) -> SearchPlan {
    let enabled = is_douban_enabled(media_source, search_source);
    let query = query
        .filter(|query| enabled && !query.is_empty())
        .map(|query| crate::text::py_strip(query).to_owned());
    SearchPlan { enabled, query }
}

/// `_prepare_search_names`：`[中文名, 中文名的简体形式, 英文名]` 去空、按顺序去重。
#[must_use]
pub fn prepare_search_names(meta: &MatchMeta, converter: &dyn ChineseConverter) -> Vec<String> {
    let cn_name = meta.cn_name.as_deref().filter(|name| !name.is_empty());
    let candidates = [
        cn_name.map(str::to_owned),
        cn_name.map(|name| converter.to_hans(name)),
        meta.en_name.clone(),
    ];
    let mut out: Vec<String> = Vec::new();
    for name in candidates.into_iter().flatten() {
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `_douban_detail_order`：电视剧只查电视剧，电影只查电影，其他（含未知、系列）先电影后电视剧。
#[must_use]
pub fn detail_order(mtype: Option<MediaType>) -> Vec<MediaType> {
    match mtype {
        Some(MediaType::Tv) => vec![MediaType::Tv],
        Some(MediaType::Movie) => vec![MediaType::Movie],
        _ => vec![MediaType::Movie, MediaType::Tv],
    }
}

/// 详情响应分类（`_classify_douban_detail`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailState {
    /// 无响应或空响应
    Missing,
    /// `msg` 含 `subject_ip_rate_limit`
    RateLimited,
    /// 有效详情
    Matched,
}

impl DetailState {
    /// Python 的分类字符串。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::RateLimited => "rate_limited",
            Self::Matched => "matched",
        }
    }
}

/// `_classify_douban_detail`。非对象的非空响应（Python 会在 `.get` 上抛 `AttributeError`）按缺失处理；
/// `msg` 不是字符串时视为不含限流标记。
#[must_use]
pub fn classify_detail(info: Option<&Value>) -> DetailState {
    let Some(Value::Object(map)) = info.filter(|info| truthy(Some(info))) else {
        return DetailState::Missing;
    };
    match map.get("msg").and_then(Value::as_str) {
        Some(msg) if msg.contains("subject_ip_rate_limit") => DetailState::RateLimited,
        _ => DetailState::Matched,
    }
}

/// IP 限流异常（`_accept_douban_detail`）。
#[must_use]
pub fn ip_rate_limit_error(info: &Value) -> DoubanError {
    let message = format!("触发豆瓣IP速率限制，错误信息：{} ...", py_repr(info));
    tracing::warn!("{message}");
    DoubanError::RateLimited(message)
}

/// `_merge_douban_celebrities`：演职员响应非空时用其 `directors`、`actors` 覆盖详情的同名字段
/// （缺失写 `null`）。
pub fn merge_celebrities(info: &mut Value, celebrities: Option<&Value>) {
    let (Value::Object(target), Some(Value::Object(source))) = (info, celebrities) else {
        return;
    };
    if source.is_empty() {
        return;
    }
    for key in ["directors", "actors"] {
        target.insert(
            key.to_owned(),
            source.get(key).cloned().unwrap_or(Value::Null),
        );
    }
}

fn is_py_digit(text: &str) -> bool {
    !text.is_empty() && text.chars().all(char::is_numeric)
}

fn first_digit_run(text: &str) -> Option<String> {
    let start = text.find(char::is_numeric)?;
    let run: String = text[start..]
        .chars()
        .take_while(|c| c.is_numeric())
        .collect();
    Some(run)
}

/// `_process_imdbid_result`：`id` 非空时返回结果；`id` 不全是数字则取第一段数字写回 `id`，
/// 没有数字时返回 `None`。
pub fn process_imdbid(result: Option<&mut Value>) -> Option<Value> {
    let result = result.filter(|result| truthy(Some(result)))?;
    let Value::Object(map) = result else {
        return None;
    };
    let id = map.get("id").filter(|id| truthy(Some(id)))?;
    let text = py_str(id);
    if !is_py_digit(&text) {
        let digits = first_digit_run(&text)?;
        map.insert("id".to_owned(), Value::String(digits));
    }
    tracing::info!(
        "查询到豆瓣信息：{}",
        map.get("title").map(py_str).unwrap_or_default()
    );
    Some(Value::Object(map.clone()))
}

/// `_process_search_results`：在搜索结果里按名称、季与年份挑出条目。
///
/// # Errors
///
/// 结果的某个值等于 `search_access_rate_limit` 时返回 [`DoubanError::RateLimited`]。
pub fn process_search(
    result: Option<&Value>,
    name: &str,
    mtype: Option<MediaType>,
    year: Option<&str>,
    season: Option<i64>,
    options: &ParseOptions,
) -> Result<Record, DoubanError> {
    let Some(Value::Object(result)) = result.filter(|result| truthy(Some(result))) else {
        tracing::warn!("未找到 {name} 的豆瓣信息");
        return Ok(Record::new());
    };
    if result
        .values()
        .any(|value| value.as_str() == Some("search_access_rate_limit"))
    {
        let message = format!(
            "触发豆瓣API速率限制，错误信息：{} ...",
            py_repr(&Value::Object(result.clone()))
        );
        tracing::warn!("{message}");
        return Err(DoubanError::RateLimited(message));
    }
    let Some(Value::Array(items)) = result.get("items").filter(|items| truthy(Some(items))) else {
        tracing::warn!("未找到 {name} 的豆瓣信息");
        return Ok(Record::new());
    };
    let mut season = season;
    for item in items {
        let Value::Object(item) = item else {
            continue;
        };
        let type_name = item.get("type_name").and_then(Value::as_str);
        let Some(type_name) = type_name.filter(|t| *t == "电视剧" || *t == "电影") else {
            continue;
        };
        if let Some(mtype) = mtype {
            if mtype.as_str() != type_name {
                continue;
            }
            if mtype == MediaType::Tv && season.is_none() {
                season = Some(1);
            }
        }
        let Some(Value::Object(target)) = item.get("target") else {
            continue;
        };
        let Some(title) = target
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let mut meta = parse_metainfo(title, None, None, options);
        if type_name == "电视剧" {
            meta.media_type = MediaType::Tv;
            meta.begin_season = Some(meta.begin_season.unwrap_or(1));
        }
        let season_ok =
            (season.is_none() && meta.begin_season.is_none()) || meta.begin_season == season;
        let year_ok = year.is_none_or(str::is_empty)
            || target.get("year") == year.map(|y| Value::String(y.to_owned())).as_ref();
        if meta.name() == name && season_ok && year_ok {
            tracing::info!(
                "{name} 匹配到豆瓣信息：{} {}",
                target.get("id").map(py_str).unwrap_or_default(),
                title
            );
            return Ok(target.clone());
        }
    }
    Ok(Record::new())
}

/// 搜索媒体结果（`MediaInfo(douban_info=target)` 之前的原始条目）。
///
/// `MediaInfo` 的组装属于 #36：Python 在投影出的类型是电视剧时把标题改为
/// `"{title}{season_suffix}"` 并设置 `season`；这里只给出 meta 的季号与后缀，由组装方按投影类型应用。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchMedia {
    /// 豆瓣原始条目（`douban_info`）
    pub info: Record,
    /// 搜索词中的季号（`meta.begin_season`）
    pub season: Option<i64>,
    /// 标题后缀，如 ` 第二季`（`cn2an.an2cn(season, "low")`）
    pub season_suffix: Option<String>,
}

/// `_build_search_medias_result`：按类型、类型名与“标题包含名称”过滤搜索条目。
///
/// 条目缺 `target` 或标题不是字符串时 Python 会抛 `AttributeError`/`TypeError`，这里跳过该条目。
#[must_use]
pub fn build_search_medias(meta: &MatchMeta, items: Option<&Value>) -> Vec<SearchMedia> {
    let Some(Value::Array(items)) = items else {
        return Vec::new();
    };
    let name = meta_name(meta);
    let mut out = Vec::new();
    for item in items {
        let Value::Object(item) = item else {
            continue;
        };
        let type_name = item.get("type_name").and_then(Value::as_str);
        if meta.media_type != MediaType::Unknown && Some(meta.media_type.as_str()) != type_name {
            continue;
        }
        if !matches!(type_name, Some("电视剧" | "电影")) {
            continue;
        }
        let Some(Value::Object(target)) = item.get("target") else {
            continue;
        };
        let Some(title) = target.get("title").and_then(Value::as_str) else {
            continue;
        };
        if !title.contains(name.as_str()) {
            continue;
        }
        out.push(SearchMedia {
            info: target.clone(),
            season: None,
            season_suffix: None,
        });
    }
    if let Some(season) = meta.begin_season.filter(|_| !out.is_empty()) {
        let suffix = format!(" 第{}季", mp_meta::cn2an::i64_to_cn_number(season));
        for media in &mut out {
            media.season = Some(season);
            media.season_suffix = Some(suffix.clone());
        }
    }
    out
}

fn as_object(value: Option<&Value>) -> Option<&Record> {
    value.and_then(Value::as_object)
}

/// `_project_person_search`：标题包含查询词的人物，投影为 `MediaPerson`。
#[must_use]
pub fn project_person_search(name: &str, result: Option<&Value>) -> Vec<Record> {
    let Some(Value::Array(items)) = as_object(result).and_then(|result| result.get("items")) else {
        return Vec::new();
    };
    let mut persons = Vec::new();
    for item in items {
        let Value::Object(item) = item else {
            continue;
        };
        let empty = Record::new();
        let target = as_object(item.get("target")).unwrap_or(&empty);
        let title = target
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("");
        if !title.contains(name) {
            continue;
        }
        let mut images = Record::new();
        if let Some(cover) = as_object(target.get("cover")) {
            for (size, image) in cover {
                let url = match image {
                    Value::Object(image) => image.get("url").cloned().unwrap_or(Value::Null),
                    other => other.clone(),
                };
                images.insert(size.clone(), url);
            }
        }
        let avatar = as_object(target.get("cover_img"))
            .and_then(|cover| cover.get("url"))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .unwrap_or("")
            .replace("/l/public/", "/s/public/");
        persons.push(media_person([
            ("source", Value::from("douban")),
            ("id", item.get("target_id").cloned().unwrap_or(Value::Null)),
            ("name", Value::from(title)),
            ("url", target.get("url").cloned().unwrap_or(Value::Null)),
            ("images", Value::Object(images)),
            ("avatar", Value::String(avatar)),
        ]));
    }
    persons
}

/// `_process_celebrity_data`：把每个演员的 `id` 改写为 `uri` 中 `?subject_id=` 之后的部分
/// （原地修改），再投影为 `MediaPerson`。只处理 `actors`。
pub fn celebrity_persons(result: &mut Value) -> Vec<Record> {
    let Value::Object(result) = result else {
        return Vec::new();
    };
    let Some(Value::Array(actors)) = result.get_mut("actors") else {
        return Vec::new();
    };
    let mut persons = Vec::new();
    for actor in actors {
        let Value::Object(actor) = actor else {
            continue;
        };
        let uri = actor.get("uri").and_then(Value::as_str).unwrap_or("");
        let id = uri.rsplit("?subject_id=").next().unwrap_or("").to_owned();
        actor.insert("id".to_owned(), Value::String(id));
        let fields = std::iter::once(("source", Value::from("douban"))).chain(
            actor
                .iter()
                .map(|(key, value)| (key.as_str(), value.clone())),
        );
        persons.push(media_person(fields));
    }
    persons
}

/// `_process_recommendations`：数组或带 `items` 的对象，只保留对象条目。
#[must_use]
pub fn recommendations(recommend: Option<&Value>) -> Vec<Record> {
    let items = match recommend {
        Some(Value::Object(map)) => map.get("items"),
        other => other,
    };
    let Some(Value::Array(items)) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.as_object().cloned())
        .collect()
}

/// `douban_person_detail` 的投影：有详情时取 `id`、`title`、`extra.short_info`、`extra.info`
/// （每项用 `：` 连接）与小尺寸头像；否则只有 `source`。
#[must_use]
pub fn person_detail(detail: Option<&Value>) -> Record {
    let Some(Value::Object(detail)) = detail.filter(|detail| truthy(Some(detail))) else {
        return media_person([("source", Value::from("douban"))]);
    };
    let extra = as_object(detail.get("extra"));
    let also_known_as: Vec<Value> = match extra.and_then(|extra| extra.get("info")) {
        Some(Value::Array(infos)) => infos
            .iter()
            .map(|info| {
                let parts: Vec<String> = match info {
                    Value::Array(parts) => parts.iter().map(py_str).collect(),
                    Value::String(text) => text.chars().map(String::from).collect(),
                    other => vec![py_str(other)],
                };
                Value::String(parts.join("："))
            })
            .collect(),
        _ => Vec::new(),
    };
    let avatar = match as_object(detail.get("cover_img")).and_then(|cover| cover.get("url")) {
        Some(Value::String(url)) if !url.is_empty() => {
            Value::String(url.replace("/l/public/", "/s/public/"))
        }
        Some(other) => other.clone(),
        None => Value::Null,
    };
    media_person([
        ("source", Value::from("douban")),
        ("id", detail.get("id").cloned().unwrap_or(Value::Null)),
        ("name", detail.get("title").cloned().unwrap_or(Value::Null)),
        ("avatar", avatar),
        (
            "biography",
            extra
                .and_then(|extra| extra.get("short_info"))
                .cloned()
                .unwrap_or(Value::Null),
        ),
        ("also_known_as", Value::Array(also_known_as)),
    ])
}

/// `douban_person_credits` 的集合标识：最后一个 `work_collections` 模块的 `payload.id`（非空时）。
#[must_use]
pub fn work_collection_id(personinfo: &Value) -> Option<String> {
    let modules = personinfo.get("modules").and_then(Value::as_array)?;
    let mut collection_id = None;
    for module in modules {
        if module.get("type").and_then(Value::as_str) == Some("work_collections") {
            collection_id = module
                .get("payload")
                .and_then(|payload| payload.get("id"))
                .cloned();
        }
    }
    collection_id
        .filter(|id| truthy(Some(id)))
        .map(|id| py_str(&id))
}

/// 人物作品列表：每个作品的 `subject`（缺失为 `null`，Python 得到空 `MediaInfo`）。
#[must_use]
pub fn works(collections: Option<&Value>) -> Vec<Value> {
    let Some(Value::Object(collections)) = collections.filter(|value| truthy(Some(value))) else {
        return Vec::new();
    };
    match collections.get("works") {
        Some(Value::Array(works)) => works
            .iter()
            .filter_map(Value::as_object)
            .map(|work| work.get("subject").cloned().unwrap_or(Value::Null))
            .collect(),
        _ => Vec::new(),
    }
}

/// `_process_douban_images`：第一张剧照的 `image.large` 非空时，用其 `url` 覆盖背景图（可能是 `None`）。
pub fn apply_images(backdrop_path: &mut Option<String>, info: Option<&Value>) {
    let Some(Value::Object(info)) = info.filter(|info| truthy(Some(info))) else {
        return;
    };
    let Some(Value::Array(photos)) = info.get("photos") else {
        return;
    };
    let Some(first) = photos.first() else {
        return;
    };
    let large = first
        .get("image")
        .and_then(|image| image.get("large"))
        .filter(|large| truthy(Some(large)));
    if let Some(Value::Object(large)) = large {
        *backdrop_path = large.get("url").and_then(Value::as_str).map(str::to_owned);
    }
}

/// 影视识别计划（`_DoubanVideoRecognitionPlan`，不含 meta 本身）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPlan {
    /// 目标类型（`mtype or meta.type`）
    pub media_type: Option<MediaType>,
    /// 显式豆瓣标识
    pub douban_id: Option<String>,
    /// 名称候选
    pub search_names: Vec<String>,
}

/// `_video_recognition_plan`：没有标识也没有 meta 时不识别；按名称识别要求有效来源恰为 `douban`。
#[must_use]
pub fn video_plan(
    meta: Option<&MatchMeta>,
    mtype: Option<MediaType>,
    douban_id: Option<&str>,
    effective_source: Option<&str>,
    converter: &dyn ChineseConverter,
) -> Option<VideoPlan> {
    let douban_id = douban_id.filter(|id| !id.is_empty());
    if douban_id.is_none() && meta.is_none() {
        return None;
    }
    if meta.is_some() && douban_id.is_none() && effective_source != Some("douban") {
        return None;
    }
    let media_type = mtype.or(meta.map(|meta| meta.media_type));
    if let Some(douban_id) = douban_id {
        return Some(VideoPlan {
            media_type,
            douban_id: Some(douban_id.to_owned()),
            search_names: Vec::new(),
        });
    }
    let meta = meta?;
    let search_names = if meta_name(meta).is_empty() {
        Vec::new()
    } else {
        prepare_search_names(meta, converter)
    };
    Some(VideoPlan {
        media_type,
        douban_id: None,
        search_names,
    })
}

/// `_prepare_video_plan`：按名称识别且没有名称时失败；显式类型与 meta 类型不同时回写 meta。
pub fn prepare_video_plan(plan: &VideoPlan, meta: Option<&mut MatchMeta>) -> bool {
    if plan.douban_id.is_some() {
        return true;
    }
    if plan.search_names.is_empty() {
        tracing::error!("识别媒体信息时未提供元数据名称");
        return false;
    }
    if let (Some(meta), Some(media_type)) = (meta, plan.media_type)
        && meta.media_type != media_type
    {
        meta.media_type = media_type;
    }
    true
}
