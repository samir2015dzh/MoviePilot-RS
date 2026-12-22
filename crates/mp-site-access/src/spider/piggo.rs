//! 猪猪（Python `spider/piggo.py`）：实验室 API，用当前账号可见目录解释分类与标签。
//!
//! 一次搜索可能请求目录、列表和各分区标签，每次请求自行申请站点额度；站点明确限流时，搜索、连接检测与换票共用冷却。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use mp_media::cache::TlruCache;
use mp_meta::identity::{MediaSource, MediaType};
use mp_site::domain::extract_domain;
use mp_site::throttle::SiteRateConfig;
use mp_torrent::pyurl::{Netloc, normalize_http_url, urljoin, urlsplit_raw};
use mp_torrent::transport::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::common::{
    self, ApiContext, base_url, error_text, failed_with, field, is_rate_limited, media_label,
    recipe, torrent,
};
use crate::adapter::{AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
use crate::http::{SiteBody, SiteRequest};
use crate::module::{SiteAccess, rate_config};
use crate::time::{normalize_datetime, now};
use crate::value::{py_str, text_or_empty, truthy};

const API_URL: &str = "https://api.piggo.me/v1/api";
pub(crate) const TOKEN_REQUIRED: &str =
    "请在猪猪网页端「实验室」生成长期存取令牌，并填入站点 API Key 或 Token";
const INVALID_INTEGER: &str = "猪猪 API 整数字段无效";
const INVALID_CATALOG: &str = "猪猪目录响应结构无效";
const INVALID_TAGS: &str = "猪猪标签字典无效";
const INVALID_LIST: &str = "猪猪种子列表响应结构无效";
const SIZE: i64 = 100;
/// 目录缓存的份数与存活时间。
const CATALOG_CACHE: (usize, Duration) = (128, Duration::from_hours(1));

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("正则合法")
}

/// 独立 `IMDb` 编号或官方作品链接对应的精确搜索字段；不是精确搜索时为空。
fn media_search_params(keyword: &str) -> Vec<(&'static str, String)> {
    static IMDB: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"^(?:https?://(?:www\.)?imdb\.com/title/(tt[0-9]+)/?(?:[?#]\S*)?|(tt[0-9]+))$")
    });
    static DOUBAN: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"^https?://movie\.douban\.com/subject/([1-9][0-9]*)/?(?:[?#]\S*)?$")
    });
    static TMDB: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"^https?://(?:www\.)?themoviedb\.org/(movie|tv)/([1-9][0-9]*)(?:-[^/?#\s]+)?/?(?:[?#]\S*)?$",
        )
    });
    let value = mp_config::py_strip(keyword).to_lowercase();
    if let Some(id) = IMDB.captures(&value).and_then(|c| c.get(1).or(c.get(2))) {
        return vec![("imdb_id", id.as_str().to_owned())];
    }
    if let Some(c) = DOUBAN.captures(&value) {
        return vec![("douban_id", c[1].to_owned())];
    }
    if let Some(c) = TMDB.captures(&value) {
        return vec![("tmdb_id", c[2].to_owned()), ("tmdb_kind", c[1].to_owned())];
    }
    Vec::new()
}

/// 校验 HTTP 与业务状态，返回成功响应的 `data` 对象；外层成功码不能掩盖必读公告。
fn response_data(status: u16, payload: &Value, token: &str) -> Result<Map<String, Value>, String> {
    let empty = Map::new();
    let payload = payload.as_object().unwrap_or(&empty);
    let data = payload.get("data").and_then(Value::as_object);
    let details = data.unwrap_or(&empty);
    let code = py_str(&field(payload, "code"));
    let inner = details.get("code").map_or_else(|| "0".to_owned(), py_str);
    let message = [
        details.get("message"),
        payload.get("msg"),
        payload.get("message"),
    ]
    .into_iter()
    .find(|v| truthy(*v))
    .map_or_else(String::new, text_or_empty);
    let message = mp_config::py_strip(&message);
    let suffix = |text: &str| {
        if text.is_empty() {
            String::new()
        } else {
            format!("：{text}")
        }
    };
    let any = |expected: &str| code == expected || inner == expected;
    let error = if any("notice_unread") {
        let title = details
            .get("notice_gate")
            .map_or_else(String::new, |gate| text_or_empty(gate.get("title")));
        format!("有未读必读公告，请到猪猪网页端阅读后重试{}", suffix(&title))
    } else if status == 401 || any("401") {
        "猪猪存取令牌无效或实验室通道已关闭，请检查令牌及站点设置".to_owned()
    } else if status == 429 || any("429") {
        let message = if message.is_empty() {
            "HTTP 429，请稍后重试"
        } else {
            message
        };
        format!("站点限流：{message}")
    } else if payload.is_empty() && status == 200 {
        "猪猪 API 响应结构无效".to_owned()
    } else if status != 200 || code != "0" || inner != "0" {
        let failure = if inner == "0" { &code } else { &inner };
        format!(
            "猪猪 API 请求失败，HTTP {status}，业务码 {failure}{}",
            suffix(message)
        )
    } else if let Some(data) = data {
        return Ok(data.clone());
    } else {
        "猪猪 API 响应缺少有效 data".to_owned()
    };
    Err(error_text(&error, token))
}

