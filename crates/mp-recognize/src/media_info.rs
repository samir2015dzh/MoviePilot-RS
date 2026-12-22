//! 统一媒体信息（Python `app.domain.context.MediaInfo`）。
//!
//! 字段存放在保持插入顺序的 JSON 对象里，顺序与 Python `vars(MediaInfo())` 一致：先是 dataclass 声明的
//! 全部字段，投影或插件写入的新字段追加在后。枚举存取值（`type` 为 `电影`/`电视剧`/`系列`/`未知`，
//! `media_source` 为规范来源字符串），以整数为键的字典（`seasons`、`season_years`）键写成字符串。
//! [`MediaInfo::to_dict`] 与 Python `to_dict()` 的 JSON 形式逐字段一致。

use mp_media::text::{py_str, truthy};
use mp_meta::MediaType;
use serde_json::{Map, Value};

use crate::identity::{self, DOUBAN, TMDB};
use crate::projection::{
    ProjectionContext, ProjectionError, media_type_from_value, project_douban, project_tmdb,
};

/// dataclass 字段及默认值（`None` 为 `null`，`field(default_factory=list/dict)` 为空数组/对象）。
const FIELDS: &[(&str, Default)] = &[
    ("media_source", Default::Null),
    ("media_id", Default::Null),
    ("scrape_source", Default::Null),
    ("type", Default::Null),
    ("title", Default::Null),
    ("en_title", Default::Null),
    ("hk_title", Default::Null),
    ("tw_title", Default::Null),
    ("sg_title", Default::Null),
    ("year", Default::Null),
    ("season", Default::Null),
    ("tmdb_id", Default::Null),
    ("imdb_id", Default::Null),
    ("tvdb_id", Default::Null),
    ("douban_id", Default::Null),
    ("bangumi_id", Default::Null),
    ("anilist_id", Default::Null),
    ("anidb_id", Default::Null),
    ("collection_id", Default::Null),
    ("original_language", Default::Null),
    ("original_title", Default::Null),
    ("release_date", Default::Null),
    ("backdrop_path", Default::Null),
    ("poster_path", Default::Null),
    ("logo_path", Default::Null),
    ("logo_language", Default::Null),
    ("vote_average", Default::Null),
    ("overview", Default::Null),
    ("genre_ids", Default::List),
    ("names", Default::List),
    ("seasons", Default::Dict),
    ("season_info", Default::List),
    ("season_years", Default::Dict),
    ("category", Default::Str),
    ("library_category", Default::Str),
    ("metadata_category", Default::Str),
    ("classification", Default::Null),
    ("classification_facts", Default::Dict),
    ("tmdb_info", Default::Dict),
    ("douban_info", Default::Dict),
    ("directors", Default::List),
    ("actors", Default::List),
    ("adult", Default::Null),
    ("created_by", Default::List),
    ("episode_run_time", Default::List),
    ("genres", Default::List),
    ("first_air_date", Default::Null),
    ("homepage", Default::Null),
    ("languages", Default::List),
    ("last_air_date", Default::Null),
    ("networks", Default::List),
    ("number_of_episodes", Default::Null),
    ("number_of_seasons", Default::Null),
    ("origin_country", Default::List),
    ("original_name", Default::Null),
    ("production_companies", Default::List),
    ("production_countries", Default::List),
    ("spoken_languages", Default::List),
    ("release_dates", Default::List),
    ("status", Default::Null),
    ("tagline", Default::Null),
    ("vote_count", Default::Null),
    ("popularity", Default::Null),
    ("runtime", Default::Null),
    ("next_episode_to_air", Default::Dict),
    ("content_rating", Default::Null),
    ("episode_groups", Default::List),
    ("episode_group", Default::Null),
];

/// 只读属性（`from_dict` 跳过）。
const PROPERTIES: &[&str] = &["detail_link", "stars", "title_year", "vote_star"];

#[derive(Clone, Copy)]
enum Default {
    Null,
    Str,
    List,
    Dict,
}

impl Default {
    fn value(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Str => Value::String(String::new()),
            Self::List => Value::Array(Vec::new()),
            Self::Dict => Value::Object(Map::new()),
        }
    }
}

