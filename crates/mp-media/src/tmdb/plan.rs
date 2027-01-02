//! 名称匹配的纯决策部分（Python `TmdbApi` 中不做 I/O 的静态方法与生成器）。
//!
//! 每个函数对应一条 Python 规则，I/O（搜索与详情请求）由 [`super::api::TmdbApi`] 驱动。

use mp_meta::MediaType;
use serde_json::Value;

use super::error::TmdbError;
use crate::text::{
    Record, contains_chinese, get_str, invalid_int_message, parse_py_int, prefix_chars, py_strip,
    remove_punctuation, str_or, truthy,
};

/// 媒体类型在结果字典中的取值（Python `MediaType.value`）。
///
/// 注意合集是 `系列`（Python `MediaType.COLLECTION`）。
#[must_use]
pub fn media_type_value(media_type: MediaType) -> &'static str {
    media_type.as_str()
}

/// 结果字典中的媒体类型取值还原为枚举（只识别 [`media_type_value`] 产生的取值）。
#[must_use]
pub fn media_type_of(value: Option<&Value>) -> Option<MediaType> {
    MediaType::from_zh(value.and_then(Value::as_str)?)
}

/// 设置结果的 `media_type`（已有该键时原位替换，否则追加到末尾，与 Python 字典一致）。
pub fn set_media_type(record: &mut Record, media_type: MediaType) {
    record.insert(
        "media_type".to_owned(),
        Value::String(media_type_value(media_type).to_owned()),
    );
}

/// `__compare_names`：去标点、空白后不区分大小写比较；`tmdb_names` 可为字符串或字符串数组。
///
/// 数组中的非字符串元素视为不相符（Python 会抛 `TypeError`）。
#[must_use]
pub fn compare_names(file_name: &str, tmdb_names: Option<&Value>) -> bool {
    if file_name.is_empty() || !truthy(tmdb_names) {
        return false;
    }
    let Some(tmdb_names) = tmdb_names else {
        return false;
    };
    let names: Vec<&Value> = match tmdb_names {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    let file_name = remove_punctuation(file_name).to_uppercase();
    names
        .into_iter()
        .filter_map(Value::as_str)
        .any(|name| py_strip(&remove_punctuation(name)).to_uppercase() == file_name)
}

/// `_generate_year_range`：`[year, year+1, year-1]`；年份为空时只有 `[year]`。
pub fn generate_year_range(year: Option<&str>) -> Result<Vec<Option<String>>, TmdbError> {
    let mut range = vec![year.map(str::to_owned)];
    if let Some(year) = year.filter(|year| !year.is_empty()) {
        let value =
            parse_py_int(year).ok_or_else(|| TmdbError::value_error(invalid_int_message(year)))?;
        range.push(Some((value + 1).to_string()));
        range.push(Some((value - 1).to_string()));
    }
    Ok(range)
}

/// 匹配步骤的查询目标（Python `_MatchTarget`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchTarget {
    /// 按名称与年份查询电影
    MovieName,
    /// 按名称与年份查询电视剧
    TvName,
    /// 按名称与目标季年份查询电视剧
    TvSeason,
}

impl MatchTarget {
    /// Python 枚举取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MovieName => "movie_name",
            Self::TvName => "tv_name",
            Self::TvSeason => "tv_season",
        }
    }
}

/// 单步匹配计划（Python `_MatchStep`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchStep {
    /// 查询目标
    pub target: MatchTarget,
    /// 本轮年份（季匹配时为季年份）
    pub year: Option<String>,
}

/// `TmdbApi._build_match_plan`：非剧集按电影年份范围；剧集有季年份与季号时先做季匹配，
/// 再按剧集年份范围。
pub fn build_match_plan(
    mtype: MediaType,
    year: Option<&str>,
    season_year: Option<&str>,
    season_number: Option<i64>,
) -> Result<Vec<MatchStep>, TmdbError> {
    let years = generate_year_range(year)?;
    if mtype != MediaType::Tv {
        return Ok(years
            .into_iter()
            .map(|year| MatchStep {
                target: MatchTarget::MovieName,
                year,
            })
            .collect());
    }
    let mut steps = Vec::new();
    if let Some(season_year) = season_year.filter(|year| !year.is_empty())
        && season_number.is_some()
    {
        steps.push(MatchStep {
            target: MatchTarget::TvSeason,
            year: Some(season_year.to_owned()),
        });
    }
    steps.extend(years.into_iter().map(|year| MatchStep {
        target: MatchTarget::TvName,
        year,
    }));
    Ok(steps)
}