/// 整数 ID、计数和字节字段：整数或十进制整数文本，不接受小数、布尔值与小于下限的值。
pub(crate) fn integer(value: Option<&Value>, minimum: i64) -> Option<i64> {
    let text = match value? {
        Value::String(s) => s.clone(),
        Value::Number(n) if !n.is_f64() => n.to_string(),
        _ => return None,
    };
    let canonical = text == "0"
        || (!text.starts_with('0') && !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()));
    canonical
        .then(|| text.parse().ok())
        .flatten()
        .filter(|n| *n >= minimum)
}

/// 缺省为 0 的非负整数字段。
fn count(item: &Map<String, Value>, name: &str) -> Option<i64> {
    item.get(name).map_or(Some(0), |v| integer(Some(v), 0))
}

/// 缺省为空的列表字段。
fn list<'a>(item: &'a Map<String, Value>, name: &str) -> Option<&'a [Value]> {
    item.get(name)
        .map_or(Some(&[][..]), |v| v.as_array().map(Vec::as_slice))
}

/// 保留首次出现顺序的去重。
fn unique<T: PartialEq>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out = Vec::new();
    for value in values {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

type Tags = HashMap<i64, String>;

/// 站点声明的标签字典；结构、名称或 ID 无效以及 ID 重复时为 `None`。
fn parse_tags(data: &Map<String, Value>) -> Option<Tags> {
    let mut tags = Tags::new();
    for tag in list(data, "tags")? {
        let id = integer(tag.get("id"), 1)?;
        let name = mp_config::py_strip(tag.get("name")?.as_str()?);
        if name.is_empty() || tags.insert(id, name.to_owned()).is_some() {
            return None;
        }
    }
    Some(tags)
}

/// 按目录名称判断媒体类型；动漫、纪录片等歧义名称为 `None`。
fn name_media_type(name: &str) -> Option<MediaType> {
    let name = name.to_lowercase();
    let has = |labels: &[&str]| labels.iter().any(|label| name.contains(label));
    if has(&["电影", "電影", "movie", "cinema"]) {
        Some(MediaType::Movie)
    } else if has(&["剧", "劇", "综艺", "綜藝", "series", "television", "tv"]) {
        Some(MediaType::Tv)
    } else {
        None
    }
}

fn is_music_name(name: &str) -> bool {
    let name = name.to_lowercase();
    ["音乐", "音樂", "music"].iter().any(|l| name.contains(l))
}

/// 当前账号可见的目录。
#[derive(Debug)]
struct Catalog {
    /// 分区 ID 与类型
    sections: Vec<(i64, Option<MediaType>)>,
    /// （分区 ID，分类 ID）与类型；分类 ID 可跨分区复用
    categories: Vec<((i64, i64), Option<MediaType>)>,
    /// 音乐分区：没有音乐功能，不参与搜索
    music: HashSet<i64>,
    /// 按分区隔离的标签字典；0 为全站字典。分区字典随搜索补齐，与缓存共用
    tags: Mutex<HashMap<i64, Tags>>,
}

impl Catalog {
    fn parse(data: &Map<String, Value>) -> Result<Self, &'static str> {
        let (sections, categories, music) = Self::parse_sections(data).ok_or(INVALID_CATALOG)?;
        let tags = parse_tags(data).ok_or(INVALID_TAGS)?;
        Ok(Self {
            sections,
            categories,
            music,
            tags: Mutex::new(HashMap::from([(0, tags)])),
        })
    }

    #[allow(clippy::type_complexity)]
    fn parse_sections(
        data: &Map<String, Value>,
    ) -> Option<(
        Vec<(i64, Option<MediaType>)>,
        Vec<((i64, i64), Option<MediaType>)>,
        HashSet<i64>,
    )> {
        let mut sections: Vec<(i64, Option<MediaType>)> = Vec::new();
        let mut categories: Vec<((i64, i64), Option<MediaType>)> = Vec::new();
        let mut music = HashSet::new();
        let raw_categories = data.get("categories")?.as_array()?;
        for section in data.get("sections")?.as_array()? {
            let id = integer(section.get("id"), 1)?;
            let name = section.get("name")?.as_str()?;
            if sections.iter().any(|(known, _)| *known == id) {
                return None;
            }
            sections.push((id, name_media_type(name)));
            if is_music_name(name) {
                music.insert(id);
            }
        }
        for category in raw_categories {
            let id = integer(category.get("id"), 1)?;
            let section_id = integer(category.get("section_id"), 1)?;
            let name = category.get("name")?.as_str()?;
            let (_, section) = sections.iter().find(|(known, _)| *known == section_id)?;
            if categories.iter().any(|(key, _)| *key == (section_id, id)) {
                return None;
            }
            categories.push(((section_id, id), name_media_type(name).or(*section)));
        }
        Some((sections, categories, music))
    }

    fn tags(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Tags>> {
        self.tags.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 媒体类型对应的查询字段；无法完整限定时不过滤，避免漏掉可见资源。
    fn filter(&self, mtype: MediaType) -> Option<(&'static str, Value)> {
        // 纪录片、动漫等分区可同时含电影和剧集；音乐分区不参与判断。
        if self
            .sections
            .iter()
            .any(|(id, kind)| kind.is_none() && !self.music.contains(id))
        {
            return None;
        }
        let matched: Vec<i64> = self
            .sections
            .iter()
            .filter(|(_, kind)| *kind == Some(mtype))
            .map(|(id, _)| *id)
            .collect();
        if let [id] = matched[..] {
            return Some(("section_id", id.into()));
        }
        let covered = |section: &i64| self.categories.iter().any(|((s, _), _)| s == section);
        if !matched.is_empty() && !matched.iter().all(covered) {
            return None;
        }
        // 没有匹配分区时改用类型相符的分类。
        let ids = unique(
            self.categories
                .iter()
                .filter(|((section, _), kind)| {
                    if matched.is_empty() {
                        *kind == Some(mtype)
                    } else {
                        matched.contains(section)
                    }
                })
                .map(|((_, id), _)| *id),
        );
        (!ids.is_empty()).then(|| ("category_id", ids.into()))
    }

    /// 作品类型优先，其次为分类与分区；未知或互相冲突时为未知，字段无效时为 `None`。
    fn torrent_media_type(
        &self,
        item: &Map<String, Value>,
        media: &Map<String, Value>,
    ) -> Option<MediaType> {
        match media.get("tmdb_kind").and_then(Value::as_str) {
            Some("movie") => return Some(MediaType::Movie),
            Some("tv") => return Some(MediaType::Tv),
            _ => {}
        }
        let categories = list(item, "category_ids")?;
        let section = count(item, "section_id")?;
        let mut known = Vec::new();
        for id in categories {
            let key = (section, integer(Some(id), 1)?);
            known.extend(
                self.categories
                    .iter()
                    .find(|(k, _)| *k == key)
                    .and_then(|(_, kind)| *kind),
            );
        }
        Some(match unique(known)[..] {
            [kind] => kind,
            [] => self
                .sections
                .iter()
                .find(|(id, _)| *id == section)
                .and_then(|(_, kind)| *kind)
                .unwrap_or(MediaType::Unknown),
            _ => MediaType::Unknown,
        })
    }

    /// 种子的标签名称；优先用实际分区的字典，无法解析的 ID 不显示。
    fn labels(&self, item: &Map<String, Value>) -> Option<Vec<String>> {
        let section = count(item, "section_id")?;
        let ids = list(item, "tag_ids")?
            .iter()
            .map(|id| integer(Some(id), 1))
            .collect::<Option<Vec<_>>>()?;
        let catalogs = self.tags();
        let tags = catalogs.get(&section).or_else(|| catalogs.get(&0));
        Some(unique(ids.iter().filter_map(|id| tags?.get(id)).cloned()))
    }

    /// 本页有标签、还没有读取字典的分区。
    fn missing_sections(&self, items: &[&Map<String, Value>]) -> Vec<i64> {
        let known = self.tags();
        unique(
            items
                .iter()
                .filter(|item| truthy(item.get("tag_ids")))
                .filter_map(|item| integer(item.get("section_id"), 1))
                .filter(|id| !known.contains_key(id)),
        )
    }
}

/// 作品 ID：按 `IMDb`、豆瓣、TMDB 的顺序取第一个；格式无效时为 `None`。
fn media_identity(media: &Map<String, Value>) -> Option<(Value, Value)> {
    for (key, source) in [
        ("imdb", MediaSource::Imdb),
        ("douban", MediaSource::Douban),
        ("tmdb", MediaSource::TheMovieDb),
    ] {
        let id = match media.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) if s.is_empty() => continue,
            Some(Value::String(s)) => mp_config::py_strip(s).to_lowercase(),
            Some(Value::Number(n)) if !n.is_f64() => n.to_string(),
            Some(_) => return None,
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let valid = if source == MediaSource::Imdb {
            id.strip_prefix("tt").is_some_and(digits)
        } else {
            digits(&id) && !id.starts_with('0')
        };
        return valid.then(|| (source.as_str().into(), id.into()));
    }
    Some((Value::Null, Value::Null))
}

/// 服务端确认的续页状态；没有页数，或计数被截断且已到边界时未知。
fn has_more_pages(data: &Map<String, Value>, requested: i64) -> Result<Option<bool>, &'static str> {
    if let Some(page) = data.get("page")
        && integer(Some(page), 1).ok_or(INVALID_INTEGER)? != requested
    {
        return Err("猪猪 API 返回了错误页码");
    }
    let Some(pages) = data.get("pages") else {
        return Ok(None);
    };
    let capped = match data.get("total_capped") {
        None => false,
        Some(Value::Bool(capped)) => *capped,
        Some(_) => return Err("猪猪 API 返回了无效分页状态"),
    };
    if requested < integer(Some(pages), 0).ok_or(INVALID_INTEGER)? {
        return Ok(Some(true));
    }
    Ok((!capped).then_some(false))
}