/// `str(value or "").strip()`。
fn category_text(value: Option<&Value>) -> String {
    if truthy(value) {
        mp_config::py_strip(&py_str(value.unwrap_or(&Value::Null))).to_owned()
    } else {
        String::new()
    }
}

/// 统一媒体信息。
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    fields: Map<String, Value>,
}

impl std::default::Default for MediaInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaInfo {
    /// 空媒体信息（`MediaInfo()`）。
    #[must_use]
    pub fn new() -> Self {
        let fields = FIELDS
            .iter()
            .map(|(name, default)| ((*name).to_owned(), default.value()))
            .collect();
        Self { fields }
    }

    /// `MediaInfo(tmdb_info=info)`。
    #[must_use]
    pub fn from_tmdb(info: &Map<String, Value>, context: &ProjectionContext) -> Self {
        let mut media = Self::new();
        if !info.is_empty() {
            let changes = project_tmdb(&media.fields, info, context);
            media.apply(changes);
        }
        media.post_init();
        media
    }

    /// `MediaInfo(douban_info=info)`；豆瓣详情的 `type_name` 无效时出错（Python `ValueError`）。
    pub fn from_douban(
        info: &Map<String, Value>,
        context: &ProjectionContext,
    ) -> Result<Self, ProjectionError> {
        let mut media = Self::new();
        if !info.is_empty() {
            let changes = project_douban(&media.fields, info, context)?;
            media.apply(changes);
        }
        media.post_init();
        Ok(media)
    }

    /// `MediaInfo().from_dict(data)`（插件返回的媒体信息）：跳过只读属性与分类字段，其余原样写入，
    /// 分类结果（对象或 `null`）原样保留（结构校验由 `mp-classify` 在使用时完成），再规范化身份；字符串 `type` 必须是有效的媒体类型（Python `MediaType(value)` 抛 `ValueError`），
    /// 其他非空类型值视为格式错误。
    pub fn from_dict(data: &Map<String, Value>) -> Result<Self, ProjectionError> {
        let mut media = Self::new();
        for (key, value) in data {
            if PROPERTIES.contains(&key.as_str())
                || matches!(
                    key.as_str(),
                    "category"
                        | "library_category"
                        | "metadata_category"
                        | "classification"
                        | "_category_semantics_ready"
                )
            {
                continue;
            }
            media.fields.insert(key.clone(), value.clone());
        }
        if data.contains_key("metadata_category") {
            let text = category_text(data.get("metadata_category"));
            media
                .fields
                .insert("metadata_category".into(), Value::String(text));
        }
        match data.get("classification") {
            None => {}
            Some(value @ (Value::Null | Value::Object(_))) => {
                media.fields.insert("classification".into(), value.clone());
            }
            Some(_) => {
                return Err(ProjectionError(
                    "分类结果必须是 ClassificationResult、字典或空值".into(),
                ));
            }
        }
        if let Some(category) = data
            .get("library_category")
            .filter(|_| data.contains_key("library_category"))
            .or_else(|| data.get("category"))
        {
            media.set_library_category(category);
        }
        media.resolve_identity();
        match media.fields.get("type") {
            None | Some(Value::Null) => {}
            Some(value @ Value::String(_)) => {
                let media_type = media_type_from_value(value)?;
                media.set_type(Some(media_type));
            }
            Some(other) => return Err(ProjectionError::invalid_media_type(other)),
        }
        Ok(media)
    }

    fn apply(&mut self, changes: Map<String, Value>) {
        for (name, value) in changes {
            self.fields.insert(name, value);
        }
    }

    /// `__post_init__` 末尾：规范身份与媒体库分类。
    fn post_init(&mut self) {
        self.resolve_identity();
        let library = if truthy(self.fields.get("library_category")) {
            category_text(self.fields.get("library_category"))
        } else {
            category_text(self.fields.get("category"))
        };
        self.fields
            .insert("library_category".into(), Value::String(library.clone()));
        self.fields
            .insert("category".into(), Value::String(library));
        let metadata = category_text(self.fields.get("metadata_category"));
        self.fields
            .insert("metadata_category".into(), Value::String(metadata));
    }

