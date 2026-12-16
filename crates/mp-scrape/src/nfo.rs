//! NFO 文档生成（Python `app/modules/themoviedb/scraper.py`、`app/modules/douban/scraper.py` 的文档部分与
//! `app/domain/scraper.py` 的 `MediaScraperHelper.get_metadata_nfo`）。
//!
//! 这里只做纯转换：输入媒体信息（及 TMDB 季、集详情），输出 `toprettyxml` 文本。需要查询 TMDB 的分派
//! （季详情、剧集组）在 [`crate::sources::TmdbScraper`]。字段取值保持 Python 的真值语义：`x or ""`、
//! `x or "0"`；非字典条目调用 `.get` 时报 `AttributeError`，与 Python 一致。

use mp_media::text::{prefix_chars, py_str, truthy};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use serde_json::{Map, Value};

use crate::error::PyError;
use crate::pyval::{get, iterate, iterate_or_empty, or_text, present};
use crate::xml::{Document, Element};

/// 媒体字段（`null` 视为缺失）。
fn field<'a>(media: &'a MediaInfo, name: &str) -> Option<&'a Value> {
    present(media.get(name))
}

/// `for item in mediainfo.<name>`（`None` 时报 `TypeError`）。
fn items(media: &MediaInfo, name: &str) -> Result<Vec<Value>, PyError> {
    iterate(media.get(name).unwrap_or(&Value::Null))
}

/// `doc.createCDATASection(value or "")`：非字符串内容报 `TypeError`。
fn cdata_text(value: Option<&Value>) -> Result<String, PyError> {
    if !truthy(value) {
        return Ok(String::new());
    }
    match value {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(PyError::type_error("node contents must be a string")),
    }
}

/// `settings.TMDB_IMAGE_URL(file_path)`：空值为 `None`；非字符串路径在 Python 中调用 `removeprefix` 失败。
pub fn tmdb_image_url(domain: &str, path: Option<&Value>) -> Result<Option<String>, PyError> {
    match path {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(format!(
            "https://{domain}/t/p/original/{}",
            text.strip_prefix('/').unwrap_or(text)
        ))),
        Some(other) if !truthy(Some(other)) => Ok(None),
        Some(other) => Err(PyError::attribute(format!(
            "'{}' object has no attribute 'removeprefix'",
            mp_media::text::py_type_name(other)
        ))),
    }
}

