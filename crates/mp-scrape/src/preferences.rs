//! 图片偏好（系统配置 `ScrapingArtwork`，官方 v3.4.2 的 1eab25af3）：首选来源、文件命名、季图片保存位置与筛选偏好。
//!
//! 没有设置的类型沿用原来的规则：来源按模块先后（Fanart、TMDB、豆瓣），命名跟随来源并写别名，季图片按
//! `SCRAP_SEASON_IMAGE_TO_ROOT` 决定是否另存到剧集根目录。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use mp_media::artwork::{BackdropSize, CandidateFilter};
use mp_storage::pathutil;
use serde_json::{Map, Value, json};

use crate::layout::path_stem;
use crate::policy::{ScrapingMetadata, ScrapingTarget};
use crate::sources::ImageMap;

/// 可以指定来源的图片类型。
const SOURCE_KINDS: &[&str] = &[
    "movie_poster",
    "movie_backdrop",
    "movie_logo",
    "tv_poster",
    "tv_backdrop",
    "tv_logo",
    "season_poster",
];

/// 各类图片可选的文件名；`source` 为跟随来源，`video` 为视频文件名。
const NAMES: &[(&str, &[&str])] = &[
    (
        "movie_poster",
        &[
            "poster",
            "folder",
            "cover",
            "movie",
            "video",
            "video-poster",
        ],
    ),
    (
        "movie_backdrop",
        &[
            "source",
            "backdrop",
            "fanart",
            "video-backdrop",
            "video-fanart",
        ],
    ),
    (
        "movie_logo",
        &[
            "source",
            "logo",
            "clearlogo",
            "video-logo",
            "video-clearlogo",
        ],
    ),
    ("movie_banner", &["banner", "video-banner"]),
    (
        "movie_thumb",
        &[
            "source",
            "thumb",
            "landscape",
            "video-thumb",
            "video-landscape",
        ],
    ),
    ("movie_clearart", &["clearart", "video-clearart"]),
    (
        "movie_disc",
        &["source", "disc", "cdart", "video-disc", "video-cdart"],
    ),
    ("tv_poster", &["poster", "folder", "cover"]),
    ("tv_backdrop", &["source", "backdrop", "fanart"]),
    ("tv_logo", &["source", "logo", "clearlogo"]),
    ("tv_thumb", &["source", "thumb", "landscape"]),
    ("season_poster", &["poster", "folder", "cover"]),
    ("season_banner", &["banner"]),
    ("season_thumb", &["thumb", "landscape"]),
    ("season_backdrop", &["backdrop", "fanart"]),
    ("episode_thumb", &["video", "video-thumb"]),
];

/// 可以指定保存位置的季图片类型。
const LOCATION_KINDS: &[&str] = &[
    "season_poster",
    "season_banner",
    "season_thumb",
    "season_backdrop",
];

/// 图片偏好。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtworkPreferences {
    sources: HashMap<String, String>,
    names: HashMap<String, Vec<String>>,
    season_locations: HashMap<String, Vec<String>>,
    /// 电影与整剧的候选图筛选
    pub filter: CandidateFilter,
}

impl ArtworkPreferences {
    /// 校验并读取配置；空值为默认。
    ///
    /// # Errors
    ///
    /// 有不认识的字段或取值，返回可以给用户看的说明。
    pub fn parse(value: &Value) -> Result<Self, String> {
        let mut found = Self::default();
        for (section, value) in object(value, "图片偏好")? {
            match section.as_str() {
                "sources" => {
                    for (kind, source) in object(value, section)? {
                        let source = one_of(source, &["themoviedb", "fanart"], kind)?;
                        known(kind, SOURCE_KINDS)?;
                        found.sources.insert(kind.clone(), source);
                    }
                }
                "names" => {
                    for (kind, names) in object(value, section)? {
                        let allowed = NAMES
                            .iter()
                            .find(|(name, _)| name == kind)
                            .ok_or_else(|| format!("图片偏好不认识 {kind}"))?;
                        let names = options(names, allowed.1, kind)?;
                        if names.len() > 1 && names.iter().any(|name| name == "source") {
                            return Err(format!("{kind}：跟随来源不能与其他文件名同时使用"));
                        }
                        found.names.insert(kind.clone(), names);
                    }
                }
                "season_locations" => {
                    for (kind, places) in object(value, section)? {
                        known(kind, LOCATION_KINDS)?;
                        let places = options(places, &["season", "root"], kind)?;
                        found.season_locations.insert(kind.clone(), places);
                    }
                }
                "preferences" => found.filter = filter(object(value, section)?)?,
                other => return Err(format!("图片偏好不认识 {other}")),
            }
        }
        Ok(found)
    }