/// 一次访问用到的站点配置。
pub(crate) struct Api {
    pub context: ApiContext,
    name: String,
    site_url: String,
    url: String,
    pub token: String,
    rate: SiteRateConfig,
}

impl Api {
    pub(crate) fn new(access: &SiteAccess, site: &Value) -> Self {
        let or = |key: &str, default: &str| {
            let value = text_or_empty(site.get(key));
            if value.is_empty() {
                default.to_owned()
            } else {
                value
            }
        };
        let secret = |key: &str| mp_config::py_strip(&text_or_empty(site.get(key))).to_owned();
        let site_url = or("domain", "https://piggo.me/");
        Self {
            context: ApiContext::new(access, site, 15),
            name: or("name", "猪猪"),
            url: base_url(site, "api_url", API_URL),
            token: Some(secret("apikey"))
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| secret("token")),
            rate: SiteRateConfig {
                domain: Some(extract_domain(Some(&site_url)).unwrap_or_default()),
                ..rate_config(site)
            },
            site_url,
        }
    }

    /// 申请额度后请求接口并校验响应。没有取得响应时外层为 `Err`，接口拒绝时内层为 `Err`；限流会让站点冷却。
    pub(crate) async fn post(
        &self,
        access: &SiteAccess,
        path: &str,
        body: Value,
    ) -> Result<Result<Map<String, Value>, SearchFailure>, SearchFailure> {
        access
            .wait_for_site(&self.rate)
            .await
            .map_err(SearchFailure::rate_limited)?;
        let request = SiteRequest {
            post: true,
            body: SiteBody::Json(body),
            ..self.context.request(
                format!("{}/{path}", self.url),
                &[
                    ("Authorization", &format!("Bearer {}", self.token)),
                    ("Accept", "application/json"),
                    ("Content-Type", "application/json"),
                    ("User-Agent", &self.context.ua),
                ],
            )
        };
        let response = common::send(access, request)
            .await
            .ok_or_else(|| SearchFailure::value_error("无法连接猪猪实验室 API"))?;
        let payload = common::json_or_none(&response).unwrap_or(Value::Null);
        Ok(
            response_data(response.status, &payload, &self.token).map_err(|message| {
                if is_rate_limited(&message) {
                    access.defer_site(&self.rate, &message);
                    SearchFailure::rate_limited(message)
                } else {
                    SearchFailure::value_error(message)
                }
            }),
        )
    }

    /// 两段式下载配方：取种子时才签发地址；ID 或令牌缺失时为空。
    fn download_url(&self, id: &str) -> String {
        let valid =
            !id.is_empty() && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit());
        if self.token.is_empty() || !valid {
            return String::new();
        }
        let mut header = json!({
            "Authorization": format!("Bearer {}", self.token),
            "Accept": "application/json",
            "Content-Type": "application/json",
        });
        // 换票沿用浏览器标识，避免被前置 WAF 当作默认客户端。
        if !self.context.ua.is_empty() {
            header["User-Agent"] = self.context.ua.clone().into();
        }
        let config = json!({
            "method": "post",
            "cookie": false,
            "header": header,
            "json": {},
            "allow_redirects": false,
            "proxy": self.context.use_proxy,
            "protocol": "Piggo",
            "result": "data.url",
        });
        recipe(
            &config,
            &format!("{}/torrents/{id}/download-link", self.url),
        )
    }

    /// 转换一条种子；必要字段、整数或作品对象无效时为 `None`。
    fn parse_item(
        &self,
        access: &SiteAccess,
        catalog: &Catalog,
        id: i64,
        item: &Map<String, Value>,
    ) -> Option<Map<String, Value>> {
        let title = item.get("name")?.as_str()?;
        if mp_config::py_strip(title).is_empty() {
            return None;
        }
        let text_or_null = |name: &str| {
            let value = field(item, name);
            (value.is_null() || value.is_string()).then_some(value)
        };
        let description = text_or_null("small_descr")?;
        let page_url = text_or_null("page_url")?;
        let added = text_or_null("added_at")?;
        let empty = Map::new();
        let media = match item.get("media") {
            None | Some(Value::Null) => &empty,
            Some(media) => media.as_object()?,
        };
        let mtype = catalog.torrent_media_type(item, media)?;
        let (source, media_id) = media_identity(media)?;
        let page_url = if truthy(Some(&page_url)) {
            page_url
        } else {
            urljoin(&self.site_url, &format!("detail/{id}"))
                .ok()?
                .into()
        };
        Some(torrent([
            ("title", title.into()),
            ("description", description),
            ("enclosure", self.download_url(&id.to_string()).into()),
            ("page_url", page_url),
            (
                "pubdate",
                normalize_datetime(Some(&added), now(access.tz()), access.tz()),
            ),
            ("size", integer(item.get("size"), 0)?.into()),
            ("seeders", count(item, "seeders")?.into()),
            ("peers", count(item, "leechers")?.into()),
            ("grabs", count(item, "times_completed")?.into()),
            ("media_source", source),
            ("media_id", media_id),
            ("category", media_label(Some(mtype)).into()),
            ("labels", catalog.labels(item)?.into()),
        ]))
    }
}