/// 候选计划（Python `_CandidatePlan`）。
#[derive(Debug, Clone, Default)]
pub struct CandidatePlan {
    /// 无需详情即可命中的候选
    pub direct: Option<Record>,
    /// 需要补充详情检查别名的候选（按尝试顺序）
    pub aliases: Vec<Record>,
    /// 标题直达但年份与软年份不符的备选
    pub demoted: Option<Record>,
}

fn title_fields(mtype: MediaType) -> [&'static str; 2] {
    if mtype == MediaType::Movie {
        ["title", "original_title"]
    } else {
        ["name", "original_name"]
    }
}

/// `_title_matches`：标题或原标题相符。
#[must_use]
pub fn title_matches(name: &str, candidate: &Record, mtype: MediaType) -> bool {
    title_fields(mtype)
        .iter()
        .any(|field| compare_names(name, candidate.get(*field)))
}

/// `_alias_matches`：详情的别名或译名（`names`）相符。
#[must_use]
pub fn alias_matches(name: &str, candidate: Option<&Record>) -> bool {
    candidate.is_some_and(|candidate| {
        !candidate.is_empty() && compare_names(name, candidate.get("names"))
    })
}

fn year_of<'a>(item: &'a Record, field: &str) -> &'a str {
    prefix_chars(str_or(item, field, ""), 4)
}

fn sort_by_date_desc(items: &mut [Record], field: &str) {
    items.sort_by(|a, b| str_or(b, field, "0000-00-00").cmp(str_or(a, field, "0000-00-00")));
}

/// `_build_name_candidate_plan`：按日期倒序；硬年份过滤，或软年份排序与降级。
#[must_use]
pub fn build_name_candidate_plan(
    name: &str,
    mtype: MediaType,
    items: Vec<Record>,
    year: Option<&str>,
    soft_year: Option<&str>,
) -> CandidatePlan {
    let field = if mtype == MediaType::Movie {
        "release_date"
    } else {
        "first_air_date"
    };
    let mut candidates = items;
    sort_by_date_desc(&mut candidates, field);
    if let Some(year) = year.filter(|year| !year.is_empty()) {
        candidates.retain(|item| year_of(item, field) == year);
        let direct = candidates
            .iter()
            .find(|item| title_matches(name, item, mtype))
            .cloned();
        return CandidatePlan {
            direct,
            aliases: candidates,
            demoted: None,
        };
    }
    if let Some(soft_year) = soft_year.filter(|year| !year.is_empty()) {
        candidates.sort_by_key(|item| year_of(item, field) != soft_year);
        let direct = candidates
            .iter()
            .filter(|item| year_of(item, field) == soft_year)
            .find(|item| title_matches(name, item, mtype))
            .cloned();
        let demoted = candidates
            .iter()
            .filter(|item| year_of(item, field) != soft_year)
            .find(|item| title_matches(name, item, mtype))
            .cloned();
        return CandidatePlan {
            direct,
            aliases: candidates,
            demoted,
        };
    }
    let direct = candidates
        .iter()
        .find(|item| title_matches(name, item, mtype))
        .cloned();
    CandidatePlan {
        direct,
        aliases: candidates,
        demoted: None,
    }
}

/// `_candidate_media_type`：多类型结果中可查询详情的类型。
#[must_use]
pub fn candidate_media_type(candidate: &Record) -> Option<MediaType> {
    match get_str(candidate, "media_type")? {
        "电影" | "movie" => Some(MediaType::Movie),
        "电视剧" | "tv" => Some(MediaType::Tv),
        _ => None,
    }
}

/// `_build_multi_candidate_plan`：电影在前、同类按日期倒序，取第一个标题相符的候选。
#[must_use]
pub fn build_multi_candidate_plan(name: &str, multis: Vec<Record>) -> CandidatePlan {
    let key = |item: &Record| {
        let prefix = if get_str(item, "media_type") == Some("movie") {
            "1"
        } else {
            "0"
        };
        let date = [
            get_str(item, "release_date"),
            get_str(item, "first_air_date"),
        ]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .unwrap_or("0000-00-00");
        format!("{prefix}{date}")
    };
    let mut candidates = multis;
    candidates.sort_by_cached_key(|item| std::cmp::Reverse(key(item)));
    let direct = candidates
        .iter()
        .find(|item| {
            candidate_media_type(item).is_some_and(|mtype| title_matches(name, item, mtype))
        })
        .cloned();
    CandidatePlan {
        direct,
        aliases: candidates,
        demoted: None,
    }
}