    /// 首选 `source` 的图片类型（去掉层级前缀）。
    #[must_use]
    pub fn kinds_from(&self, source: &str, target: &str) -> Vec<String> {
        self.sources
            .iter()
            .filter(|(_, preferred)| *preferred == source)
            .filter_map(|(kind, _)| Some(kind.strip_prefix(target)?.strip_prefix('_')?.to_owned()))
            .collect()
    }

    /// 是否会改变图片清单的取法；只设了命名或位置时不会。
    #[must_use]
    pub fn affects_selection(&self) -> bool {
        !self.sources.is_empty()
            || !self.filter.is_default()
            || self.names.values().any(|names| follows_source(names))
    }

    /// 某类图片指定的文件名；独立的 4K 背景图（`background`）不受影响。
    #[must_use]
    pub fn names(
        &self,
        target: ScrapingTarget,
        metadata: ScrapingMetadata,
        image_name: &str,
    ) -> Option<&[String]> {
        let (_, stem) = split_season(&path_stem(image_name).to_lowercase());
        if matches!(
            stem.as_str(),
            "background" | "show4kbackground" | "movie4kbackground"
        ) {
            return None;
        }
        self.names
            .get(&kind_key(target, metadata))
            .map(Vec::as_slice)
    }

    /// 某类季图片指定的保存位置：季目录、剧集根目录。
    #[must_use]
    pub fn season_places(&self, metadata: ScrapingMetadata) -> Option<(bool, bool)> {
        let places = self
            .season_locations
            .get(&kind_key(ScrapingTarget::Season, metadata))?;
        let has = |place: &str| places.iter().any(|item| item == place);
        Some((has("season"), has("root")))
    }

    /// 合并各来源的图片：先按来源先后保留，再用首选来源替换同一类图片（`select_artwork`）。
    ///
    /// `target` 为 `movie`、`tv`、`season` 或 `episode`；`providers` 为来源标识与图片清单，按先后排列。
    #[must_use]
    pub fn select(
        &self,
        providers: Vec<(&str, ImageMap)>,
        target: &str,
        season: Option<i64>,
    ) -> ImageMap {
        let mut selected: indexmap::IndexMap<(String, Option<i64>), (String, String)> =
            indexmap::IndexMap::new();
        let mut settled = Vec::new();
        for (source, images) in providers {
            for (filename, url) in images {
                if url.trim().is_empty() {
                    continue;
                }
                let slot = slot(&filename, target, season);
                let preferred = self.sources.get(&slot.0);
                let single = self
                    .names
                    .get(&slot.0)
                    .is_some_and(|names| follows_source(names));
                if preferred.is_none() && !single {
                    let key = (filename.clone(), None);
                    selected.entry(key).or_insert((filename, url));
                } else if preferred.is_some_and(|preferred| preferred == source)
                    && !settled.contains(&slot)
                {
                    settled.push(slot.clone());
                    selected.insert(slot, (filename, url));
                } else {
                    selected.entry(slot).or_insert((filename, url));
                }
            }
        }
        selected.into_values().collect()
    }
}

fn follows_source(names: &[String]) -> bool {
    names == ["source"]
}

fn object<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>, String> {
    static EMPTY: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
    match value {
        Value::Null => Ok(&EMPTY),
        Value::Object(fields) => Ok(fields),
        _ => Err(format!("{name} 应为对象")),
    }
}

fn known(kind: &str, kinds: &[&str]) -> Result<(), String> {
    if kinds.contains(&kind) {
        Ok(())
    } else {
        Err(format!("图片偏好不认识 {kind}"))
    }
}

fn one_of(value: &Value, allowed: &[&str], name: &str) -> Result<String, String> {
    value
        .as_str()
        .filter(|text| allowed.contains(text))
        .map(str::to_owned)
        .ok_or_else(|| format!("{name} 只能是 {}", allowed.join("、")))
}

/// 去重后的非空选项。
fn options(value: &Value, allowed: &[&str], name: &str) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = Vec::new();
    for item in value.as_array().into_iter().flatten() {
        let item = one_of(item, allowed, name)?;
        if !found.contains(&item) {
            found.push(item);
        }
    }
    if found.is_empty() {
        return Err(format!("{name} 至少要选一项"));
    }
    Ok(found)
}

