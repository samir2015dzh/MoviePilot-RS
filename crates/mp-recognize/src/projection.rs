//! 来源详情到统一媒体字段的投影（Python `app/domain/projection/` 的 `mapping.py`、`tmdb.py`、`douban.py`）。
//!
//! 投影只读当前字段快照与来源详情，返回要写入的字段（按首次写入顺序）；由 [`crate::MediaInfo`] 应用。
//! Python 的类型判断按 JSON 种类对应：`dict` 对象、`list` 数组、`str` 字符串、`int` 整数、`float` 浮点、
//! `bool` 布尔（布尔不当作整数）。

use std::sync::{Arc, LazyLock};

use mp_media::text::{get_str, prefix_chars, py_repr, py_str, truthy};
use mp_meta::{MediaType, ParseOptions, parse_metainfo};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::identity::{DOUBAN, TMDB};

/// 投影所需的部署配置。
#[derive(Debug, Clone)]
pub struct ProjectionContext {
    /// TMDB 图片域名（`TMDB_IMAGE_DOMAIN`），海报与背景图拼成 `https://{域名}/t/p/original/{路径}`
    pub image_domain: String,
    /// 豆瓣投影内 `MetaInfo(title)` 用到的识别选项（含全局识别词）
    pub parse_options: Arc<ParseOptions>,
}

impl ProjectionContext {
    /// 由部署配置构造。
    #[must_use]
    pub fn new(settings: &mp_config::Settings, parse_options: Arc<ParseOptions>) -> Self {
        Self {
            image_domain: settings.tmdb_image_domain.clone(),
            parse_options,
        }
    }

    fn image_url(&self, path: &str) -> String {
        format!(
            "https://{}/t/p/original/{}",
            self.image_domain,
            path.strip_prefix('/').unwrap_or(path)
        )
    }
}

/// 投影失败（Python 在投影中抛出的 `ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProjectionError(pub String);

impl ProjectionError {
    /// `MediaType(value)` 的取值错误。
    #[must_use]
    pub fn invalid_media_type(value: &Value) -> Self {
        Self(format!("{} is not a valid MediaType", py_repr(value)))
    }
}

/// `MediaType(value)`：只接受枚举取值（`电影`、`电视剧`、`系列`、`未知`）。
pub fn media_type_from_value(value: &Value) -> Result<MediaType, ProjectionError> {
    value
        .as_str()
        .and_then(MediaType::from_zh)
        .ok_or_else(|| ProjectionError::invalid_media_type(value))
}

/// 两个 JSON 值是否对应同一 Python 类型（`type(a) is type(b)`）。
fn same_kind(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.is_f64() == y.is_f64(),
        (Value::Null, Value::Null)
        | (Value::Bool(_), Value::Bool(_))
        | (Value::String(_), Value::String(_))
        | (Value::Array(_), Value::Array(_))
        | (Value::Object(_), Value::Object(_)) => true,
        _ => false,
    }
}

/// `ProjectionBuilder`：在当前字段快照上累积投影结果。
pub struct ProjectionBuilder<'a> {
    current: &'a Map<String, Value>,
    changes: Map<String, Value>,
}

impl<'a> ProjectionBuilder<'a> {
    /// 以当前字段快照创建。
    #[must_use]
    pub fn new(current: &'a Map<String, Value>) -> Self {
        Self {
            current,
            changes: Map::new(),
        }
    }

    /// 已投影值，未投影时取当前快照。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.changes.get(name).or_else(|| self.current.get(name))
    }

    fn truthy(&self, name: &str) -> bool {
        truthy(self.get(name))
    }

    /// 记录新值。
    pub fn set(&mut self, name: &str, value: Value) {
        self.changes.insert(name.to_owned(), value);
    }

    /// 当前值为假时记录。
    pub fn set_missing(&mut self, name: &str, value: Value) {
        if !self.truthy(name) {
            self.set(name, value);
        }
    }

    /// 按历史同类型规则补齐快照中存在的空字段。
    pub fn fill_missing(&mut self, source: &Map<String, Value>, skip: &[&str]) {
        for (name, value) in source {
            if skip.contains(&name.as_str())
                || !truthy(Some(value))
                || !self.current.contains_key(name)
            {
                continue;
            }
            let current = self.get(name).cloned().unwrap_or(Value::Null);
            if truthy(Some(&current)) {
                continue;
            }
            if current.is_null() || same_kind(&current, value) {
                self.set(name, value.clone());
            }
        }
    }

    /// 投影结果。
    #[must_use]
    pub fn build(self) -> Map<String, Value> {
        self.changes
    }
}