/// `_build_season_candidate_plan`：按首播日期倒序；标题相符且首播年份等于季年份的候选直达。
#[must_use]
pub fn build_season_candidate_plan(
    name: &str,
    tvs: Vec<Record>,
    season_year: &str,
) -> CandidatePlan {
    let mut candidates = tvs;
    sort_by_date_desc(&mut candidates, "first_air_date");
    let direct = candidates
        .iter()
        .find(|item| {
            title_matches(name, item, MediaType::Tv)
                && year_of(item, "first_air_date") == season_year
        })
        .cloned();
    CandidatePlan {
        direct,
        aliases: candidates,
        demoted: None,
    }
}

/// JSON 数值与整数相等（Python `==`，含 `2.0 == 2`；布尔值不参与）。
fn json_eq_int(value: Option<&Value>, expected: i64) -> bool {
    match value {
        Some(Value::Number(number)) => match number.as_i64() {
            Some(int) => int == expected,
            #[allow(clippy::cast_precision_loss)]
            None => number.as_f64() == Some(expected as f64),
        },
        _ => false,
    }
}

/// `^\d{4}-\d{2}-\d{2}$`（`re.match`，`$` 允许末尾一个换行）。
fn is_date(value: &str) -> bool {
    let value = value.strip_suffix('\n').unwrap_or(value);
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// `_season_year_matches`：剧集组优先（按 `order` 找季，首集播出日期的年份），否则看详情 `seasons`。
#[must_use]
pub fn season_year_matches(
    tv_info: &Record,
    season_year: &str,
    season_number: i64,
    group_seasons: &[Value],
) -> bool {
    if !group_seasons.is_empty() {
        for group_season in group_seasons.iter().filter_map(Value::as_object) {
            if !json_eq_int(group_season.get("order"), season_number) {
                continue;
            }
            let Some(Value::Array(episodes)) = group_season.get("episodes") else {
                continue;
            };
            let Some(first) = episodes.first().and_then(Value::as_object) else {
                continue;
            };
            if let Some(air_date) = get_str(first, "air_date")
                && is_date(air_date)
            {
                return prefix_chars(air_date, 4) == season_year;
            }
        }
        return false;
    }
    let Some(Value::Array(seasons)) = tv_info.get("seasons") else {
        return false;
    };
    seasons
        .iter()
        .filter_map(Value::as_object)
        .filter(|season| json_eq_int(season.get("season_number"), season_number))
        .any(|season| year_of(season, "air_date") == season_year)
}

/// `_season_candidate_matches`：标题或别名相符，且首播年份或目标季年份等于季年份。
#[must_use]
pub fn season_candidate_matches(
    name: &str,
    candidate: Option<&Record>,
    season_year: &str,
    season_number: i64,
    group_seasons: &[Value],
) -> bool {
    let Some(candidate) = candidate.filter(|candidate| !candidate.is_empty()) else {
        return false;
    };
    if !(title_matches(name, candidate, MediaType::Tv) || alias_matches(name, Some(candidate))) {
        return false;
    }
    year_of(candidate, "first_air_date") == season_year
        || season_year_matches(candidate, season_year, season_number, group_seasons)
}

/// `_convert_media_type`：多类型结果的 `media_type` 不是枚举取值时转换（`movie` 为电影，其余为电视剧）。
pub fn convert_media_type(record: &mut Record) {
    if record.is_empty() || media_type_of(record.get("media_type")).is_some() {
        return;
    }
    let media_type = if get_str(record, "media_type") == Some("movie") {
        MediaType::Movie
    } else {
        MediaType::Tv
    };
    set_media_type(record, media_type);
}

/// `_normalize_imdb_id`：去首尾空白、转小写，须为 `tt` 加数字。
#[must_use]
pub fn normalize_imdb_id(imdb_id: Option<&str>) -> Option<String> {
    let value = py_strip(imdb_id.unwrap_or("")).to_lowercase();
    let digits = value.strip_prefix("tt")?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(value)
}

/// `/find` 解析出的目标（Python `_ImdbFindTarget`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImdbFindTarget {
    /// 电影或电视剧
    pub mtype: MediaType,
    /// TMDB 标识
    pub tmdbid: i64,
    /// 剧集季号
    pub season: Option<i64>,
}