    /// `resolve_media_identity(media=self)` 写回 `media_source` 与 `media_id`（无效时都为空）。
    fn resolve_identity(&mut self) {
        let identity =
            identity::resolve_values(self.fields.get("media_source"), self.fields.get("media_id"));
        let (source, media_id) = identity.map_or((Value::Null, Value::Null), |(s, id)| {
            (Value::String(s), Value::String(id))
        });
        self.fields.insert("media_source".into(), source);
        self.fields.insert("media_id".into(), media_id);
    }

    fn set_library_category(&mut self, value: &Value) {
        let text = category_text(Some(value));
        self.fields
            .insert("category".into(), Value::String(text.clone()));
        self.fields
            .insert("library_category".into(), Value::String(text));
    }

    /// 全部字段（含插件写入的扩展字段）。
    #[must_use]
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// 读取字段。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    /// 写入字段（Python `setattr`）；`category`/`library_category` 同步规范化。
    pub fn set(&mut self, name: &str, value: Value) {
        if matches!(name, "category" | "library_category") {
            self.set_library_category(&value);
        } else {
            self.fields.insert(name.to_owned(), value);
        }
    }

    /// 媒体类型。
    #[must_use]
    pub fn media_type(&self) -> Option<MediaType> {
        self.fields
            .get("type")
            .and_then(Value::as_str)
            .and_then(MediaType::from_zh)
    }

    /// 设置媒体类型。
    pub fn set_type(&mut self, media_type: Option<MediaType>) {
        let value = media_type.map_or(Value::Null, |t| Value::String(t.as_str().to_owned()));
        self.fields.insert("type".into(), value);
    }

    /// 规范来源。
    #[must_use]
    pub fn media_source(&self) -> Option<&str> {
        self.fields.get("media_source").and_then(Value::as_str)
    }

    /// 来源原生标识。
    #[must_use]
    pub fn media_id(&self) -> Option<&str> {
        self.fields.get("media_id").and_then(Value::as_str)
    }

    /// 完整的规范身份（来源与标识）。
    #[must_use]
    pub fn identity(&self) -> Option<(String, String)> {
        identity::resolve_values(self.fields.get("media_source"), self.fields.get("media_id"))
    }

    /// 标题。
    #[must_use]
    pub fn title(&self) -> Option<&Value> {
        self.fields.get("title").filter(|v| !v.is_null())
    }

    /// 年份。
    #[must_use]
    pub fn year(&self) -> Option<&Value> {
        self.fields.get("year").filter(|v| !v.is_null())
    }

    /// 季号。
    #[must_use]
    pub fn season(&self) -> Option<&Value> {
        self.fields.get("season").filter(|v| !v.is_null())
    }

    /// 分类结果（`ClassificationResult` 的 JSON 形式；未执行分类时为 `None`）。
    #[must_use]
    pub fn classification(&self) -> Option<&Value> {
        self.fields.get("classification").filter(|v| v.is_object())
    }

    /// 写入分类结果与媒体库分类（`library_category`/`category` 同步）。
    pub fn set_classification(&mut self, classification: Option<Value>, library_category: &str) {
        self.fields.insert(
            "classification".into(),
            classification.unwrap_or(Value::Null),
        );
        self.set_library_category(&Value::String(library_category.to_owned()));
    }

    /// 来源 TMDB 详情（识别缓存回填用）。
    #[must_use]
    pub fn tmdb_info(&self) -> Option<&Map<String, Value>> {
        self.fields.get("tmdb_info").and_then(Value::as_object)
    }

    /// TMDB 识别是否命中本地识别缓存（Python 动态属性 `recognize_cache_hit`，未设置时为假）。
    #[must_use]
    pub fn recognize_cache_hit(&self) -> bool {
        self.fields
            .get("recognize_cache_hit")
            .is_some_and(|v| truthy(Some(v)))
    }

    /// 设置 `recognize_cache_hit`（作为动态属性追加在字段末尾）。
    pub fn set_recognize_cache_hit(&mut self, hit: bool) {
        self.fields
            .insert("recognize_cache_hit".into(), Value::Bool(hit));
    }