fn get(info: &Map<String, Value>, key: &str) -> Value {
    info.get(key).cloned().unwrap_or(Value::Null)
}

fn value_or_empty_list(info: &Map<String, Value>, key: &str) -> Value {
    match info.get(key) {
        Some(value) if truthy(Some(value)) => value.clone(),
        _ => Value::Array(Vec::new()),
    }
}

/// `str(value)[:4]`。
fn year_prefix(value: &Value) -> Value {
    Value::String(prefix_chars(&py_str(value), 4).to_owned())
}

/// Python `round(float(value), 1)`。
#[must_use]
pub fn round1(value: f64) -> f64 {
    format!("{value:.1}").parse().unwrap_or(value)
}

/// Python `float(value)`（数字、布尔与数字字符串）。
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => mp_config::py_strip(s).parse().ok(),
        _ => None,
    }
}

fn float_value(value: f64) -> Value {
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

// ---------------------------------------------------------------------- TMDB

/// TMDB 详情的标准媒体类型（`_media_type`）。
fn tmdb_media_type(info: &Map<String, Value>) -> MediaType {
    let source_type = info.get("media_type");
    if let Some(media_type) = source_type
        .and_then(Value::as_str)
        .and_then(MediaType::from_zh)
    {
        return media_type;
    }
    if truthy(source_type) {
        return if source_type.and_then(Value::as_str) == Some("movie") {
            MediaType::Movie
        } else {
            MediaType::Tv
        };
    }
    if truthy(info.get("title")) {
        MediaType::Movie
    } else {
        MediaType::Tv
    }
}

fn tmdb_credits(info: &Map<String, Value>) -> (Vec<Value>, Vec<Value>) {
    let Some(credits) = info.get("credits").and_then(Value::as_object) else {
        return (Vec::new(), Vec::new());
    };
    let list = |key: &str| -> Vec<Value> {
        credits
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let actors = list("cast")
        .into_iter()
        .filter(|cast| get_object_str(cast, "known_for_department") == Some("Acting"))
        .collect();
    let directors = list("crew")
        .into_iter()
        .filter(|crew| {
            matches!(
                get_object_str(crew, "job"),
                Some("Director" | "Writer" | "Editor" | "Producer")
            )
        })
        .collect();
    (directors, actors)
}

fn get_object_str<'v>(value: &'v Value, key: &str) -> Option<&'v str> {
    value.as_object().and_then(|map| get_str(map, key))
}

fn tmdb_release_dates(info: &Map<String, Value>) -> Vec<Value> {
    let Some(release_dates) = info.get("release_dates").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for result in release_dates
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(result) = result.as_object() else {
            continue;
        };
        for release in result
            .get("release_dates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(release) = release.as_object() else {
                continue;
            };
            if !truthy(release.get("release_date")) {
                continue;
            }
            values.push(json!({
                "date": get(release, "release_date"),
                "iso_code": get(result, "iso_3166_1"),
                "note": get(release, "note"),
                "type": get(release, "type"),
            }));
        }
    }
    values
}

fn tmdb_seasons(builder: &mut ProjectionBuilder<'_>, seasons: Option<&Value>) {
    let Some(seasons) = seasons.and_then(Value::as_array).filter(|s| !s.is_empty()) else {
        return;
    };
    let mut season_info = Vec::new();
    let mut episode_map = Map::new();
    let mut year_map = Map::new();
    for item in seasons {
        let Some(map) = item.as_object() else {
            continue;
        };
        let Some(season) = map.get("season_number").and_then(Value::as_i64) else {
            continue;
        };
        season_info.push(item.clone());
        if let Some(count) = map.get("episode_count").and_then(Value::as_i64)
            && count >= 0
        {
            episode_map.insert(
                season.to_string(),
                Value::from((1..=count).collect::<Vec<_>>()),
            );
        }
        if let Some(air_date) = map.get("air_date").filter(|v| truthy(Some(v))) {
            year_map.insert(season.to_string(), year_prefix(air_date));
        }
    }
    builder.set("season_info", Value::Array(season_info));
    builder.set("seasons", Value::Object(episode_map));
    builder.set("season_years", Value::Object(year_map));
}