fn extract_find_target(
    items: Option<&Value>,
    mtype: MediaType,
    id_key: &str,
    explicit_season: Option<i64>,
    read_item_season: bool,
) -> Option<ImdbFindTarget> {
    let Some(Value::Array(items)) = items else {
        return None;
    };
    for item in items.iter().filter_map(Value::as_object) {
        let Some(tmdbid) = item
            .get(id_key)
            .and_then(Value::as_i64)
            .filter(|id| *id > 0)
        else {
            continue;
        };
        if mtype != MediaType::Tv {
            return Some(ImdbFindTarget {
                mtype,
                tmdbid,
                season: None,
            });
        }
        let mut season = explicit_season;
        if season.is_none() && read_item_season {
            season = item
                .get("season_number")
                .and_then(Value::as_i64)
                .filter(|season| *season >= 0);
        }
        return Some(ImdbFindTarget {
            mtype: MediaType::Tv,
            tmdbid,
            season,
        });
    }
    None
}

/// `_select_imdb_find_target`：限定电影只采信 `movie_results`；限定剧集依次回退
/// `tv_results`、`tv_season_results`、`tv_episode_results`；未限定且两者都命中时仅在有季号时取剧集。
#[must_use]
pub fn select_imdb_find_target(
    found: &Value,
    mtype: Option<MediaType>,
    season_number: Option<i64>,
) -> Option<ImdbFindTarget> {
    let found = found.as_object()?;
    let movie_target = extract_find_target(
        found.get("movie_results"),
        MediaType::Movie,
        "id",
        None,
        false,
    );
    if mtype == Some(MediaType::Movie) {
        return movie_target;
    }
    let tv_target = extract_find_target(
        found.get("tv_results"),
        MediaType::Tv,
        "id",
        season_number,
        false,
    )
    .or_else(|| {
        extract_find_target(
            found.get("tv_season_results"),
            MediaType::Tv,
            "show_id",
            season_number,
            true,
        )
    })
    .or_else(|| {
        extract_find_target(
            found.get("tv_episode_results"),
            MediaType::Tv,
            "show_id",
            season_number,
            true,
        )
    });
    match mtype {
        Some(MediaType::Tv) => tv_target,
        Some(MediaType::Movie | MediaType::Collection) => None,
        None | Some(MediaType::Unknown) => match (movie_target, tv_target) {
            (Some(_), Some(tv)) => season_number.is_some().then_some(tv),
            (movie, tv) => tv.or(movie),
        },
    }
}

/// `__get_names`：电影取 `alternative_titles.titles[].title` 与 `translations[].data.title`，
/// 剧集取 `alternative_titles.results[].title` 与 `translations[].data.name`，去重保序。
#[must_use]
pub fn collect_names(info: &Record) -> Vec<String> {
    if info.is_empty() {
        return Vec::new();
    }
    let is_movie = media_type_of(info.get("media_type")) == Some(MediaType::Movie);
    let (alt_key, data_key) = if is_movie {
        ("titles", "title")
    } else {
        ("results", "name")
    };
    let mut names: Vec<String> = Vec::new();
    let mut push = |value: Option<&Value>| {
        if let Some(title) = value
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            && !names.iter().any(|name| name == title)
        {
            names.push(title.to_owned());
        }
    };
    for alternative in nested_list(info, "alternative_titles", alt_key) {
        push(alternative.get("title"));
    }
    for translation in nested_list(info, "translations", "translations") {
        push(
            translation
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| data.get(data_key)),
        );
    }
    names
}

/// `info[outer][inner]` 中的对象数组（缺失或类型不符时为空）。
pub(crate) fn nested_list<'a>(info: &'a Record, outer: &str, inner: &str) -> Vec<&'a Record> {
    info.get(outer)
        .and_then(Value::as_object)
        .and_then(|value| value.get(inner))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