/// 整页种子与原始条目；任何一条无效时整页失败，不返回半页结果。
type Page<'a> = (Vec<Map<String, Value>>, Vec<&'a Map<String, Value>>);

fn parse_page<'a>(
    access: &SiteAccess,
    api: &Api,
    catalog: &Catalog,
    data: &'a Map<String, Value>,
) -> Result<Page<'a>, &'static str> {
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .filter(|items| items.len() <= 100)
        .ok_or("猪猪种子列表响应缺少有效 items")?;
    let mut ids = HashSet::new();
    items
        .iter()
        .map(|item| {
            let item = item.as_object()?;
            let id = integer(item.get("id"), 1).filter(|id| ids.insert(*id))?;
            Some((api.parse_item(access, catalog, id, item)?, item))
        })
        .collect::<Option<Vec<_>>>()
        .map(|rows| rows.into_iter().unzip())
        .ok_or(INVALID_LIST)
}

/// 搜索字段。显式分类优先于媒体类型；分类 ID 不当作分区 ID。
fn search_params(
    arguments: &SearchArguments,
    catalog: &Catalog,
) -> Result<Map<String, Value>, &'static str> {
    static CATEGORIES: LazyLock<Regex> =
        LazyLock::new(|| regex(r"^[1-9][0-9]*(?:\s*,\s*[1-9][0-9]*)*$"));
    const INVALID: &str = "猪猪分类须填写当前目录中的正整数 ID，以逗号分隔";
    let mut params = Map::new();
    params.insert("page".into(), (arguments.page + 1).into());
    params.insert("per_page".into(), SIZE.into());
    let keyword = mp_config::py_strip(arguments.keyword.as_deref().unwrap_or(""));
    if !keyword.is_empty() {
        let exact = media_search_params(keyword);
        if exact.is_empty() {
            params.insert("q".into(), keyword.into());
        }
        params.extend(exact.into_iter().map(|(k, v)| (k.to_owned(), v.into())));
    }
    if let Some(cat) = arguments.cat.as_deref().filter(|c| !c.is_empty()) {
        if !CATEGORIES.is_match(mp_config::py_strip(cat)) {
            return Err(INVALID);
        }
        let ids = cat
            .split(',')
            .map(|id| mp_config::py_strip(id).parse::<i64>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| INVALID)?;
        params.insert("category_id".into(), unique(ids).into());
    } else if let Some(mtype) = arguments.mtype.filter(|m| *m != MediaType::Unknown)
        && let Some((name, value)) = catalog.filter(mtype)
    {
        params.insert(name.into(), value);
    }
    Ok(params)
}