/// TMDB 详情投影（`app.domain.projection.tmdb.project`）。
#[must_use]
pub fn project_tmdb(
    current: &Map<String, Value>,
    info: &Map<String, Value>,
    context: &ProjectionContext,
) -> Map<String, Value> {
    if info.is_empty() {
        return Map::new();
    }
    let mut builder = ProjectionBuilder::new(current);
    let media_type = tmdb_media_type(info);
    let id = get(info, "id");
    let media_id = (!id.is_null()).then(|| py_str(&id));
    builder.set_missing("media_source", Value::String(TMDB.to_owned()));
    builder.set("tmdb_info", Value::Object(info.clone()));
    builder.set_missing("type", Value::String(media_type.as_str().to_owned()));
    builder.set_missing(
        "media_id",
        media_id.clone().map_or(Value::Null, Value::String),
    );
    builder.set("tmdb_id", id);
    if media_id.as_deref().is_none_or(str::is_empty) {
        return builder.build();
    }
    if let Some(external_ids) = info.get("external_ids").and_then(Value::as_object) {
        builder.set("tvdb_id", get(external_ids, "tvdb_id"));
        builder.set("imdb_id", get(external_ids, "imdb_id"));
    }
    builder.set("collection_id", get(info, "collection_id"));
    let vote_average = info.get("vote_average");
    let vote = if truthy(vote_average) {
        vote_average
            .and_then(py_float)
            .map_or(Value::Null, |v| float_value(round1(v)))
    } else {
        Value::from(0)
    };
    builder.set("vote_average", vote);
    builder.set("overview", get(info, "overview"));
    builder.set("genre_ids", value_or_empty_list(info, "genre_ids"));
    builder.set("adult", get(info, "adult"));
    for name in [
        "original_language",
        "en_title",
        "hk_title",
        "tw_title",
        "sg_title",
    ] {
        builder.set(name, get(info, name));
    }
    let (title_key, original_key, date_key) = if media_type == MediaType::Movie {
        ("title", "original_title", "release_date")
    } else {
        ("name", "original_name", "first_air_date")
    };
    builder.set("title", get(info, title_key));
    builder.set("original_title", get(info, original_key));
    let release_date = get(info, date_key);
    builder.set("release_date", release_date.clone());
    if truthy(Some(&release_date)) {
        builder.set("year", year_prefix(&release_date));
    }
    if media_type == MediaType::Movie {
        builder.set("release_dates", Value::Array(tmdb_release_dates(info)));
    } else {
        tmdb_seasons(&mut builder, info.get("seasons"));
        if let Some(groups) = info.get("episode_groups").and_then(Value::as_object) {
            builder.set("episode_groups", value_or_empty_list(groups, "results"));
        }
    }
    for key in ["poster_path", "backdrop_path"] {
        if let Some(path) = info.get(key).filter(|v| truthy(Some(v))) {
            builder.set(key, Value::String(context.image_url(&py_str(path))));
        }
    }
    let (directors, actors) = tmdb_credits(info);
    builder.set("directors", Value::Array(directors));
    builder.set("actors", Value::Array(actors));
    builder.set("names", value_or_empty_list(info, "names"));
    builder.fill_missing(info, &[]);
    builder.build()
}

// ---------------------------------------------------------------------- 豆瓣

/// `_DOUBAN_LANGUAGE_CODES`。
const DOUBAN_LANGUAGE_CODES: &[(&str, &str)] = &[
    ("阿拉伯语", "ar"),
    ("孟加拉语", "bn"),
    ("保加利亚语", "bg"),
    ("藏语", "bo"),
    ("加泰罗尼亚语", "ca"),
    ("中文", "zh"),
    ("克罗地亚语", "hr"),
    ("捷克语", "cs"),
    ("丹麦语", "da"),
    ("荷兰语", "nl"),
    ("英语", "en"),
    ("芬兰语", "fi"),
    ("法语", "fr"),
    ("德语", "de"),
    ("希腊语", "el"),
    ("希伯来语", "he"),
    ("印地语", "hi"),
    ("匈牙利语", "hu"),
    ("冰岛语", "is"),
    ("印度尼西亚语", "id"),
    ("意大利语", "it"),
    ("日语", "ja"),
    ("韩语", "ko"),
    ("立陶宛语", "lt"),
    ("马来语", "ms"),
    ("蒙古语", "mn"),
    ("缅甸语", "my"),
    ("挪威语", "no"),
    ("波兰语", "pl"),
    ("葡萄牙语", "pt"),
    ("罗马尼亚语", "ro"),
    ("俄语", "ru"),
    ("斯洛伐克语", "sk"),
    ("西班牙语", "es"),
    ("瑞典语", "sv"),
    ("泰语", "th"),
    ("土耳其语", "tr"),
    ("乌克兰语", "uk"),
    ("越南语", "vi"),
    ("壮语", "za"),
    ("汉语", "zh"),
    ("汉语普通话", "zh"),
    ("普通话", "zh"),
    ("国语", "zh"),
    ("简体中文", "zh"),
    ("繁体中文", "zh"),
    ("粤语", "cn"),
    ("广东话", "cn"),
    ("藏文", "bo"),
    ("壮文", "za"),
];