fn filter(fields: &Map<String, Value>) -> Result<CandidateFilter, String> {
    let mut filter = CandidateFilter::default();
    for (name, value) in fields {
        match name.as_str() {
            "poster_resolution" => {
                filter.largest_poster = one_of(value, &["default", "high"], name)? == "high";
            }
            "backdrop_resolution" => {
                filter.backdrop = match one_of(value, &["default", "1080p", "4k"], name)?.as_str() {
                    "1080p" => Some(BackdropSize::FullHd),
                    "4k" => Some(BackdropSize::Uhd),
                    _ => None,
                };
            }
            "textless_backdrop" => {
                filter.textless_backdrop = value
                    .as_bool()
                    .ok_or_else(|| format!("{name} 只能是 true 或 false"))?;
            }
            other => return Err(format!("图片偏好不认识 {other}")),
        }
    }
    Ok(filter)
}

/// 写回配置的形式：去掉重复的选项，其余原样。
///
/// # Errors
///
/// 同 [`ArtworkPreferences::parse`]。
pub fn normalized(value: &Value) -> Result<Value, String> {
    let found = ArtworkPreferences::parse(value)?;
    let mut value = value.clone();
    if value.is_null() {
        value = json!({});
    }
    for (section, saved) in [
        ("names", &found.names),
        ("season_locations", &found.season_locations),
    ] {
        let fields = value.get_mut(section).and_then(Value::as_object_mut);
        for (kind, options) in fields.into_iter().flatten() {
            if let Some(saved) = saved.get(kind) {
                *options = json!(saved);
            }
        }
    }
    Ok(value)
}

/// 缩略图与横版缩略图共用一项设置。
fn kind_key(target: ScrapingTarget, metadata: ScrapingMetadata) -> String {
    let kind = match metadata {
        ScrapingMetadata::Landscape => ScrapingMetadata::Thumb,
        other => other,
    };
    format!("{}_{}", target.name(), kind.name()).to_lowercase()
}

/// 拆出文件名里的季号与图片类型，特别篇为第 0 季；没有季前缀时季号为 `None`。
#[must_use]
pub fn split_season(stem: &str) -> (Option<i64>, String) {
    let parsed = stem.strip_prefix("season").and_then(|rest| {
        let (number, kind) = if let Some(kind) = rest.strip_prefix("-specials-") {
            (0, kind)
        } else {
            let (number, kind) = rest.split_once('-')?;
            let digits = number.bytes().all(|byte| byte.is_ascii_digit());
            (number.parse().ok().filter(|_| digits)?, kind)
        };
        (!kind.is_empty()).then(|| (Some(number), kind.to_owned()))
    });
    parsed.unwrap_or_else(|| (None, stem.to_owned()))
}

/// 剧集根目录里季图片的文件名前缀。
#[must_use]
pub fn season_prefix(season: i64) -> String {
    if season == 0 {
        "season-specials-".to_owned()
    } else {
        format!("season{season:02}-")
    }
}

/// 图片所属的设置键与季号。
fn slot(filename: &str, target: &str, season: Option<i64>) -> (String, Option<i64>) {
    let (number, stem) = split_season(&path_stem(filename).to_lowercase());
    let (target, season) = match number {
        Some(number) => ("season", Some(number)),
        None => (target, season),
    };
    let kind = match stem.as_str() {
        "fanart" => "backdrop",
        "clearlogo" => "logo",
        "landscape" => "thumb",
        "cdart" => "disc",
        other => other,
    };
    (format!("{target}_{kind}"), season)
}

