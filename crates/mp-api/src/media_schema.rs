//! 媒体查询接口的响应模型（Python `app/schemas/context.py`、`app/schemas/tmdb.py`）。
//!
//! `FastAPI` 用响应模型重新校验处理函数的返回值：多余字段丢弃、缺少的字段补缺省值、数值按 pydantic 宽松模式转换，
//! 无法转换时整个请求为 500。这里按字段表做同样的校验与投影，字段顺序与模型声明一致。

use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use mp_recognize::identity::{normalize_source, py_strip};
use serde_json::{Map, Number, Value, json};

/// 校验失败的字段与原因（只进日志）。
type SchemaResult<T> = Result<T, String>;

/// 字段类型。
#[derive(Clone, Copy)]
enum Kind {
    Str,
    Int,
    Float,
    Bool,
    /// `int | str`：已是其中一种时原样保留，否则按整数宽松转换
    IntOrStr,
    /// 任意 JSON 值
    Json,
    /// JSON 对象，内容不再细分
    Object,
    /// 元素类型相同的列表
    List(&'static Kind),
    /// 键为整数的字典
    IntKeyed(&'static Kind),
    Model(&'static [Field]),
    /// `MediaCredit | str`
    CreditOrStr,
    /// `str | MediaImageSet`
    StrOrImages,
    /// `MediaEpisodeGroup | MediaSeason`
    GroupOrSeason,
}

/// 字段缺失时的取值，同时决定是否接受 `null`。
#[derive(Clone, Copy)]
enum Absent {
    /// 可空，缺省 `null`
    Null,
    /// 可空，另有缺省值
    Or(Literal),
    /// 不可空，有缺省值
    Strict(Literal),
    /// 必填且不可空
    Required,
}

/// 缺省值。
#[derive(Clone, Copy)]
enum Literal {
    False,
    Zero,
    One,
    ZeroFloat,
    Empty,
    List,
    Dict,
}

impl Literal {
    fn value(self) -> Value {
        match self {
            Self::False => json!(false),
            Self::Zero => json!(0),
            Self::One => json!(1),
            Self::ZeroFloat => json!(0.0),
            Self::Empty => json!(""),
            Self::List => json!([]),
            Self::Dict => json!({}),
        }
    }
}

type Field = (&'static str, Kind, Absent);

const EMPTY_LIST: Absent = Absent::Or(Literal::List);
const STRICT_LIST: Absent = Absent::Strict(Literal::List);
const STRINGS: Kind = Kind::List(&Kind::Str);

const IMAGES: &[Field] = &[
    ("large", Kind::Str, Absent::Null),
    ("common", Kind::Str, Absent::Null),
    ("medium", Kind::Str, Absent::Null),
    ("normal", Kind::Str, Absent::Null),
    ("small", Kind::Str, Absent::Null),
    ("grid", Kind::Str, Absent::Null),
];

const CREDIT: &[Field] = &[
    ("id", Kind::IntOrStr, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("original_name", Kind::Str, Absent::Null),
    ("character", Kind::Str, Absent::Null),
    ("type", Kind::IntOrStr, Absent::Null),
    ("gender", Kind::IntOrStr, Absent::Null),
    ("adult", Kind::Bool, Absent::Null),
    ("known_for_department", Kind::Str, Absent::Null),
    ("profile_path", Kind::Str, Absent::Null),
    ("credit_id", Kind::Str, Absent::Null),
    ("cast_id", Kind::Int, Absent::Null),
    ("order", Kind::Int, Absent::Null),
    ("department", Kind::Str, Absent::Null),
    ("job", Kind::Str, Absent::Null),
    ("popularity", Kind::Float, Absent::Null),
    ("roles", STRINGS, STRICT_LIST),
    ("title", Kind::Str, Absent::Null),
    ("url", Kind::Str, Absent::Null),
    ("uri", Kind::Str, Absent::Null),
    ("sharing_url", Kind::Str, Absent::Null),
    ("avatar", Kind::StrOrImages, Absent::Null),
    ("images", Kind::Model(IMAGES), Absent::Null),
    ("latin_name", Kind::Str, Absent::Null),
    ("career", STRINGS, STRICT_LIST),
    ("relation", Kind::Str, Absent::Null),
    ("user", Kind::Json, Absent::Null),
];

const GENRE: &[Field] = &[
    ("id", Kind::IntOrStr, Absent::Null),
    ("name", Kind::Str, Absent::Null),
];

const COMPANY: &[Field] = &[
    ("id", Kind::IntOrStr, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("logo_path", Kind::Str, Absent::Null),
    ("origin_country", Kind::Str, Absent::Null),
];

const COUNTRY: &[Field] = &[
    ("id", Kind::IntOrStr, Absent::Null),
    ("iso_3166_1", Kind::Str, Absent::Null),
    ("name", Kind::Str, Absent::Null),
];

const LANGUAGE: &[Field] = &[
    ("english_name", Kind::Str, Absent::Null),
    ("iso_639_1", Kind::Str, Absent::Null),
    ("name", Kind::Str, Absent::Null),
];

const RELEASE_DATE: &[Field] = &[
    ("date", Kind::Str, Absent::Required),
    ("iso_code", Kind::Str, Absent::Null),
    ("note", Kind::Str, Absent::Null),
    ("type", Kind::Int, Absent::Null),
];

const EPISODE: &[Field] = &[
    ("id", Kind::Int, Absent::Null),
    ("air_date", Kind::Str, Absent::Null),
    ("episode_number", Kind::Int, Absent::Null),
    ("episode_type", Kind::Str, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("overview", Kind::Str, Absent::Null),
    ("production_code", Kind::Str, Absent::Null),
    ("runtime", Kind::Int, Absent::Null),
    ("season_number", Kind::Int, Absent::Null),
    ("show_id", Kind::Int, Absent::Null),
    ("still_path", Kind::Str, Absent::Null),
    ("vote_average", Kind::Float, Absent::Null),
    ("vote_count", Kind::Int, Absent::Null),
];

const SEASON: &[Field] = &[
    ("id", Kind::IntOrStr, Absent::Null),
    ("air_date", Kind::Str, Absent::Null),
    ("episode_count", Kind::Int, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("overview", Kind::Str, Absent::Null),
    ("poster_path", Kind::Str, Absent::Null),
    ("season_number", Kind::Int, Absent::Null),
    ("vote_average", Kind::Float, Absent::Null),
    ("order", Kind::Int, Absent::Null),
    ("locked", Kind::Bool, Absent::Null),
    ("episodes", Kind::List(&Kind::Model(EPISODE)), STRICT_LIST),
];

/// `TmdbSeason`：接口从 TMDB 详情取季信息时先收窄到这些字段。
const TMDB_SEASON: &[Field] = &[
    ("air_date", Kind::Str, Absent::Null),
    ("episode_count", Kind::Int, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("overview", Kind::Str, Absent::Null),
    ("poster_path", Kind::Str, Absent::Null),
    ("season_number", Kind::Int, Absent::Null),
    ("vote_average", Kind::Float, Absent::Null),
];

/// `TmdbEpisodeCredit` 的字段，另接各自的字段。
macro_rules! episode_credit {
    ($($field:expr),+ $(,)?) => {
        &[
            ("adult", Kind::Bool, Absent::Null),
            ("gender", Kind::Int, Absent::Null),
            ("id", Kind::Int, Absent::Null),
            ("known_for_department", Kind::Str, Absent::Null),
            ("name", Kind::Str, Absent::Null),
            ("original_name", Kind::Str, Absent::Null),
            ("popularity", Kind::Float, Absent::Null),
            ("profile_path", Kind::Str, Absent::Null),
            ("credit_id", Kind::Str, Absent::Null),
            $($field),+
        ]
    };
}

const EPISODE_CREW: &[Field] = episode_credit![
    ("department", Kind::Str, Absent::Null),
    ("job", Kind::Str, Absent::Null),
];

const EPISODE_GUEST_STAR: &[Field] = episode_credit![
    ("character", Kind::Str, Absent::Null),
    ("order", Kind::Int, Absent::Null),
];

/// `TmdbEpisode`。
const TMDB_EPISODE: &[Field] = &[
    ("air_date", Kind::Str, Absent::Null),
    ("episode_number", Kind::Int, Absent::Null),
    ("episode_type", Kind::Str, Absent::Null),
    ("id", Kind::Int, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("overview", Kind::Str, Absent::Null),
    ("runtime", Kind::Int, Absent::Null),
    ("season_number", Kind::Int, Absent::Null),
    ("still_path", Kind::Str, Absent::Null),
    ("vote_average", Kind::Float, Absent::Null),
    ("crew", Kind::List(&Kind::Model(EPISODE_CREW)), EMPTY_LIST),
    (
        "guest_stars",
        Kind::List(&Kind::Model(EPISODE_GUEST_STAR)),
        EMPTY_LIST,
    ),
];

const RECOGNITION_CACHE_ITEM: &[Field] = &[
    ("key", Kind::Str, Absent::Required),
    ("tmdb_id", Kind::Int, Absent::Strict(Literal::Zero)),
    ("title", Kind::Str, Absent::Strict(Literal::Empty)),
    ("year", Kind::IntOrStr, Absent::Strict(Literal::Empty)),
    ("media_type", Kind::Str, Absent::Strict(Literal::Empty)),
    ("poster_path", Kind::Str, Absent::Strict(Literal::Empty)),
    ("backdrop_path", Kind::Str, Absent::Strict(Literal::Empty)),
];

/// `TmdbRecognitionCacheData`；各字段都由接口给出。
const RECOGNITION_CACHE: &[Field] = &[
    ("count", Kind::Int, Absent::Required),
    ("recognized", Kind::Int, Absent::Required),
    ("unrecognized", Kind::Int, Absent::Required),
    ("shared_recognized", Kind::Int, Absent::Required),
    ("shared_recognize_enabled", Kind::Bool, Absent::Required),
    (
        "data",
        Kind::List(&Kind::Model(RECOGNITION_CACHE_ITEM)),
        Absent::Required,
    ),
];

const GROUP_NETWORK: &[Field] = &[
    ("id", Kind::Int, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("logo_path", Kind::Str, Absent::Null),
    ("origin_country", Kind::Str, Absent::Null),
];

const EPISODE_GROUP: &[Field] = &[
    ("description", Kind::Str, Absent::Strict(Literal::Empty)),
    ("episode_count", Kind::Int, Absent::Strict(Literal::Zero)),
    ("group_count", Kind::Int, Absent::Strict(Literal::Zero)),
    ("id", Kind::Str, Absent::Required),
    ("name", Kind::Str, Absent::Required),
    ("network", Kind::Model(GROUP_NETWORK), Absent::Null),
    ("type", Kind::Int, Absent::Required),
];

const MEDIA: &[Field] = &[
    ("media_source", Kind::Str, Absent::Null),
    ("scrape_source", Kind::Str, Absent::Null),
    ("type", Kind::Str, Absent::Null),
    ("title", Kind::Str, Absent::Null),
    ("en_title", Kind::Str, Absent::Null),
    ("hk_title", Kind::Str, Absent::Null),
    ("tw_title", Kind::Str, Absent::Null),
    ("sg_title", Kind::Str, Absent::Null),
    ("year", Kind::Str, Absent::Null),
    ("title_year", Kind::Str, Absent::Null),
    ("season", Kind::Int, Absent::Null),
    ("tmdb_id", Kind::Int, Absent::Null),
    ("imdb_id", Kind::Str, Absent::Null),
    ("tvdb_id", Kind::Int, Absent::Null),
    ("douban_id", Kind::Str, Absent::Null),
    ("bangumi_id", Kind::Int, Absent::Null),
    ("anilist_id", Kind::Int, Absent::Null),
    ("anidb_id", Kind::Int, Absent::Null),
    ("collection_id", Kind::Int, Absent::Null),
    ("media_id", Kind::Str, Absent::Null),
    ("original_language", Kind::Str, Absent::Null),
    ("original_title", Kind::Str, Absent::Null),
    ("release_date", Kind::Str, Absent::Null),
    ("backdrop_path", Kind::Str, Absent::Null),
    ("poster_path", Kind::Str, Absent::Null),
    ("logo_path", Kind::Str, Absent::Null),
    ("logo_language", Kind::Str, Absent::Null),
    ("vote_average", Kind::Float, Absent::Or(Literal::ZeroFloat)),
    ("overview", Kind::Str, Absent::Null),
    ("library_category", Kind::Str, Absent::Or(Literal::Empty)),
    ("metadata_category", Kind::Str, Absent::Or(Literal::Empty)),
    ("classification", Kind::Object, Absent::Null),
    (
        "classification_facts",
        Kind::Object,
        Absent::Strict(Literal::Dict),
    ),
    ("category", Kind::Str, Absent::Or(Literal::Empty)),
    (
        "seasons",
        Kind::IntKeyed(&Kind::List(&Kind::Int)),
        Absent::Or(Literal::Dict),
    ),
    ("season_info", Kind::List(&Kind::Model(SEASON)), EMPTY_LIST),
    (
        "season_years",
        Kind::IntKeyed(&Kind::Str),
        Absent::Or(Literal::Dict),
    ),
    ("names", STRINGS, EMPTY_LIST),
    ("actors", Kind::List(&Kind::CreditOrStr), EMPTY_LIST),
    ("directors", Kind::List(&Kind::CreditOrStr), EMPTY_LIST),
    ("detail_link", Kind::Str, Absent::Null),
    ("adult", Kind::Bool, Absent::Or(Literal::False)),
    ("created_by", Kind::List(&Kind::Model(CREDIT)), EMPTY_LIST),
    ("episode_run_time", Kind::List(&Kind::Int), EMPTY_LIST),
    ("genres", Kind::List(&Kind::Model(GENRE)), EMPTY_LIST),
    ("first_air_date", Kind::Str, Absent::Null),
    ("homepage", Kind::Str, Absent::Null),
    ("languages", STRINGS, EMPTY_LIST),
    ("last_air_date", Kind::Str, Absent::Null),
    ("networks", Kind::List(&Kind::Model(COMPANY)), EMPTY_LIST),
    ("number_of_episodes", Kind::Int, Absent::Or(Literal::Zero)),
    ("number_of_seasons", Kind::Int, Absent::Or(Literal::Zero)),
    ("origin_country", STRINGS, EMPTY_LIST),
    ("original_name", Kind::Str, Absent::Null),
    (
        "production_companies",
        Kind::List(&Kind::Model(COMPANY)),
        EMPTY_LIST,
    ),
    (
        "production_countries",
        Kind::List(&Kind::Model(COUNTRY)),
        EMPTY_LIST,
    ),
    (
        "spoken_languages",
        Kind::List(&Kind::Model(LANGUAGE)),
        EMPTY_LIST,
    ),
    (
        "release_dates",
        Kind::List(&Kind::Model(RELEASE_DATE)),
        STRICT_LIST,
    ),
    ("status", Kind::Str, Absent::Null),
    ("tagline", Kind::Str, Absent::Null),
    ("genre_ids", Kind::List(&Kind::IntOrStr), EMPTY_LIST),
    ("vote_count", Kind::Int, Absent::Or(Literal::Zero)),
    ("popularity", Kind::Float, Absent::Or(Literal::ZeroFloat)),
    ("runtime", Kind::Int, Absent::Null),
    ("next_episode_to_air", Kind::Model(EPISODE), Absent::Null),
    ("content_rating", Kind::Str, Absent::Null),
    (
        "episode_groups",
        Kind::List(&Kind::GroupOrSeason),
        EMPTY_LIST,
    ),
    ("episode_group", Kind::Str, Absent::Null),
    ("tmdb_info", Kind::Object, Absent::Null),
    ("douban_info", Kind::Object, Absent::Null),
];

/// 媒体身份的两个字段，由 [`identity`] 成对校验。
const IDENTITY: [Field; 2] = [
    ("media_source", Kind::Str, Absent::Null),
    ("media_id", Kind::Str, Absent::Null),
];

const META: &[Field] = &[
    ("isfile", Kind::Bool, Absent::Or(Literal::False)),
    ("org_string", Kind::Str, Absent::Null),
    ("title", Kind::Str, Absent::Null),
    ("subtitle", Kind::Str, Absent::Null),
    ("type", Kind::Str, Absent::Null),
    ("name", Kind::Str, Absent::Null),
    ("cn_name", Kind::Str, Absent::Null),
    ("en_name", Kind::Str, Absent::Null),
    ("year", Kind::Str, Absent::Null),
    ("total_season", Kind::Int, Absent::Or(Literal::Zero)),
    ("begin_season", Kind::Int, Absent::Null),
    ("end_season", Kind::Int, Absent::Null),
    ("total_episode", Kind::Int, Absent::Or(Literal::Zero)),
    ("begin_episode", Kind::Int, Absent::Null),
    ("end_episode", Kind::Int, Absent::Null),
    ("season_episode", Kind::Str, Absent::Null),
    ("episode_list", Kind::List(&Kind::Int), EMPTY_LIST),
    ("part", Kind::Str, Absent::Null),
    ("content_variant", Kind::Str, Absent::Null),
    ("resource_type", Kind::Str, Absent::Null),
    ("resource_effect", Kind::Str, Absent::Null),
    ("resource_pix", Kind::Str, Absent::Null),
    ("resource_team", Kind::Str, Absent::Null),
    ("video_encode", Kind::Str, Absent::Null),
    ("audio_encode", Kind::Str, Absent::Null),
    ("edition", Kind::Str, Absent::Null),
    ("web_source", Kind::Str, Absent::Null),
    ("apply_words", STRINGS, Absent::Null),
    ("episode_group", Kind::Str, Absent::Null),
    IDENTITY[0],
    IDENTITY[1],
];

const TORRENT: &[Field] = &[
    ("site", Kind::Int, Absent::Null),
    ("site_name", Kind::Str, Absent::Null),
    ("site_cookie", Kind::Str, Absent::Null),
    ("site_ua", Kind::Str, Absent::Null),
    ("site_proxy", Kind::Bool, Absent::Or(Literal::False)),
    ("site_order", Kind::Int, Absent::Or(Literal::Zero)),
    ("site_downloader", Kind::Str, Absent::Null),
    ("title", Kind::Str, Absent::Null),
    ("description", Kind::Str, Absent::Null),
    IDENTITY[0],
    IDENTITY[1],
    ("enclosure", Kind::Str, Absent::Null),
    ("page_url", Kind::Str, Absent::Null),
    ("size", Kind::Float, Absent::Or(Literal::ZeroFloat)),
    ("seeders", Kind::Int, Absent::Or(Literal::Zero)),
    ("peers", Kind::Int, Absent::Or(Literal::Zero)),
    ("grabs", Kind::Int, Absent::Or(Literal::Zero)),
    ("pubdate", Kind::Str, Absent::Null),
    ("date_elapsed", Kind::Str, Absent::Null),
    ("freedate", Kind::Str, Absent::Null),
    ("uploadvolumefactor", Kind::Float, Absent::Null),
    ("downloadvolumefactor", Kind::Float, Absent::Null),
    ("hit_and_run", Kind::Bool, Absent::Or(Literal::False)),
    ("labels", STRINGS, EMPTY_LIST),
    ("pri_order", Kind::Int, Absent::Or(Literal::Zero)),
    ("category", Kind::Str, Absent::Null),
    ("volume_factor", Kind::Str, Absent::Null),
    ("freedate_diff", Kind::Str, Absent::Null),
];

const PERSON: &[Field] = &[
    ("source", Kind::Str, Absent::Null),
    ("id", Kind::IntOrStr, Absent::Null),
    ("type", Kind::IntOrStr, Absent::Or(Literal::One)),
    ("name", Kind::Str, Absent::Null),
    ("character", Kind::Str, Absent::Null),
    ("images", Kind::Model(IMAGES), Absent::Null),
    ("profile_path", Kind::Str, Absent::Null),
    ("gender", Kind::IntOrStr, Absent::Null),
    ("original_name", Kind::Str, Absent::Null),
    ("credit_id", Kind::Str, Absent::Null),
    ("also_known_as", STRINGS, EMPTY_LIST),
    ("birthday", Kind::Str, Absent::Null),
    ("deathday", Kind::Str, Absent::Null),
    ("imdb_id", Kind::Str, Absent::Null),
    ("known_for_department", Kind::Str, Absent::Null),
    ("place_of_birth", Kind::Str, Absent::Null),
    ("popularity", Kind::Float, Absent::Null),
    ("biography", Kind::Str, Absent::Null),
    ("roles", STRINGS, EMPTY_LIST),
    ("title", Kind::Str, Absent::Null),
    ("url", Kind::Str, Absent::Null),
    ("avatar", Kind::StrOrImages, Absent::Null),
    ("latin_name", Kind::Str, Absent::Null),
    ("career", STRINGS, EMPTY_LIST),
    ("relation", Kind::Str, Absent::Null),
];

/// 一次校验的统计，供联合类型选择更合适的模型：设置的字段数（含嵌套模型），以及是否用到宽松转换。
#[derive(Default, Clone, Copy)]
struct Stats {
    fields: usize,
    lax: bool,
}

impl Stats {
    fn add(&mut self, other: Self) {
        self.fields += other.fields;
        self.lax |= other.lax;
    }
}

fn mismatch(expected: &str, value: &Value) -> String {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "布尔",
        Value::Number(_) => "数字",
        Value::String(_) => "字符串",
        Value::Array(_) => "列表",
        Value::Object(_) => "对象",
    };
    format!("应为{expected}，得到{kind}")
}

fn int(value: &Value, stats: &mut Stats) -> SchemaResult<Value> {
    if value.is_i64() || value.is_u64() {
        return Ok(value.clone());
    }
    stats.lax = true;
    match mp_auth::lax::optional_int(Some(value)) {
        Ok(Some(number)) => Ok(json!(number)),
        _ => Err(mismatch("整数", value)),
    }
}

fn float(value: &Value, stats: &mut Stats) -> SchemaResult<Value> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    stats.lax |= !value.is_number();
    number
        .and_then(Number::from_f64)
        .map(Value::Number)
        .ok_or_else(|| mismatch("数值", value))
}

fn convert(kind: Kind, value: &Value, stats: &mut Stats) -> SchemaResult<Value> {
    match kind {
        Kind::Json => Ok(value.clone()),
        Kind::Object if value.is_object() => Ok(value.clone()),
        Kind::Object => Err(mismatch("对象", value)),
        Kind::Str | Kind::IntOrStr | Kind::CreditOrStr | Kind::StrOrImages if value.is_string() => {
            Ok(value.clone())
        }
        Kind::Str => Err(mismatch("字符串", value)),
        Kind::Int | Kind::IntOrStr => int(value, stats),
        Kind::Float => float(value, stats),
        Kind::Bool => {
            stats.lax |= !value.is_boolean();
            mp_auth::lax::lax_bool(value)
                .map(Value::Bool)
                .map_err(|_| mismatch("布尔", value))
        }
        Kind::List(item) => {
            let items = value.as_array().ok_or_else(|| mismatch("列表", value))?;
            items
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    convert(*item, value, stats).map_err(|error| format!("{index}.{error}"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        Kind::IntKeyed(item) => {
            let entries = value.as_object().ok_or_else(|| mismatch("对象", value))?;
            let mut out = Map::new();
            for (key, value) in entries {
                let number = int(&Value::from(key.as_str()), &mut Stats::default())
                    .map_err(|error| format!("{key}.{error}"))?;
                let value =
                    convert(*item, value, stats).map_err(|error| format!("{key}.{error}"))?;
                out.insert(number.to_string(), value);
            }
            Ok(Value::Object(out))
        }
        Kind::Model(fields) => model(fields, value, stats),
        Kind::CreditOrStr => model(CREDIT, value, stats),
        Kind::StrOrImages => model(IMAGES, value, stats),
        Kind::GroupOrSeason => group_or_season(value, stats),
    }
}

/// 两个模型都有效时取设置字段更多的，其次取没有用到宽松转换的，再其次取剧集组。
fn group_or_season(value: &Value, stats: &mut Stats) -> SchemaResult<Value> {
    let attempt = |fields| {
        let mut stats = Stats::default();
        model(fields, value, &mut stats).map(|value| (value, stats))
    };
    let (value, chosen) = match (attempt(EPISODE_GROUP), attempt(SEASON)) {
        (Ok(group), Ok(season)) => {
            let rank = |stats: Stats| (stats.fields, !stats.lax);
            if rank(season.1) > rank(group.1) {
                season
            } else {
                group
            }
        }
        (Ok(group), Err(_)) => group,
        (Err(_), season) => season?,
    };
    stats.add(chosen);
    Ok(value)
}

fn model(fields: &[Field], value: &Value, stats: &mut Stats) -> SchemaResult<Value> {
    let object = value.as_object().ok_or_else(|| mismatch("对象", value))?;
    let mut out = Map::new();
    for (name, kind, absent) in fields {
        let item = match (object.get(*name), absent) {
            (None, Absent::Required) => return Err(format!("{name}.缺少必填字段")),
            (None, Absent::Null) => Value::Null,
            (None, Absent::Or(default) | Absent::Strict(default)) => default.value(),
            (Some(Value::Null), Absent::Null | Absent::Or(_)) => {
                stats.fields += 1;
                Value::Null
            }
            (Some(value), _) => {
                stats.fields += 1;
                convert(*kind, value, stats).map_err(|error| format!("{name}.{error}"))?
            }
        };
        out.insert((*name).to_owned(), item);
    }
    Ok(Value::Object(out))
}

/// 模型没有任何输入时的取值（`MediaInfo()`）。
#[must_use]
pub fn empty_media() -> Value {
    let fields = MEDIA.iter().map(|(name, _, absent)| {
        let value = match absent {
            Absent::Or(default) | Absent::Strict(default) => default.value(),
            Absent::Null | Absent::Required => Value::Null,
        };
        ((*name).to_owned(), value)
    });
    Value::Object(fields.collect())
}

/// `MediaInfo` 响应：媒体信息的 `to_dict()` 经响应模型校验。
///
/// # Errors
///
/// 字段类型不符，或来源与标识没有成对出现；Python 对应请求为 500。
pub fn media(media: &MediaInfo) -> SchemaResult<Value> {
    let mut data = media.to_dict();
    let empty = |value: Option<&Value>| {
        matches!(value, None | Some(Value::Null)) || value == Some(&json!(""))
    };
    if empty(data.get("library_category")) {
        let category = data
            .get("category")
            .filter(|value| mp_auth::lax::py_truthy(value))
            .cloned()
            .unwrap_or_else(|| json!(""));
        data.insert("library_category".into(), category);
    }
    data.insert("category".into(), data["library_category"].clone());
    with_identity(model(MEDIA, &Value::Object(data), &mut Stats::default())?)
}

/// 规范化模型里的媒体来源与标识；两者必须成对出现。
fn with_identity(mut out: Value) -> SchemaResult<Value> {
    let source = match &out["media_source"] {
        Value::String(source) => Some(
            normalize_source(source).ok_or_else(|| format!("media_source.未知来源 {source}"))?,
        ),
        _ => None,
    };
    let media_id = out["media_id"].as_str().map(|id| py_strip(id).to_owned());
    if source.is_some() != media_id.as_deref().is_some_and(|id| !id.is_empty())
        || media_id.as_deref() == Some("0")
    {
        return Err("media_source 和 media_id 必须同时提供".to_owned());
    }
    out["media_source"] = json!(source);
    out["media_id"] = json!(media_id);
    Ok(out)
}

/// `MetaInfo` 响应：元数据的 `to_dict()` 经响应模型校验。
///
/// # Errors
///
/// 来源与标识没有成对出现。
pub fn meta(meta: &MetaInfo) -> SchemaResult<Value> {
    let data = Value::Object(mp_transfer::snapshot::meta_to_dict(meta));
    with_identity(model(META, &data, &mut Stats::default())?)
}

/// `TorrentInfo` 响应：种子信息的 `to_dict()` 经响应模型校验。
///
/// # Errors
///
/// 字段类型不符，或来源与标识没有成对出现。
pub fn torrent(torrent: Map<String, Value>) -> SchemaResult<Value> {
    with_identity(model(
        TORRENT,
        &Value::Object(torrent),
        &mut Stats::default(),
    )?)
}

/// `Context(meta_info=…, media_info=…)` 响应，其余字段为模型的缺省值。
///
/// # Errors
///
/// 元数据或媒体信息不符合响应模型。
pub fn context(meta_info: &MetaInfo, media_info: Option<&MediaInfo>) -> SchemaResult<Value> {
    Ok(json!({
        "meta_info": meta(meta_info)?,
        "media_info": media_info.map(media).transpose()?,
        "torrent_info": null,
        "resource_source": "unknown",
        "match_source": "unknown",
        "candidate_recognized": false,
        "media_info_is_target": false,
        "match_status": null,
        "match_reason": null,
        "confirmed_full_coverage": false,
        "subscription_download": null,
        "origin_media": null,
    }))
}

/// `MediaPerson` 响应。
///
/// # Errors
///
/// 字段类型不符。
pub fn person(person: &Map<String, Value>) -> SchemaResult<Value> {
    model(
        PERSON,
        &Value::Object(person.clone()),
        &mut Stats::default(),
    )
}

/// TMDB 原始季信息收窄为 `TmdbSeason`。
///
/// # Errors
///
/// 字段类型不符。
pub fn tmdb_season(season: &Map<String, Value>) -> SchemaResult<Value> {
    model(
        TMDB_SEASON,
        &Value::Object(season.clone()),
        &mut Stats::default(),
    )
}

/// TMDB 原始单集信息收窄为 `TmdbEpisode`。
///
/// # Errors
///
/// 不是对象，或字段类型不符。
pub fn tmdb_episode(episode: &Value) -> SchemaResult<Value> {
    model(TMDB_EPISODE, episode, &mut Stats::default())
}

/// TMDB 识别缓存的统计与明细。
///
/// # Errors
///
/// 字段类型不符。
pub fn recognition_cache(data: &Value) -> SchemaResult<Value> {
    model(RECOGNITION_CACHE, data, &mut Stats::default())
}

/// `MediaSeason` 响应。
///
/// # Errors
///
/// 字段类型不符。
pub fn season(season: &Value) -> SchemaResult<Value> {
    model(SEASON, season, &mut Stats::default())
}

/// `list[MediaEpisodeGroup]` 响应。
///
/// # Errors
///
/// 不是列表，或某一项不是剧集组摘要。
pub fn episode_groups(groups: &Value) -> SchemaResult<Vec<Value>> {
    let groups = groups.as_array().ok_or_else(|| mismatch("列表", groups))?;
    groups
        .iter()
        .map(|group| model(EPISODE_GROUP, group, &mut Stats::default()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(items: &Value) -> Value {
        convert(
            Kind::List(&Kind::GroupOrSeason),
            items,
            &mut Stats::default(),
        )
        .unwrap()
    }

    #[test]
    fn episode_group_union_prefers_the_richer_model() {
        let is_group = |item: Value| groups(&json!([item]))[0].get("group_count").is_some();
        assert!(is_group(json!({"id": "x", "name": "n", "type": 1})));
        assert!(is_group(
            json!({"id": "x", "name": "n", "type": 1, "order": 1})
        ));
        assert!(!is_group(
            json!({"id": "x", "name": "n", "type": 1, "order": 1, "locked": false})
        ));
        assert!(!is_group(
            json!({"id": "x", "name": "n", "type": "1", "order": 1})
        ));
        assert!(!is_group(json!({"id": 5, "name": "n", "type": 1})));
        assert!(!is_group(
            json!({"id": "5", "name": "n", "type": 1, "episodes": [{"id": 1, "name": "a"}]})
        ));
    }

    #[test]
    fn lax_values_and_failures() {
        let mut media_info = MediaInfo::new();
        media_info.set("genre_ids", json!([1, "2", 3.0, true]));
        media_info.set("vote_average", json!(8));
        media_info.set("seasons", json!({"1": [1, 2.0, "3"]}));
        let out = media(&media_info).unwrap();
        assert_eq!(out["genre_ids"], json!([1, "2", 3, 1]));
        assert_eq!(out["vote_average"].to_string(), "8.0");
        assert_eq!(out["seasons"], json!({"1": [1, 2, 3]}));
        for (name, value) in [
            ("seasons", json!({"None": [1]})),
            ("release_dates", json!(null)),
            ("actors", json!([1])),
            ("title", json!(1)),
            ("tmdb_id", json!(1.5)),
            ("media_id", json!("1")),
        ] {
            let mut media_info = MediaInfo::new();
            media_info.set(name, value.clone());
            assert!(media(&media_info).is_err(), "{name}={value}");
        }
    }

    #[test]
    fn empty_media_is_the_default_model() {
        assert_eq!(
            media(&MediaInfo::new()).unwrap().as_object().unwrap().len(),
            MEDIA.len()
        );
        assert_eq!(empty_media()["release_dates"], json!([]));
        assert_eq!(empty_media()["category"], "");
    }
}