static COVER_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"imageView2/\d/q/\d+/w/\d+/h/\d+/format/webp").expect("封面尺寸正则")
});
static ALIAS_MARK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([港台豆友译名]+\)").expect("别名标记正则"));
static LANGUAGE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z]{2}(?:[-_]\w+)?$").expect("语言代码正则"));
static DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2}").expect("日期正则"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{4}").expect("年份正则"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").expect("数字正则"));

fn douban_media_type(info: &Map<String, Value>) -> Result<Option<MediaType>, ProjectionError> {
    let subtype = if truthy(info.get("subtype")) {
        info.get("subtype")
    } else {
        info.get("target_type")
    };
    if truthy(subtype) {
        let movie = subtype.and_then(Value::as_str) == Some("movie");
        return Ok(Some(if movie {
            MediaType::Movie
        } else {
            MediaType::Tv
        }));
    }
    if let Some(type_name) = info.get("type_name").filter(|v| truthy(Some(v))) {
        return media_type_from_value(type_name).map(Some);
    }
    if let Some(uri) = info.get("uri").filter(|v| truthy(Some(v))) {
        let movie = py_str(uri).contains("/movie/");
        return Ok(Some(if movie {
            MediaType::Movie
        } else {
            MediaType::Tv
        }));
    }
    match info.get("type").and_then(Value::as_str) {
        Some("movie") => Ok(Some(MediaType::Movie)),
        Some("tv") => Ok(Some(MediaType::Tv)),
        _ => Ok(None),
    }
}

fn douban_poster(info: &Map<String, Value>) -> Value {
    if let Some(large) = info
        .get("pic")
        .and_then(Value::as_object)
        .and_then(|pic| pic.get("large"))
        .filter(|v| truthy(Some(v)))
    {
        return large.clone();
    }
    if let Some(cover_url) = info.get("cover_url").filter(|v| truthy(Some(v))) {
        return Value::String(
            COVER_SIZE
                .replace_all(&py_str(cover_url), "imageView2/1/w/500/h/750/format/webp")
                .into_owned(),
        );
    }
    if let Some(cover) = info.get("cover").and_then(Value::as_object) {
        if let Some(url) = cover.get("url").filter(|v| truthy(Some(v))) {
            return url.clone();
        }
        if let Some(large) = cover.get("large").and_then(Value::as_object) {
            return get(large, "url");
        }
    }
    Value::Null
}

/// 迭代 Python 序列元素的字符串形式（列表元素、字符串的字符、字典的键）。
fn iter_parts(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().map(py_str).collect(),
        Value::String(text) => text.chars().map(String::from).collect(),
        Value::Object(map) => map.keys().cloned().collect(),
        other => vec![py_str(other)],
    }
}

fn douban_overview(info: &Map<String, Value>) -> String {
    for key in ["intro", "card_subtitle"] {
        if let Some(value) = info.get(key).filter(|v| truthy(Some(v))) {
            return py_str(value);
        }
    }
    let extra_info = info
        .get("extra")
        .and_then(Value::as_object)
        .and_then(|extra| extra.get("info"));
    let Some(extra_info) = extra_info.filter(|v| truthy(Some(v))) else {
        return String::new();
    };
    let items: Vec<String> = match extra_info {
        Value::Array(items) => items
            .iter()
            .map(|item| iter_parts(item).join("："))
            .collect(),
        other => iter_parts(other),
    };
    items.join("，")
}