/// `__get_content_rating`：电影取各地区第一个发行日期的分级，剧集取 `content_ratings`；CN 优先，其次 US。
#[must_use]
pub fn content_rating(info: &Record) -> Value {
    let mut ratings: Vec<(String, Value)> = Vec::new();
    let mut set = |region: &str, value: &Value| {
        if let Some(entry) = ratings.iter_mut().find(|(key, _)| key == region) {
            entry.1 = value.clone();
        } else {
            ratings.push((region.to_owned(), value.clone()));
        }
    };
    let release_results = info
        .get("release_dates")
        .and_then(Value::as_object)
        .and_then(|value| value.get("results"));
    if truthy(release_results) {
        for item in release_results
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let Some(region) = get_str(item, "iso_3166_1").filter(|region| !region.is_empty())
            else {
                continue;
            };
            let Some(first) = item
                .get("release_dates")
                .and_then(Value::as_array)
                .and_then(|dates| dates.first())
                .and_then(Value::as_object)
            else {
                continue;
            };
            if let Some(certification) = first
                .get("certification")
                .filter(|value| truthy(Some(value)))
            {
                set(region, certification);
            }
        }
    } else {
        for item in nested_list(info, "content_ratings", "results") {
            let Some(region) = get_str(item, "iso_3166_1").filter(|region| !region.is_empty())
            else {
                continue;
            };
            if let Some(rating) = item.get("rating").filter(|value| truthy(Some(value))) {
                set(region, rating);
            }
        }
    }
    let lookup = |region: &str| {
        ratings
            .iter()
            .find(|(key, _)| key == region)
            .map(|(_, value)| value.clone())
    };
    lookup("CN")
        .filter(|value| truthy(Some(value)))
        .or_else(|| lookup("US"))
        .unwrap_or(Value::Null)
}

/// 译名中指定地区的标题（`__get_tmdb_lang_title`）：取第一个该地区的译名，标题不是字符串时为 `None`。
fn lang_title(info: &Record, region: &str, is_movie: bool) -> Option<String> {
    let field = if is_movie { "title" } else { "name" };
    nested_list(info, "translations", "translations")
        .into_iter()
        .find(|translation| get_str(translation, "iso_3166_1") == Some(region))
        .and_then(|translation| {
            translation
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| get_str(data, field))
                .map(str::to_owned)
        })
}

/// `__update_tmdbinfo_extra_title`：补充 `en_title`、`hk_title`、`tw_title`、`sg_title`。
pub fn update_extra_title(info: &mut Record) {
    let is_movie = media_type_of(info.get("media_type")) == Some(MediaType::Movie);
    let org_title = info
        .get(if is_movie {
            "original_title"
        } else {
            "original_name"
        })
        .cloned()
        .unwrap_or(Value::Null);
    let en_title = if get_str(info, "original_language") == Some("en") {
        org_title.clone()
    } else {
        lang_title(info, "US", is_movie)
            .filter(|title| !title.is_empty())
            .map_or_else(|| org_title.clone(), Value::String)
    };
    let hk_title = lang_title(info, "HK", is_movie).map_or(Value::Null, Value::String);
    let tw_title = lang_title(info, "TW", is_movie).map_or(Value::Null, Value::String);
    let sg_title = lang_title(info, "SG", is_movie)
        .filter(|title| !title.is_empty())
        .map_or(org_title, Value::String);
    info.insert("en_title".to_owned(), en_title);
    info.insert("hk_title".to_owned(), hk_title);
    info.insert("tw_title".to_owned(), tw_title);
    info.insert("sg_title".to_owned(), sg_title);
}

/// 某个地区的正式中文译名。
fn translated_chinese_title(info: &Record, region: &str, is_movie: bool) -> Option<String> {
    let field = if is_movie { "title" } else { "name" };
    nested_list(info, "translations", "translations")
        .into_iter()
        .filter(|item| get_str(item, "iso_3166_1") == Some(region))
        .filter(|item| get_str(item, "iso_639_1") == Some("zh"))
        .filter_map(|item| item.get("data").and_then(Value::as_object))
        .filter_map(|data| get_str(data, field).map(py_strip))
        .find(|title| contains_chinese(title))
        .map(str::to_owned)
}