/// 按指定的文件名展开同目录的写入路径；`video` 换成各视频的文件名，跳过不能做文件名的（`artwork_paths`）。
#[must_use]
pub fn named_paths(path: &Path, names: &[String], video_stems: &[String]) -> Vec<PathBuf> {
    if follows_source(names) {
        return vec![path.to_owned()];
    }
    let mut stems: Vec<String> = Vec::new();
    for name in names {
        match name.strip_prefix("video") {
            Some(suffix) => {
                stems.extend(video_stems.iter().map(|stem| format!("{stem}{suffix}")));
            }
            None => stems.push(name.clone()),
        }
    }
    let suffix = pathutil::suffix(pathutil::name(path));
    stems
        .into_iter()
        .filter(|stem| !matches!(stem.as_str(), "" | "." | ".."))
        .filter(|stem| !stem.contains(['/', '\\', ':', '\0']))
        .filter_map(|stem| pathutil::with_name(path, format!("{stem}{}", suffix.to_string_lossy())))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;

    fn images(items: &[(&str, &str)]) -> ImageMap {
        items
            .iter()
            .map(|(name, url)| ((*name).to_owned(), (*url).to_owned()))
            .collect()
    }

    fn chosen(
        preferences: &Value,
        target: &str,
        season: Option<i64>,
        providers: [&[(&str, &str)]; 2],
    ) -> Vec<(String, String)> {
        let preferences = ArtworkPreferences::parse(preferences).unwrap();
        let [fanart, tmdb] = providers.map(images);
        preferences
            .select(
                vec![("fanart", fanart), ("themoviedb", tmdb)],
                target,
                season,
            )
            .into_iter()
            .collect()
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        images(items).into_iter().collect()
    }

    #[test]
    fn preferred_source_replaces_the_same_kind() {
        let fanart = [
            ("poster.jpg", "f-poster"),
            ("fanart.png", "f-back"),
            ("logo.png", "f-logo"),
        ];
        let tmdb = [("poster.png", "t-poster"), ("backdrop.jpg", "t-back")];
        // 没有设置时按文件名先到先得。
        assert_eq!(
            chosen(&json!({}), "movie", None, [&fanart, &tmdb]),
            pairs(&[
                ("poster.jpg", "f-poster"),
                ("fanart.png", "f-back"),
                ("logo.png", "f-logo"),
                ("poster.png", "t-poster"),
                ("backdrop.jpg", "t-back"),
            ])
        );
        let prefer = json!({"sources": {"movie_poster": "themoviedb", "movie_logo": "themoviedb",
            "tv_backdrop": "themoviedb"}, "names": {"movie_backdrop": ["source"]}});
        // 首选来源没有标志时用另一个来源的；背景图跟随来源时只留一张。
        assert_eq!(
            chosen(&prefer, "movie", None, [&fanart, &tmdb]),
            pairs(&[
                ("poster.png", "t-poster"),
                ("fanart.png", "f-back"),
                ("logo.png", "f-logo"),
            ])
        );
        let season = json!({"sources": {"season_poster": "themoviedb"}});
        assert_eq!(
            chosen(
                &season,
                "season",
                Some(1),
                [
                    &[("season01-poster.jpg", "f"), ("season01-thumb.jpg", "ft")],
                    &[("season01-poster.jpg", "t")]
                ]
            ),
            pairs(&[("season01-poster.jpg", "t"), ("season01-thumb.jpg", "ft")])
        );
    }

    #[test]
    fn invalid_settings_are_explained() {
        for bad in [
            json!([]),
            json!({"other": {}}),
            json!({"sources": {"movie_poster": "douban"}}),
            json!({"sources": {"movie_banner": "fanart"}}),
            json!({"names": {"movie_poster": []}}),
            json!({"names": {"movie_logo": ["source", "logo"]}}),
            json!({"names": {"tv_poster": ["video"]}}),
            json!({"season_locations": {"season_poster": ["home"]}}),
            json!({"preferences": {"textless_backdrop": "yes"}}),
            json!({"preferences": {"poster_resolution": "4k"}}),
        ] {
            assert!(ArtworkPreferences::parse(&bad).is_err(), "{bad}");
        }
        let value = json!({"names": {"movie_poster": ["video", "poster", "video"]}});
        assert_eq!(
            normalized(&value).unwrap(),
            json!({"names": {"movie_poster": ["video", "poster"]}})
        );
        assert_eq!(normalized(&Value::Null).unwrap(), json!({}));
    }

    #[test]
    fn names_expand_beside_the_source_path() {
        let expand = |names: &[&str], videos: &[&str]| -> Vec<String> {
            let names: Vec<String> = names.iter().map(|&name| name.to_owned()).collect();
            let videos: Vec<String> = videos.iter().map(|&name| name.to_owned()).collect();
            named_paths(Path::new("/m/Film/poster.jpg"), &names, &videos)
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(expand(&["source"], &[]), ["/m/Film/poster.jpg"]);
        assert_eq!(
            expand(&["folder", "video", "video-poster"], &["Film.2024", "a:b"]),
            [
                "/m/Film/folder.jpg",
                "/m/Film/Film.2024.jpg",
                "/m/Film/Film.2024-poster.jpg",
            ]
        );
    }

    #[test]
    fn season_names_split() {
        assert_eq!(split_season("season01-poster"), (Some(1), "poster".into()));
        assert_eq!(
            split_season("season-specials-thumb"),
            (Some(0), "thumb".into())
        );
        for plain in ["poster", "seasonposter", "season1", "season-poster"] {
            assert_eq!(split_season(plain), (None, plain.to_owned()));
        }
        assert_eq!(season_prefix(0), "season-specials-");
        assert_eq!(season_prefix(3), "season03-");
    }
}