fn douban_aliases(info: &Map<String, Value>) -> Vec<Value> {
    let aka = info.get("aka").filter(|v| truthy(Some(v)));
    aka.map(iter_parts)
        .unwrap_or_default()
        .into_iter()
        .map(|alias| Value::String(ALIAS_MARK.replace_all(&alias, "").into_owned()))
        .collect()
}

fn douban_original_language(info: &Map<String, Value>) -> Value {
    let languages: Vec<&Value> = match info.get("languages") {
        Some(value @ Value::String(_)) => vec![value],
        Some(Value::Array(items)) => items.iter().collect(),
        _ => return Value::Null,
    };
    for language in languages {
        let Some(language) = language.as_str() else {
            continue;
        };
        let value = mp_config::py_strip(language);
        if value.is_empty() {
            continue;
        }
        let normalized = value.to_lowercase();
        if LANGUAGE_CODE.is_match(&normalized) {
            let code = normalized.split('-').next().unwrap_or_default();
            return Value::String(code.split('_').next().unwrap_or_default().to_owned());
        }
        let mapped = DOUBAN_LANGUAGE_CODES
            .iter()
            .find(|(name, _)| *name == normalized)
            .map_or(value, |(_, code)| code);
        return Value::String(mapped.to_owned());
    }
    Value::Null
}