/// 标题不含中文时的中文名：依次取大陆、新加坡的正式译名，简体原名，大陆的简体别名，新加坡名（官方 d5a8267cb；原版只看
/// 别名与新加坡名，常取到别名里的俗称）。
fn chinese_fallback(
    info: &Record,
    is_movie: bool,
    to_hans: &dyn Fn(&str) -> String,
) -> Option<String> {
    let simplified = |title: &str| {
        let title = py_strip(title);
        (contains_chinese(title) && to_hans(title) == title).then(|| title.to_owned())
    };
    let (original, alternatives) = if is_movie {
        ("original_title", "titles")
    } else {
        ("original_name", "results")
    };
    translated_chinese_title(info, "CN", is_movie)
        .or_else(|| translated_chinese_title(info, "SG", is_movie))
        .or_else(|| get_str(info, original).and_then(simplified))
        .or_else(|| {
            nested_list(info, "alternative_titles", alternatives)
                .into_iter()
                .filter(|item| get_str(item, "iso_3166_1") == Some("CN"))
                .find_map(|item| get_str(item, "title").and_then(simplified))
        })
        .or_else(|| {
            let title = get_str(info, "sg_title").map(py_strip)?;
            contains_chinese(title).then(|| title.to_owned())
        })
}

/// `__update_tmdbinfo_cn_title`：标题不含中文时换成中文名，找不到就不动。
pub fn update_cn_title(info: &mut Record, to_hans: &dyn Fn(&str) -> String) {
    let is_movie = media_type_of(info.get("media_type")) == Some(MediaType::Movie);
    let title_key = if is_movie { "title" } else { "name" };
    if contains_chinese(get_str(info, title_key).unwrap_or("")) {
        return;
    }
    if let Some(title) = chinese_fallback(info, is_movie, to_hans) {
        info.insert(title_key.to_owned(), Value::String(title));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn year_range() {
        assert_eq!(
            generate_year_range(Some("0001")).unwrap(),
            vec![Some("0001".into()), Some("2".into()), Some("0".into())]
        );
        assert_eq!(
            generate_year_range(Some("")).unwrap(),
            vec![Some(String::new())]
        );
        assert_eq!(
            generate_year_range(Some("x")).unwrap_err().python_class(),
            "ValueError"
        );
    }

    #[test]
    fn compare() {
        assert!(compare_names("A.B.C", Some(&json!("abc"))));
        assert!(!compare_names("Tom & Jerry", Some(&json!("Tom and Jerry"))));
        assert!(compare_names("Ⅱ", Some(&json!(["x", "ⅱ"]))));
        assert!(!compare_names("x", Some(&json!([]))));
    }

    #[test]
    fn imdb_normalization() {
        assert_eq!(
            normalize_imdb_id(Some(" TT0137523 ")).as_deref(),
            Some("tt0137523")
        );
        assert_eq!(normalize_imdb_id(Some("tt")), None);
        assert_eq!(normalize_imdb_id(None), None);
    }

    #[test]
    fn chinese_titles_prefer_official_translations() {
        // 繁体一律当作转换后会变。
        let to_hans = |text: &str| text.replace('門', "门");
        let titled = |title: &str, original: &str, translations: Value, aliases: Value| {
            let mut info = json!({
                "media_type": "电影",
                "title": title,
                "original_title": original,
                "translations": {"translations": translations},
                "alternative_titles": {"titles": aliases},
                "sg_title": "新名",
            })
            .as_object()
            .unwrap()
            .clone();
            update_cn_title(&mut info, &to_hans);
            info["title"].as_str().unwrap().to_owned()
        };
        let translated = |region: &str, language: &str, title: &str| json!({"iso_3166_1": region, "iso_639_1": language, "data": {"title": title}});
        let alias = json!([{"iso_3166_1": "CN", "title": "俗称"}]);
        let official = json!([
            translated("SG", "zh", "新加坡名"),
            translated("CN", "bo", "藏文"),
            translated("CN", "zh", " 正式名 "),
        ]);
        assert_eq!(titled("中文", "x", official.clone(), alias.clone()), "中文");
        assert_eq!(titled("Title", "x", official, alias.clone()), "正式名");
        let singapore = json!([translated("SG", "zh", "新加坡名")]);
        assert_eq!(titled("Title", "x", singapore, alias.clone()), "新加坡名");
        assert_eq!(titled("Title", "原名", json!([]), alias.clone()), "原名");
        assert_eq!(titled("Title", "原名門", json!([]), alias), "俗称");
        assert_eq!(titled("Title", "x", json!([]), json!([])), "新名");
    }
}