/// Python `value == number`（整数、浮点与布尔按数值比较）。
#[must_use]
pub fn py_eq_int(value: Option<&Value>, number: i64) -> bool {
    match value {
        Some(Value::Number(n)) => n.as_i64().map_or_else(
            || {
                #[allow(clippy::cast_precision_loss)]
                let target = number as f64;
                n.as_f64() == Some(target)
            },
            |i| i == number,
        ),
        Some(Value::Bool(flag)) => i64::from(*flag) == number,
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------- TMDB

/// TMDB NFO 生成器（Python `TmdbScraper` 的文档部分）。
#[derive(Debug, Clone)]
pub struct TmdbNfo {
    /// `TMDB_IMAGE_DOMAIN`
    pub image_domain: String,
}

impl TmdbNfo {
    /// 由图片域名创建。
    #[must_use]
    pub fn new(image_domain: impl Into<String>) -> Self {
        Self {
            image_domain: image_domain.into(),
        }
    }

    fn image_url(&self, path: Option<&Value>) -> Result<Option<String>, PyError> {
        tmdb_image_url(&self.image_domain, path)
    }

    /// `__gen_common_nfo`：标识、简介、演职员、类型、评分、分级、出品公司与国家、时长。
    fn common(&self, media: &MediaInfo, root: &mut Element) -> Result<(), PyError> {
        let tmdb_id = or_text(field(media, "tmdb_id"), "");
        root.add_text("tmdbid", tmdb_id.clone());
        let has_imdb = truthy(field(media, "imdb_id"));
        root.add_text("uniqueid", tmdb_id)
            .set_attr("type", "tmdb")
            .set_attr("default", if has_imdb { "false" } else { "true" });
        if let Some(tvdb) = field(media, "tvdb_id").filter(|v| truthy(Some(v))) {
            root.add_text("tvdbid", py_str(tvdb));
            root.add_text("uniqueid", py_str(tvdb))
                .set_attr("type", "tvdb");
        }
        if let Some(imdb) = field(media, "imdb_id").filter(|v| truthy(Some(v))) {
            root.add_text("imdbid", py_str(imdb));
            root.add_text("uniqueid", py_str(imdb))
                .set_attr("type", "imdb")
                .set_attr("default", "true");
        }
        let overview = cdata_text(field(media, "overview"))?;
        root.add_cdata("plot", overview.clone());
        root.add_cdata("outline", overview);
        for director in items(media, "directors")? {
            let name = or_text(get(&director, "name")?, "");
            let id = or_text(get(&director, "id")?, "");
            root.add_text("director", name).set_attr("tmdbid", id);
        }
        for actor in items(media, "actors")? {
            let name = or_text(get(&actor, "name")?, "");
            let character = get(&actor, "character")?;
            let role = if truthy(character) {
                character
            } else {
                get(&actor, "role")?
            };
            let role = or_text(role, "");
            let id = get(&actor, "id")?;
            let thumb = match get(&actor, "profile_path")? {
                Some(path) if truthy(Some(path)) => self.image_url(Some(path))?,
                _ => None,
            };
            let node = root.add("actor", None);
            node.add_text("name", name);
            node.add_text("type", "Actor");
            node.add_text("role", role);
            node.add_text("tmdbid", or_text(id, ""));
            if let Some(thumb) = thumb {
                node.add_text("thumb", thumb);
            }
            node.add_text(
                "profile",
                format!(
                    "https://www.themoviedb.org/person/{}",
                    py_str(id.unwrap_or(&Value::Null))
                ),
            );
        }
        for genre in iterate_or_empty(field(media, "genres"))? {
            root.add_text("genre", or_text(get(&genre, "name")?, ""));
        }
        root.add_text("rating", or_text(field(media, "vote_average"), "0"));
        if let Some(rating) = field(media, "content_rating").filter(|v| truthy(Some(v))) {
            root.add_text("mpaa", py_str(rating));
        }
        for key in ["production_companies", "production_countries"] {
            let tag = if key == "production_companies" {
                "studio"
            } else {
                "country"
            };
            for entry in iterate_or_empty(field(media, key))? {
                if let Some(name) = get(&entry, "name")?.filter(|v| truthy(Some(v))) {
                    root.add_text(tag, py_str(name));
                }
            }
        }
        if let Some(runtime) = field(media, "runtime").filter(|v| truthy(Some(v))) {
            root.add_text("runtime", py_str(runtime));
        }
        Ok(())
    }

    /// `__gen_movie_nfo_file`。
    pub fn movie(&self, media: &MediaInfo) -> Result<String, PyError> {
        let mut doc = Document::new("movie");
        let root = doc.root();
        self.common(media, root)?;
        add_titles(media, root);
        doc.to_pretty_xml()
    }

    /// `__gen_tv_nfo_file`。
    pub fn tv(&self, media: &MediaInfo) -> Result<String, PyError> {
        let mut doc = Document::new("tvshow");
        let root = doc.root();
        self.common(media, root)?;
        add_titles(media, root);
        root.add_text("season", "-1");
        root.add_text("episode", "-1");
        doc.to_pretty_xml()
    }

    /// `__gen_tv_season_nfo_file`：TMDB 季详情。
    pub fn season(season_info: &Map<String, Value>, season: i64) -> Result<String, PyError> {
        let mut doc = Document::new("season");
        let root = doc.root();
        let overview = cdata_text(present(season_info.get("overview")))?;
        root.add_cdata("plot", overview.clone());
        root.add_cdata("outline", overview);
        let air_date = or_text(present(season_info.get("air_date")), "");
        let name = present(season_info.get("name"));
        let title = if truthy(name) {
            py_str(name.unwrap_or(&Value::Null))
        } else {
            format!("季 {season}")
        };
        root.add_text("title", title);
        root.add_text("premiered", air_date.clone());
        root.add_text("releasedate", air_date.clone());
        root.add_text("year", prefix_chars(&air_date, 4));
        root.add_text("seasonnumber", season.to_string());
        doc.to_pretty_xml()
    }

    /// `__normalize_tmdb_id`：`int(str(value).strip())`，只接受正整数。
    fn normalize_id(value: Option<&Value>) -> Option<i64> {
        let text = py_str(value.unwrap_or(&Value::Null));
        mp_media::text::parse_py_int(&text).filter(|id| *id > 0)
    }

    /// `__gen_tv_episode_nfo_file`：单集详情（缺失时为空对象）；输出的季集号取参数。
    pub fn episode(
        &self,
        episode_info: &Map<String, Value>,
        season: i64,
        episode: i64,
    ) -> Result<String, PyError> {
        let mut doc = Document::new("episodedetails");
        let root = doc.root();
        if let Some(id) = Self::normalize_id(episode_info.get("id")) {
            root.add_text("uniqueid", id.to_string())
                .set_attr("type", "tmdb")
                .set_attr("default", "true");
            root.add_text("tmdbid", id.to_string());
        }
        let air_date = or_text(present(episode_info.get("air_date")), "");
        let name = present(episode_info.get("name"));
        let title = if truthy(name) {
            py_str(name.unwrap_or(&Value::Null))
        } else {
            format!("第 {episode} 集")
        };
        root.add_text("title", title);
        let overview = cdata_text(present(episode_info.get("overview")))?;
        root.add_cdata("plot", overview.clone());
        root.add_cdata("outline", overview);
        root.add_text("aired", air_date.clone());
        root.add_text("year", prefix_chars(&air_date, 4));
        root.add_text("season", season.to_string());
        root.add_text("episode", episode.to_string());
        root.add_text(
            "rating",
            or_text(present(episode_info.get("vote_average")), "0"),
        );
        for director in iterate_or_empty(present(episode_info.get("crew")))? {
            if get(&director, "known_for_department")?.and_then(Value::as_str) == Some("Directing")
            {
                let name = or_text(get(&director, "name")?, "");
                let id = or_text(get(&director, "id")?, "");
                root.add_text("director", name).set_attr("tmdbid", id);
            }
        }
        for actor in iterate_or_empty(present(episode_info.get("guest_stars")))? {
            if get(&actor, "known_for_department")?.and_then(Value::as_str) != Some("Acting") {
                continue;
            }
            let name = or_text(get(&actor, "name")?, "");
            let id = get(&actor, "id")?;
            let thumb = match get(&actor, "profile_path")? {
                Some(path) if truthy(Some(path)) => self.image_url(Some(path))?,
                _ => None,
            };
            let node = root.add("actor", None);
            node.add_text("name", name);
            node.add_text("type", "Actor");
            node.add_text("tmdbid", or_text(id, ""));
            if let Some(thumb) = thumb {
                node.add_text("thumb", thumb);
            }
            node.add_text(
                "profile",
                format!(
                    "https://www.themoviedb.org/person/{}",
                    py_str(id.unwrap_or(&Value::Null))
                ),
            );
        }
        doc.to_pretty_xml()
    }
}

/// 电影与整剧共用的标题、原标题、首映日期与年份。
fn add_titles(media: &MediaInfo, root: &mut Element) {
    root.add_text("title", or_text(field(media, "title"), ""));
    root.add_text("originaltitle", or_text(field(media, "original_title"), ""));
    root.add_text("premiered", or_text(field(media, "release_date"), ""));
    root.add_text("year", or_text(field(media, "year"), ""));
}

/// `__get_episode_detail`：季详情 `episodes` 中 `episode_number` 等于 `episode` 的条目，找不到为空对象。
#[must_use]
pub fn episode_detail(season_info: &Map<String, Value>, episode: i64) -> Map<String, Value> {
    let Some(Value::Array(episodes)) = present(season_info.get("episodes")) else {
        return Map::new();
    };
    episodes
        .iter()
        .filter_map(Value::as_object)
        .find(|item| py_eq_int(item.get("episode_number"), episode))
        .cloned()
        .unwrap_or_default()
}

// -------------------------------------------------------------------------------------------- 豆瓣

/// 豆瓣 NFO 生成器（Python `DoubanScraper.get_metadata_nfo`）：电影、整剧或季。
pub fn douban_nfo(media: &MediaInfo, season: Option<i64>) -> Result<String, PyError> {
    let (tag, kind) = if media.media_type() == Some(MediaType::Movie) {
        ("movie", 0)
    } else if season.is_some() {
        ("season", 2)
    } else {
        ("tvshow", 1)
    };
    let mut doc = Document::new(tag);
    let root = doc.root();
    if kind == 2 {
        let overview = cdata_text(field(media, "overview"))?;
        root.add_cdata("plot", overview.clone());
        root.add_cdata("outline", overview);
        let release = field(media, "release_date");
        root.add_text("title", format!("季 {}", season.unwrap_or_default()));
        root.add_text("premiered", or_text(release, ""));
        root.add_text("releasedate", or_text(release, ""));
        let year = match release {
            Some(value) if truthy(Some(value)) => match value {
                Value::String(text) => prefix_chars(text, 4).to_owned(),
                Value::Array(list) => py_str(&Value::Array(list.iter().take(4).cloned().collect())),
                other => {
                    return Err(PyError::type_error(format!(
                        "'{}' object is not subscriptable",
                        mp_media::text::py_type_name(other)
                    )));
                }
            },
            _ => String::new(),
        };
        root.add_text("year", year);
        root.add_text("seasonnumber", season.unwrap_or_default().to_string());
        return doc.to_pretty_xml();
    }
    let overview = cdata_text(field(media, "overview"))?;
    root.add_cdata("plot", overview.clone());
    root.add_cdata("outline", overview);
    for director in items(media, "directors")? {
        root.add_text("director", or_text(get(&director, "name")?, ""));
    }
    for actor in items(media, "actors")? {
        let Value::Object(map) = &actor else {
            return Err(PyError::no_get(&actor));
        };
        let name = or_text(present(map.get("name")), "");
        let character = present(map.get("character"));
        let role = if truthy(character) {
            character
        } else {
            present(map.get("role"))
        };
        let role = or_text(role, "");
        // `actor.get('avatar', {}).get('normal')`：键缺失时用空字典，显式 None 报错。
        let thumb = match map.get("avatar") {
            None => None,
            Some(avatar) => get(avatar, "normal")?.map(py_str),
        };
        let profile = present(map.get("url")).map(py_str);
        let node = root.add("actor", None);
        node.add_text("name", name);
        node.add_text("type", "Actor");
        node.add_text("role", role);
        node.add("thumb", thumb);
        node.add("profile", profile);
    }
    root.add_text("rating", or_text(field(media, "vote_average"), "0"));
    root.add_text("title", or_text(field(media, "title"), ""));
    root.add_text("year", or_text(field(media, "year"), ""));
    if kind == 1 {
        root.add_text("season", "-1");
        root.add_text("episode", "-1");
    }
    doc.to_pretty_xml()
}

/// 豆瓣图片清单（`DoubanScraper.get_metadata_img`）：只有主海报与背景图。
#[must_use]
pub fn douban_images(
    media: &MediaInfo,
    season: Option<i64>,
    episode: Option<i64>,
) -> Vec<(String, String)> {
    let mut images = Vec::new();
    if season.is_some() || episode.is_some_and(|e| e != 0) {
        return images;
    }
    for (key, name) in [("poster_path", "poster"), ("backdrop_path", "backdrop")] {
        if let Some(url) = field(media, key).filter(|v| truthy(Some(v))) {
            let url = py_str(url);
            let suffix = path_suffix(&url);
            images.push((format!("{name}{suffix}"), url));
        }
    }
    images
}

/// `Path(text).suffix`（Python 3.14，按 `/` 分段）。
#[must_use]
pub fn path_suffix(text: &str) -> String {
    let name = mp_storage::pathutil::name(text);
    mp_storage::pathutil::suffix(name)
        .to_string_lossy()
        .into_owned()
}

// ------------------------------------------------------------------------------------------- 通用

/// `MediaScraperHelper._media_identity`：`IMDb` 单集用季信息中的单集 ID（没有时为 `None`）。
fn helper_identity(
    media: &MediaInfo,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<(Option<String>, Option<Value>), PyError> {
    let source = media.media_source().map(str::to_owned);
    if source.as_deref() == Some("imdb")
        && let (Some(season), Some(episode)) = (season, episode)
    {
        for detail in items(media, "season_info")? {
            if !py_eq_int(get(&detail, "season_number")?, season) {
                continue;
            }
            for item in iterate_or_empty(get(&detail, "episodes")?)? {
                if py_eq_int(get(&item, "episode_number")?, episode) {
                    return Ok((source, get(&item, "id")?.cloned()));
                }
            }
        }
        return Ok((source, None));
    }
    Ok((source, media.get("media_id").cloned()))
}

/// `name if isinstance(x, dict) else str(x)` 的名称取值。
fn entry_name(entry: &Value) -> Option<String> {
    let name = match entry {
        Value::Object(map) => present(map.get("name")).cloned(),
        other => Some(Value::String(py_str(other))),
    };
    name.filter(|v| truthy(Some(v))).map(|v| py_str(&v))
}

/// `MediaScraperHelper._append_common_nodes`。
fn helper_common(
    media: &MediaInfo,
    root: &mut Element,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<(), PyError> {
    root.add_text("title", or_text(field(media, "title"), ""));
    root.add_text("originaltitle", or_text(field(media, "original_title"), ""));
    root.add_text("year", or_text(field(media, "year"), ""));
    root.add_text("premiered", or_text(field(media, "release_date"), ""));
    root.add_text("rating", or_text(field(media, "vote_average"), "0"));
    let overview = cdata_text(field(media, "overview"))?;
    root.add_cdata("plot", overview.clone());
    root.add_cdata("outline", overview);
    let (source, media_id) = helper_identity(media, season, episode)?;
    if let (Some(source), Some(id)) = (source.filter(|s| !s.is_empty()), media_id)
        && truthy(Some(&id))
    {
        root.add_text("uniqueid", py_str(&id))
            .set_attr("type", source)
            .set_attr("default", "true");
    }
    for (key, tag) in [
        ("genres", "genre"),
        ("production_companies", "studio"),
        ("directors", "director"),
    ] {
        for entry in iterate_or_empty(field(media, key))? {
            if let Some(name) = entry_name(&entry) {
                root.add_text(tag, name);
            }
        }
    }
    for actor in iterate_or_empty(field(media, "actors"))? {
        let Value::Object(map) = &actor else {
            continue;
        };
        let name = or_text(present(map.get("name")), "");
        let character = present(map.get("character"));
        let role = if truthy(character) {
            character
        } else {
            present(map.get("role"))
        };
        let role = or_text(role, "");
        let avatar = [map.get("avatar"), map.get("images")]
            .into_iter()
            .flatten()
            .find(|v| truthy(Some(v)));
        let node = root.add("actor", None);
        node.add_text("name", name);
        node.add_text("role", role);
        match avatar {
            None => {
                node.add_text("thumb", "");
            }
            Some(Value::Object(avatar)) => {
                let thumb = ["large", "medium", "normal"]
                    .into_iter()
                    .map(|key| present(avatar.get(key)))
                    .find(|v| truthy(*v))
                    .flatten();
                node.add_text("thumb", or_text(thumb, ""));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// `MediaScraperHelper.get_metadata_nfo`：电影、单集（季集号都给出）、季或整剧。
pub fn helper_nfo(
    media: &MediaInfo,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<String, PyError> {
    if media.media_type() == Some(MediaType::Movie) {
        let mut doc = Document::new("movie");
        helper_common(media, doc.root(), None, None)?;
        return doc.to_pretty_xml();
    }
    match (season, episode) {
        (Some(season), Some(episode)) => {
            let mut doc = Document::new("episodedetails");
            let root = doc.root();
            helper_common(media, root, Some(season), Some(episode))?;
            root.add_text("season", season.to_string());
            root.add_text("episode", episode.to_string());
            root.add_text("showtitle", or_text(field(media, "title"), ""));
            doc.to_pretty_xml()
        }
        (Some(season), None) => {
            let mut doc = Document::new("season");
            let root = doc.root();
            helper_common(media, root, None, None)?;
            root.add_text("seasonnumber", season.to_string());
            doc.to_pretty_xml()
        }
        _ => {
            let mut doc = Document::new("tvshow");
            let root = doc.root();
            helper_common(media, root, None, None)?;
            root.add_text("season", "-1");
            root.add_text("episode", "-1");
            doc.to_pretty_xml()
        }
    }
}

/// `MediaScraperHelper._image_extension`：URL 路径后缀（小写），不是 jpg/jpeg/png/webp 时用 `.jpg`。
fn helper_extension(url: &str) -> String {
    let suffix = path_suffix(&crate::layout::url_path(url)).to_lowercase();
    if matches!(suffix.as_str(), ".jpg" | ".jpeg" | ".png" | ".webp") {
        suffix
    } else {
        ".jpg".to_owned()
    }
}

/// `MediaScraperHelper.get_metadata_img`：主海报与背景图（季或集时为空）。
#[must_use]
pub fn helper_images(
    media: &MediaInfo,
    season: Option<i64>,
    episode: Option<i64>,
) -> Vec<(String, String)> {
    let mut images = Vec::new();
    if season.is_some() || episode.is_some() {
        return images;
    }
    for (key, name) in [("poster_path", "poster"), ("backdrop_path", "backdrop")] {
        if let Some(url) = field(media, key).filter(|v| truthy(Some(v))) {
            let url = py_str(url);
            images.push((format!("{name}{}", helper_extension(&url)), url));
        }
    }
    images
}