/// 豆瓣详情投影（`app.domain.projection.douban.project`）。
///
/// `type_name` 不是有效的媒体类型时返回错误（Python 抛 `ValueError`）。
#[allow(clippy::too_many_lines)]
pub fn project_douban(
    current: &Map<String, Value>,
    info: &Map<String, Value>,
    context: &ProjectionContext,
) -> Result<Map<String, Value>, ProjectionError> {
    if info.is_empty() {
        return Ok(Map::new());
    }
    let mut builder = ProjectionBuilder::new(current);
    let id = get(info, "id");
    let media_id = if id.is_null() {
        Value::Null
    } else {
        Value::String(py_str(&id))
    };
    builder.set("media_source", Value::String(DOUBAN.to_owned()));
    builder.set("douban_info", Value::Object(info.clone()));
    builder.set("media_id", media_id.clone());
    builder.set("douban_id", media_id);
    if !builder.truthy("type")
        && let Some(source_type) = douban_media_type(info)?
    {
        builder.set("type", Value::String(source_type.as_str().to_owned()));
    }
    builder.set_missing("title", get(info, "title"));
    builder.set_missing("en_title", get(info, "original_title"));
    builder.set_missing("original_title", get(info, "original_title"));
    builder.set_missing("original_language", douban_original_language(info));
    if !builder.truthy("year") {
        let mut year = info
            .get("year")
            .filter(|v| truthy(Some(v)))
            .map_or(Value::Null, year_prefix);
        if !truthy(Some(&year))
            && let Some(extra) = info.get("extra").and_then(Value::as_object)
        {
            year = get(extra, "year");
        }
        builder.set("year", year);
    }
    let title = info
        .get("title")
        .filter(|v| truthy(Some(v)))
        .map(py_str)
        .unwrap_or_default();
    let meta = parse_metainfo(&title, None, None, &context.parse_options);
    let tv = Value::String(MediaType::Tv.as_str().to_owned());
    if builder.get("season").is_none_or(Value::is_null) {
        builder.set("season", meta.begin_season.map_or(Value::Null, Value::from));
        if meta.begin_season.is_some() {
            builder.set("type", tv.clone());
        } else if !builder.truthy("type") {
            builder.set("type", Value::String(MediaType::Movie.as_str().to_owned()));
        }
    }
    if !builder.truthy("vote_average") {
        let score = info
            .get("rating")
            .and_then(Value::as_object)
            .and_then(|rating| rating.get("value"));
        let vote = if truthy(score) {
            score.and_then(py_float).map_or(Value::Null, float_value)
        } else {
            Value::from(0)
        };
        builder.set("vote_average", vote);
    }
    if !builder.truthy("release_date") {
        let mut release_date = get(info, "release_date");
        if !truthy(Some(&release_date)) {
            let first = info
                .get("pubdate")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .filter(|v| truthy(Some(v)))
                .map(py_str)
                .unwrap_or_default();
            release_date = DATE
                .find(&first)
                .map_or(Value::Null, |m| Value::String(m.as_str().to_owned()));
        }
        builder.set("release_date", release_date);
    }
    if !builder.truthy("poster_path") {
        builder.set("poster_path", douban_poster(info));
    }
    if !builder.truthy("overview") {
        builder.set("overview", Value::String(douban_overview(info)));
    }
    if builder.truthy("overview") && !builder.truthy("year") {
        let overview = builder.get("overview").map(py_str).unwrap_or_default();
        if let Some(year) = YEAR.find(&overview) {
            builder.set("year", Value::String(year.as_str().to_owned()));
        }
    }
    builder.set_missing("directors", value_or_empty_list(info, "directors"));
    builder.set_missing("actors", value_or_empty_list(info, "actors"));
    if !builder.truthy("names") {
        builder.set("names", Value::Array(douban_aliases(info)));
    }
    let is_tv = builder.get("type") == Some(&tv);
    if is_tv && !builder.truthy("seasons") {
        let season = meta.begin_season.unwrap_or(1);
        if let Some(count) = info.get("episodes_count").and_then(Value::as_i64)
            && count > 0
        {
            let mut seasons = Map::new();
            seasons.insert(
                season.to_string(),
                Value::from((1..=count).collect::<Vec<_>>()),
            );
            builder.set("seasons", Value::Object(seasons));
        }
    }
    if !builder.truthy("season_years") {
        let mut season_years = Map::new();
        if let Some(raw) = info.get("season_years").and_then(Value::as_object) {
            for (season, year) in raw {
                if !year.is_null() {
                    season_years.insert(season.clone(), Value::String(py_str(year)));
                }
            }
        }
        if is_tv && season_years.is_empty() && builder.truthy("year") {
            let season = match builder.get("season") {
                Some(Value::Null) | None => "1".to_owned(),
                Some(season) => py_str(season),
            };
            let year = builder.get("year").map(py_str).unwrap_or_default();
            season_years.insert(season, Value::String(year));
        }
        builder.set("season_years", Value::Object(season_years));
    }
    if !builder.truthy("genres") {
        let genres = info.get("genres").filter(|v| truthy(Some(v)));
        let genres: Vec<Value> = genres
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|genre| json!({"id": genre, "name": genre}))
            .collect();
        builder.set("genres", Value::Array(genres));
    }
    if !builder.truthy("runtime")
        && let Some(durations) = info.get("durations").filter(|v| truthy(Some(v)))
    {
        let first = match durations {
            Value::Array(items) => items.first().map(py_str).unwrap_or_default(),
            other => iter_parts(other).into_iter().next().unwrap_or_default(),
        };
        if let Some(runtime) = NUMBER
            .find(&first)
            .and_then(|m| mp_media::text::parse_py_int(m.as_str()))
        {
            builder.set("runtime", Value::from(runtime));
        }
    }
    if !builder.truthy("production_countries") {
        let countries = info.get("countries").filter(|v| truthy(Some(v)));
        let countries: Vec<Value> = countries
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|country| json!({"id": country, "name": country}))
            .collect();
        builder.set("production_countries", Value::Array(countries));
    }
    builder.fill_missing(info, &["season_years"]);
    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_kinds() {
        let current = json!({"a": null, "b": 0, "c": "", "d": [], "e": "x", "f": false});
        let current = current.as_object().unwrap();
        let mut builder = ProjectionBuilder::new(current);
        let source = json!({"a": 1, "b": 1.5, "c": "y", "d": [1], "e": "z", "f": true, "g": 1});
        builder.fill_missing(source.as_object().unwrap(), &[]);
        assert_eq!(
            Value::Object(builder.build()),
            json!({"a": 1, "c": "y", "d": [1], "f": true})
        );
    }

    #[test]
    fn rounding() {
        assert!((round1(8.438) - 8.4).abs() < f64::EPSILON);
        assert!((round1(0.25) - 0.2).abs() < f64::EPSILON);
        assert!((round1(7.95) - 7.9).abs() < 1e-9 || (round1(7.95) - 8.0).abs() < 1e-9);
    }

    #[test]
    fn languages() {
        let info = json!({"languages": ["  ", "EN-us"]});
        assert_eq!(
            douban_original_language(info.as_object().unwrap()),
            json!("en")
        );
        let info = json!({"languages": "粤语"});
        assert_eq!(
            douban_original_language(info.as_object().unwrap()),
            json!("cn")
        );
        let info = json!({"languages": ["克林贡语"]});
        assert_eq!(
            douban_original_language(info.as_object().unwrap()),
            json!("克林贡语")
        );
    }
}