    /// `title_year`：`标题 (年份)`；没有年份时为标题本身，没有标题时为空串。
    #[must_use]
    pub fn title_year(&self) -> Value {
        let title = self.fields.get("title");
        if !truthy(title) {
            return Value::String(String::new());
        }
        let title = title.cloned().unwrap_or(Value::Null);
        match self.fields.get("year").filter(|v| truthy(Some(v))) {
            Some(year) => Value::String(format!("{} ({})", py_str(&title), py_str(year))),
            None => title,
        }
    }

    /// `detail_link`：来源详情页地址，来源或标识不受支持时为空串。
    #[must_use]
    pub fn detail_link(&self) -> String {
        let Some(media_id) = self.fields.get("media_id").filter(|v| truthy(Some(v))) else {
            return String::new();
        };
        let media_id = py_str(media_id);
        match self.media_source() {
            Some(TMDB) if self.media_type() == Some(MediaType::Movie) => {
                format!("https://www.themoviedb.org/movie/{media_id}")
            }
            Some(TMDB) => format!("https://www.themoviedb.org/tv/{media_id}"),
            Some(DOUBAN) => format!("https://movie.douban.com/subject/{media_id}"),
            Some("bangumi") => format!("https://bgm.tv/subject/{media_id}"),
            Some("anilist") => format!("https://anilist.co/anime/{media_id}"),
            Some("imdb") => format!("https://www.imdb.com/title/{media_id}"),
            Some("tvdb") => format!("https://thetvdb.com/search?query={media_id}"),
            _ => String::new(),
        }
    }

    /// `clear()`：去除多余数据，减小体积。
    pub fn clear(&mut self) {
        for name in ["tmdb_info", "douban_info", "seasons", "next_episode_to_air"] {
            self.set(name, Value::Object(Map::new()));
        }
        for name in [
            "genres",
            "season_info",
            "names",
            "actors",
            "directors",
            "production_companies",
            "production_countries",
            "spoken_languages",
            "networks",
            "episode_groups",
        ] {
            self.set(name, Value::Array(Vec::new()));
        }
    }

    /// `to_dict()`：来源详情置空，追加 `detail_link` 与 `title_year`。
    #[must_use]
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut dict = self.fields.clone();
        let library = dict
            .get("library_category")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        dict.insert("category".into(), library.clone());
        dict.insert("library_category".into(), library);
        let classification = dict
            .get("classification")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(Value::Null);
        dict.insert("classification".into(), classification);
        let media_type = self
            .media_type()
            .map_or(Value::Null, |t| Value::String(t.as_str().to_owned()));
        dict.insert("type".into(), media_type);
        dict.insert("detail_link".into(), Value::String(self.detail_link()));
        dict.insert("title_year".into(), self.title_year());
        dict.insert("tmdb_info".into(), Value::Null);
        dict.insert("douban_info".into(), Value::Null);
        dict
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_and_dict() {
        let media = MediaInfo::new();
        let dict = media.to_dict();
        let keys: Vec<&String> = dict.keys().collect();
        assert_eq!(keys.first().map(|k| k.as_str()), Some("media_source"));
        assert_eq!(keys.last().map(|k| k.as_str()), Some("title_year"));
        assert_eq!(dict["title_year"], json!(""));
        assert_eq!(dict["detail_link"], json!(""));
    }

    #[test]
    fn plugin_dict() {
        let data = json!({"media_source": " Bangumi ", "media_id": 1234, "title": "条目", "type": "电视剧",
                          "category": " 动漫 ", "extra": 1});
        let media = MediaInfo::from_dict(data.as_object().unwrap()).unwrap();
        assert_eq!(media.identity(), Some(("bangumi".into(), "1234".into())));
        let dict = media.to_dict();
        assert_eq!(dict["category"], json!("动漫"));
        assert_eq!(dict["detail_link"], json!("https://bgm.tv/subject/1234"));
        assert_eq!(dict.keys().rev().nth(2).map(String::as_str), Some("extra"));
        let invalid = json!({"media_source": "tmdb", "media_id": "1", "type": "动画"});
        assert_eq!(
            MediaInfo::from_dict(invalid.as_object().unwrap())
                .unwrap_err()
                .to_string(),
            "'动画' is not a valid MediaType"
        );
    }
}