/// 猪猪爬虫。目录按接口地址与令牌隔离缓存。
#[derive(Debug)]
pub struct Piggo {
    catalogs: TlruCache<Arc<Catalog>>,
}

impl Default for Piggo {
    fn default() -> Self {
        Self {
            catalogs: TlruCache::new(CATALOG_CACHE.0),
        }
    }
}

impl Piggo {
    fn cache_key(api: &Api) -> String {
        use sha2::{Digest as _, Sha256};
        hex::encode(Sha256::digest(format!("{}\n{}", api.url, api.token)))
    }

    /// 一次 POST JSON：不带 Cookie、不跟随重定向；失败响应同时作废当前目录缓存。
    async fn request(
        &self,
        access: &SiteAccess,
        api: &Api,
        path: &str,
        body: Value,
    ) -> Result<Map<String, Value>, SearchFailure> {
        match api.post(access, path, body).await? {
            Ok(data) => Ok(data),
            Err(failure) => {
                self.catalogs.remove(&Self::cache_key(api));
                Err(failure)
            }
        }
    }

    async fn load_catalog(
        &self,
        access: &SiteAccess,
        api: &Api,
    ) -> Result<Arc<Catalog>, SearchFailure> {
        let key = Self::cache_key(api);
        if let Some(catalog) = self.catalogs.get(&key) {
            return Ok(catalog);
        }
        let data = self.request(access, api, "catalog", json!({})).await?;
        let catalog = Arc::new(Catalog::parse(&data).map_err(SearchFailure::value_error)?);
        self.catalogs
            .set(&key, Arc::clone(&catalog), CATALOG_CACHE.1);
        Ok(catalog)
    }

    async fn run(
        &self,
        access: &SiteAccess,
        api: &Api,
        arguments: &SearchArguments,
    ) -> Result<AdapterSearch, SearchFailure> {
        if api.token.is_empty() {
            return Err(SearchFailure::value_error(TOKEN_REQUIRED));
        }
        let catalog = self.load_catalog(access, api).await?;
        let params = search_params(arguments, &catalog).map_err(SearchFailure::value_error)?;
        let data = self
            .request(access, api, "torrents", Value::Object(params))
            .await?;
        let has_more =
            has_more_pages(&data, arguments.page + 1).map_err(SearchFailure::value_error)?;
        let (mut torrents, items) =
            parse_page(access, api, &catalog, &data).map_err(SearchFailure::value_error)?;
        // 分区字典全部读取成功后才更新标签。
        for section in catalog.missing_sections(&items) {
            let data = self
                .request(access, api, "catalog", json!({"section_id": section}))
                .await?;
            let tags = parse_tags(&data).ok_or_else(|| SearchFailure::value_error(INVALID_TAGS))?;
            catalog.tags().insert(section, tags);
        }
        for (torrent, item) in torrents.iter_mut().zip(&items) {
            torrent.insert(
                "labels".into(),
                catalog.labels(item).unwrap_or_default().into(),
            );
        }
        let raw_count = torrents.len();
        // 显式指定分类时按调用方分类原样返回，否则去掉音乐分区的资源。
        if arguments.cat.as_deref().is_none_or(str::is_empty) {
            let mut music = items.iter().map(|item| {
                count(item, "section_id").is_some_and(|id| catalog.music.contains(&id))
            });
            torrents.retain(|_| !music.next().unwrap_or(false));
        }
        Ok(AdapterSearch {
            torrents,
            raw_count: Some(raw_count),
            has_more,
            ..AdapterSearch::default()
        })
    }
}

impl SiteAdapter for Piggo {
    fn manages_request_throttle(&self) -> bool {
        true
    }

    fn keeps_keyword(&self, keyword: &str) -> bool {
        !media_search_params(keyword).is_empty()
    }

    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        Some(SIZE)
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let api = Api::new(access, site);
            match self.run(access, &api, arguments).await {
                // 限流交给索引模块分类，其余失败作为搜索失败的说明。
                Err(error) if !error.rate_limited => {
                    tracing::warn!("{} 搜索失败：{}", api.name, error.message);
                    Ok(failed_with(error.message))
                }
                result => result,
            }
        })
    }

    fn test_connection<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        Some(Box::pin(async move {
            let fail = |message: &str| Ok((false, message.to_owned()));
            let api = Api::new(access, site);
            if api.token.is_empty() {
                return fail(TOKEN_REQUIRED);
            }
            let data = match self.request(access, &api, "me", json!({})).await {
                Ok(data) => data,
                Err(error) => return fail(&error.message),
            };
            let Some(Value::Object(user)) = data.get("user") else {
                return fail("猪猪 API 未返回有效用户资料");
            };
            if integer(user.get("id"), 1).is_none() {
                return fail(INVALID_INTEGER);
            }
            let denied = |name: &str| user.get(name) == Some(&Value::Bool(false));
            if denied("enabled") {
                return fail("猪猪账号已被禁用");
            }
            if denied("download_allowed") {
                return fail("当前猪猪账号没有下载权限");
            }
            Ok((true, "连接成功".to_owned()))
        }))
    }

    fn download_url(&self, access: &SiteAccess, site: &Value, torrent_id: &str) -> Option<String> {
        Some(Api::new(access, site).download_url(torrent_id))
    }

    fn parse_download_response(
        &self,
        status: Option<u16>,
        payload: &Value,
        params: &Map<String, Value>,
    ) -> Option<Result<String, String>> {
        Some(parse_ticket(status, payload, params))
    }
}

/// 解释换票响应；返回的地址原样使用，不替换主机。
fn parse_ticket(
    status: Option<u16>,
    payload: &Value,
    params: &Map<String, Value>,
) -> Result<String, String> {
    let status = status.ok_or("无法连接猪猪实验室 API")?;
    let authorization = text_or_empty(params.get("header").and_then(|h| h.get("Authorization")));
    let token = authorization
        .strip_prefix("Bearer ")
        .unwrap_or(&authorization);
    let data = response_data(status, payload, token)?;
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .and_then(normalize_http_url)
        .filter(|url| url.chars().count() <= 2048)
        .ok_or("猪猪 API 未返回有效种子下载地址")?;
    let netloc = urlsplit_raw(&url)
        .map_err(|e| e.to_string())?
        .netloc
        .unwrap_or_default();
    let netloc = Netloc(&netloc);
    if netloc.username().is_some() || netloc.password().is_some() {
        return Err("猪猪 API 返回的下载地址含无效认证信息".to_owned());
    }
    tracing::info!("已获取到站点临时下载地址");
    Ok(url)
}
