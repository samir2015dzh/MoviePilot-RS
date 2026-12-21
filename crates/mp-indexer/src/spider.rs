//! 通用站点爬虫 `SiteSpider` 的纯函数部分：搜索地址、能否搜索、页面解析与失败描述。
//!
//! 对齐 Python `app/modules/indexer/spider/__init__.py`。HTTP 请求、编码探测、User-Agent 与代理由
//! 索引器模块（工单 #67）负责，这里只接收已解码的页面文本。页面解析先按 Python 的 `PyQuery` 预检
//! （空页、登录或权限提示页、无服务端页码时的本地分页窗口），再用移植自 Rust 扩展的引擎解析种子行，
//! 最后按请求类型或站点类型补齐分类，与生产环境一致。

use std::sync::LazyLock;

use mp_meta::MediaType;
use regex::Regex;
use scraper::{ElementRef, Html};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::engine::{ListParser, lenient_i64, py_str};
use crate::pyurl::{FormatError, QueryMap, QueryValue, combine_url, py_format, quote};

/// 普通配置站点的默认单页数量。
pub const DEFAULT_RESULT_NUM: usize = 100;

static XML_DECLARATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\s\x{feff}]*<\?xml\b[^>]*\?>").expect("固定正则"));
static IMDB_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^tt\d+$").expect("固定正则"));
static HTML_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("固定正则"));
static HTML_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").expect("固定正则"));

const LOGIN_MARKERS: [&str; 4] = [
    "未登录",
    "登录 / 注册",
    "必须在登录后才能访问",
    "你需要启用cookies才能登录",
];

/// 构造或使用爬虫时的错误，对应 Python 抛出的异常。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SpiderError {
    /// 站点配置为空（Python 构造后的实例不可用）。
    #[error("站点配置为空")]
    EmptyIndexer,
    /// 配置里的数字字段无法转成整数（Python `ValueError`）。
    #[error("ValueError: invalid literal for int(): {0}")]
    InvalidNumber(String),
    /// 搜索路径或参数模板格式化失败。
    #[error(transparent)]
    Format(#[from] FormatError),
}

/// 搜索关键词：单个或批量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keyword {
    /// 单个关键词。
    Single(String),
    /// 批量关键词（开启 `batch` 的站点用分隔符拼接，否则用空格）。
    Batch(Vec<String>),
}

impl Keyword {
    fn is_empty(&self) -> bool {
        match self {
            Self::Single(text) => text.is_empty(),
            Self::Batch(items) => items.is_empty(),
        }
    }
}

/// 一次搜索或浏览的请求参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpiderRequest {
    /// 关键词；为空时按浏览处理。
    pub keyword: Option<Keyword>,
    /// 目标媒体类型。
    pub mtype: Option<MediaType>,
    /// 用户选择的站点分类 ID（逗号分隔）。
    pub cat: Option<String>,
    /// 从 0 开始的页码。
    pub page: i64,
}

/// 页面解析结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParseOutcome {
    /// 种子记录（键与 Python 结果字典一致）。
    pub torrents: Vec<Map<String, Value>>,
    /// 解析是否失败（空正文、登录页或解析异常）。
    pub is_error: bool,
    /// 失败原因。
    pub error_detail: Option<String>,
}

/// 通用站点爬虫。
#[derive(Debug, Clone)]
pub struct SiteSpider {
    indexer_name: String,
    keyword: Option<Keyword>,
    mtype: Option<MediaType>,
    cat: Option<String>,
    page: i64,
    site_media_type: Option<MediaType>,
    search: Option<Map<String, Value>>,
    batch: Option<Map<String, Value>>,
    browse: Option<Map<String, Value>>,
    category: Option<Value>,
    list: Map<String, Value>,
    fields: Map<String, Value>,
    result_media_type_from_request: bool,
    requested_result_media_type: Option<MediaType>,
    domain: Option<String>,
    result_num: usize,
    timeout: i64,
    result_offset: usize,
}

/// Python 真值判断。
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// Python `int(value or default)`。
fn py_int(value: Option<&Value>, default: i64) -> Result<i64, SpiderError> {
    if !truthy(value) {
        return Ok(default);
    }
    let value = value.unwrap_or(&Value::Null);
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| {
                #[allow(clippy::cast_possible_truncation)]
                number.as_f64().map(|float| float.trunc() as i64)
            })
            .ok_or_else(|| SpiderError::InvalidNumber(number.to_string())),
        Value::Bool(flag) => Ok(i64::from(*flag)),
        other => lenient_i64(other).ok_or_else(|| SpiderError::InvalidNumber(py_str(other))),
    }
}

fn object(value: Option<&Value>) -> Option<Map<String, Value>> {
    value.and_then(Value::as_object).cloned()
}

/// Python `MediaType.from_agent`。
fn media_type_from_agent(value: &str) -> Option<MediaType> {
    match value.trim().to_lowercase().as_str() {
        "movie" => Some(MediaType::Movie),
        "tv" => Some(MediaType::Tv),
        _ => None,
    }
}

impl SiteSpider {
    /// 按站点配置与请求参数构造爬虫（Python `SiteSpider.__init__`）。
    pub fn new(indexer: &Value, request: SpiderRequest) -> Result<Self, SpiderError> {
        let Some(config) = indexer.as_object().filter(|config| !config.is_empty()) else {
            return Err(SpiderError::EmptyIndexer);
        };
        let keyword = request.keyword.filter(|keyword| !keyword.is_empty());
        let site_media_type = truthy(config.get("media_type"))
            .then(|| media_type_from_agent(&py_str(&config["media_type"])))
            .flatten();
        let search = object(config.get("search"));
        let browse = object(config.get("browse"));
        let torrents = object(config.get("torrents")).unwrap_or_default();
        let mut list = object(torrents.get("list")).unwrap_or_default();
        let mut fields = object(torrents.get("fields")).unwrap_or_default();
        if keyword.is_none()
            && let Some(browse) = &browse
        {
            if let Some(browse_list) = object(browse.get("list")).filter(|map| !map.is_empty()) {
                list = browse_list;
            }
            if let Some(browse_fields) = object(browse.get("fields")).filter(|map| !map.is_empty())
            {
                fields = browse_fields;
            }
        }
        let result_media_type_from_request = search
            .as_ref()
            .and_then(|search| search.get("result_media_type"))
            .and_then(Value::as_str)
            == Some("requested");
        let domain = truthy(config.get("domain")).then(|| {
            let mut domain = py_str(&config["domain"]);
            if !domain.ends_with('/') {
                domain.push('/');
            }
            domain
        });
        let result_num = py_int(config.get("result_num"), 100)?;
        let timeout = py_int(config.get("timeout"), 15)?;
        Ok(Self {
            indexer_name: config.get("name").map(py_str).unwrap_or_default(),
            keyword,
            mtype: request.mtype,
            cat: request.cat,
            page: request.page,
            site_media_type,
            search,
            batch: object(config.get("batch")),
            browse,
            category: config
                .get("category")
                .filter(|value| !value.is_null())
                .cloned(),
            list,
            fields,
            result_media_type_from_request,
            requested_result_media_type: None,
            domain,
            result_num: usize::try_from(result_num.max(0)).unwrap_or(0),
            timeout,
            result_offset: 0,
        })
    }

    /// 站点名称。
    #[must_use]
    pub fn indexer_name(&self) -> &str {
        &self.indexer_name
    }

    /// 单页数量（`result_num`，默认 100）。
    #[must_use]
    pub fn result_num(&self) -> usize {
        self.result_num
    }

    /// 请求超时秒数（`timeout`，默认 15）。
    #[must_use]
    pub fn timeout(&self) -> i64 {
        self.timeout
    }

    /// 无服务端页码时本地分页的起始行（由 [`Self::search_url`] 计算）。
    #[must_use]
    pub fn result_offset(&self) -> usize {
        self.result_offset
    }

    /// 按请求类型标注结果时的媒体类型（由 [`Self::search_url`] 计算）。
    #[must_use]
    pub fn requested_result_media_type(&self) -> Option<MediaType> {
        self.requested_result_media_type
    }

    /// 能否发起搜索：站点类型与请求类型不冲突，且有搜索配置与域名（Python `__can_search`）。
    #[must_use]
    pub fn can_search(&self) -> bool {
        if let (Some(site), Some(requested)) = (self.site_media_type, self.mtype)
            && site != requested
        {
            return false;
        }
        self.search
            .as_ref()
            .is_some_and(|search| !search.is_empty())
            && self.domain.is_some()
    }

    /// 构造搜索或浏览地址，同时确定本地分页偏移与按请求类型标注（Python `__get_search_url`）。
    #[allow(clippy::too_many_lines)]
    pub fn search_url(&mut self) -> Result<String, SpiderError> {
        self.result_offset = 0;
        let search = self.search.clone().unwrap_or_default();
        let domain = self.domain.clone().unwrap_or_default();
        let category = self.category.clone().filter(|value| truthy(Some(value)));
        let paths: Vec<Value> = search
            .get("paths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let path_text = |path: &Value| -> String {
            path.get("path")
                .filter(|value| !value.is_null())
                .map(py_str)
                .unwrap_or_default()
        };
        let mut torrents_path = String::new();
        let mut typed_path_selected = false;
        let mut category_filter_selected = false;
        if paths.len() == 1 {
            torrents_path = path_text(&paths[0]);
        } else {
            let mut fallback_path = String::new();
            let expected_type = match self.mtype {
                Some(MediaType::Movie) => Some("movie"),
                Some(MediaType::Tv) => Some("tv"),
                _ => None,
            };
            for path in &paths {
                let path_type = path.get("type").and_then(Value::as_str);
                if path_type == Some("all") && fallback_path.is_empty() {
                    fallback_path = path_text(path);
                }
                let selected = match expected_type {
                    Some(expected) => path_type == Some(expected),
                    None => path_type == Some("all"),
                };
                if selected {
                    torrents_path = path_text(path);
                    typed_path_selected = expected_type.is_some();
                    break;
                }
            }
            if torrents_path.is_empty() {
                torrents_path = fallback_path;
            }
        }

        let page_text = self.page.to_string();
        let search_url = if let Some(keyword) = self.keyword.clone() {
            let (search_word, search_mode) = match &keyword {
                Keyword::Batch(items) => {
                    let word = match &self.batch {
                        Some(batch) if !batch.is_empty() => {
                            let text_or_space = |key: &str| {
                                batch
                                    .get(key)
                                    .filter(|value| truthy(Some(value)))
                                    .map_or_else(|| " ".to_string(), py_str)
                            };
                            let delimiter = text_or_space("delimiter");
                            let space_replace = text_or_space("space_replace");
                            items
                                .iter()
                                .map(|item| item.replace(' ', &space_replace))
                                .collect::<Vec<_>>()
                                .join(&delimiter)
                        }
                        _ => items.join(" "),
                    };
                    (word, "1")
                }
                Keyword::Single(word) => (word.clone(), "0"),
            };
            let is_imdbid_search =
                matches!(&keyword, Keyword::Single(word) if IMDB_ID_RE.is_match(word));
            let search_word = self.format_search_word(search_word)?;
            let indexer_params = search
                .get("params")
                .and_then(Value::as_object)
                .filter(|params| !params.is_empty())
                .cloned();
            if let Some(mut indexer_params) = indexer_params {
                if truthy(indexer_params.get("search_area")) && !is_imdbid_search {
                    indexer_params.shift_remove("search_area");
                }
                let mut params: Vec<(String, Value)> = vec![
                    ("search_mode".into(), Value::from(search_mode)),
                    ("search_area".into(), Value::from(0)),
                    ("page".into(), Value::from(self.page)),
                    ("notnewword".into(), Value::from(1)),
                ];
                let set = |params: &mut Vec<(String, Value)>, key: String, value: Value| {
                    if let Some(entry) = params.iter_mut().find(|(name, _)| *name == key) {
                        entry.1 = value;
                    } else {
                        params.push((key, value));
                    }
                };
                for (key, value) in &indexer_params {
                    let formatted = py_format(&py_str(value), &[("keyword", &search_word)])?;
                    set(&mut params, key.clone(), Value::from(formatted));
                }
                if let Some(category) = category.as_ref().and_then(Value::as_object) {
                    let allowed: Option<Vec<&str>> = self
                        .cat
                        .as_deref()
                        .filter(|cat| !cat.is_empty())
                        .map(|cat| cat.split(',').collect());
                    for cat in select_media_categories(category, self.mtype) {
                        let cat_id = cat.get("id").map_or_else(|| "None".to_string(), py_str);
                        if let Some(allowed) = &allowed
                            && !allowed.contains(&cat_id.as_str())
                        {
                            continue;
                        }
                        if truthy(category.get("field")) {
                            category_filter_selected = true;
                            let field = py_str(&category["field"]);
                            let current = params
                                .iter()
                                .find(|(name, _)| *name == field)
                                .map_or_else(String::new, |(_, value)| py_str(value));
                            let delimiter = category
                                .get("delimiter")
                                .map_or_else(|| " ".to_string(), py_str);
                            let id = cat.get("id").map_or_else(String::new, py_str);
                            set(
                                &mut params,
                                field,
                                Value::from(format!("{current}{delimiter}{id}")),
                            );
                        } else {
                            let param = [cat.get("param"), category.get("param")]
                                .into_iter()
                                .find(|value| truthy(*value))
                                .flatten();
                            category_filter_selected = true;
                            if let Some(param) = param {
                                let param = py_str(param);
                                let category_id = cat
                                    .get("value")
                                    .or_else(|| cat.get("id"))
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                let current = params
                                    .iter()
                                    .find(|(name, _)| *name == param)
                                    .map(|(_, value)| value.clone())
                                    .filter(|value| !value.is_null());
                                let value = match current {
                                    None => category_id,
                                    Some(Value::Array(mut items)) => {
                                        items.push(category_id);
                                        Value::Array(items)
                                    }
                                    Some(other) => Value::Array(vec![other, category_id]),
                                };
                                set(&mut params, param, value);
                            } else {
                                set(&mut params, format!("cat{cat_id}"), Value::from(1));
                            }
                        }
                        if let Some(extra) = cat
                            .get("params")
                            .and_then(Value::as_object)
                            .filter(|map| !map.is_empty())
                        {
                            for (key, value) in extra {
                                set(&mut params, key.clone(), value.clone());
                            }
                        }
                    }
                }
                let mut query = QueryMap::default();
                for (key, value) in params {
                    query.insert(key, query_value(&value));
                }
                combine_url(&domain, &torrents_path, &query)
            } else {
                let quoted = quote(&search_word);
                let url = format!(
                    "{domain}{}",
                    py_format(
                        &torrents_path,
                        &[("keyword", &quoted), ("page", &page_text)]
                    )?
                );
                self.result_offset = if torrents_path.contains("{page}") {
                    0
                } else {
                    usize::try_from(self.page.max(0)).unwrap_or(0) * self.result_num
                };
                url
            }
        } else {
            let mut page_value = page_text.clone();
            if let Some(browse) = self.browse.as_ref().filter(|browse| !browse.is_empty())
                && !typed_path_selected
            {
                torrents_path = browse
                    .get("path")
                    .filter(|value| truthy(Some(value)))
                    .map(py_str)
                    .unwrap_or_default();
                if truthy(browse.get("start")) {
                    page_value = (py_int(browse.get("start"), 0)? + self.page).to_string();
                }
            } else if self.page != 0 && !torrents_path.contains("{page}") {
                let separator = if torrents_path.contains('?') {
                    '&'
                } else {
                    '?'
                };
                torrents_path = format!("{torrents_path}{separator}page={}", self.page);
            }
            format!(
                "{domain}{}",
                py_format(&torrents_path, &[("page", &page_value), ("keyword", "")])?
            )
        };

        self.requested_result_media_type = (self.result_media_type_from_request
            && self.mtype.is_some()
            && (typed_path_selected || category_filter_selected))
            .then_some(self.mtype)
            .flatten();
        Ok(search_url)
    }

    fn format_search_word(&self, search_word: String) -> Result<String, SpiderError> {
        if !search_word.is_empty() && IMDB_ID_RE.is_match(&search_word) {
            let format = self
                .search
                .as_ref()
                .and_then(|search| search.get("imdbid_format"))
                .filter(|value| truthy(Some(value)));
            if let Some(format) = format {
                return Ok(py_format(
                    &py_str(format),
                    &[
                        ("keyword", &search_word),
                        ("imdbid", &search_word),
                        ("imdbid_num", &search_word[2..]),
                    ],
                )?);
            }
        }
        Ok(search_word)
    }

    /// 列表与字段选择器是否全部走扩展语义（对应生产环境由 Rust 扩展解析；否则由 `PyQuery` 解析）。
    ///
    /// 没有列表选择器或列表选择器无法编译时为 `None`。
    #[must_use]
    pub fn native_parsing(&self) -> Option<bool> {
        ListParser::compile(&self.list, &self.fields, self.category.as_ref())
            .ok()
            .flatten()
            .map(|parser| parser.is_native())
    }

    /// 解析已解码的页面（Python `parse`）。
    #[must_use]
    pub fn parse(&self, html_text: &str) -> ParseOutcome {
        if html_text.is_empty() {
            return ParseOutcome {
                is_error: true,
                ..ParseOutcome::default()
            };
        }
        let html_text = XML_DECLARATION_RE.replace(html_text, "");
        let document = Html::parse_document(&html_text);
        if is_login_or_permission_page(&document) {
            return ParseOutcome {
                torrents: Vec::new(),
                is_error: true,
                error_detail: Some("返回登录或权限提示页".into()),
            };
        }
        let parser = match ListParser::compile(&self.list, &self.fields, self.category.as_ref()) {
            Ok(Some(parser)) => parser,
            Ok(None) => return ParseOutcome::default(),
            Err(error) => {
                return ParseOutcome {
                    torrents: Vec::new(),
                    is_error: true,
                    error_detail: Some(format!("页面解析失败：{error}")),
                };
            }
        };
        let domain = self.domain.clone().unwrap_or_default();
        let mut torrents: Vec<Map<String, Value>> = parser
            .rows(&document)
            .into_iter()
            .skip(self.result_offset)
            .take(self.result_num)
            .filter_map(|row| parser.parse_row(row, &domain))
            .collect();
        self.apply_result_media_type(&mut torrents);
        ParseOutcome {
            torrents,
            is_error: false,
            error_detail: None,
        }
    }

    fn apply_result_media_type(&self, torrents: &mut [Map<String, Value>]) {
        if let Some(requested) = self.requested_result_media_type {
            for torrent in torrents {
                torrent.insert("category".into(), Value::from(requested.as_str()));
            }
            return;
        }
        let Some(site) = self.site_media_type else {
            return;
        };
        for torrent in torrents {
            let unknown = match torrent.get("category") {
                None | Some(Value::Null) => true,
                Some(Value::String(text)) => text.is_empty() || text == MediaType::Unknown.as_str(),
                Some(_) => false,
            };
            if unknown {
                torrent.insert("category".into(), Value::from(site.as_str()));
            }
        }
    }
}

fn query_value(value: &Value) -> QueryValue {
    match value {
        Value::Array(items) => QueryValue::Many(items.iter().map(py_str).collect()),
        Value::Object(map) => QueryValue::Many(map.keys().cloned().collect()),
        other => QueryValue::One(py_str(other)),
    }
}

/// 按媒体类型选择分类项（Python `select_media_categories`）。
fn select_media_categories(
    category: &Map<String, Value>,
    mtype: Option<MediaType>,
) -> Vec<Map<String, Value>> {
    let items = |key: &str| -> Vec<Map<String, Value>> {
        category
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default()
    };
    match mtype {
        Some(MediaType::Tv) => items("tv"),
        Some(MediaType::Movie) => items("movie"),
        _ => {
            let mut all = items("movie");
            all.extend(items("tv"));
            all
        }
    }
}

/// `PyQuery` `.text()` 后按空白折叠。
fn squashed_text(element: ElementRef<'_>) -> String {
    crate::selector::pyquery_text(element, &std::collections::HashSet::new())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 登录或权限提示页识别（Python `__is_login_or_permission_page`）。
fn is_login_or_permission_page(document: &Html) -> bool {
    static TITLE: LazyLock<scraper::Selector> =
        LazyLock::new(|| scraper::Selector::parse("title").expect("固定选择器"));
    let root = document.root_element();
    let mut titles: Vec<String> = Vec::new();
    if root.value().name() == "title" {
        titles.push(crate::selector::pyquery_text(
            root,
            &std::collections::HashSet::new(),
        ));
    }
    titles.extend(
        root.select(&TITLE)
            .map(|title| crate::selector::pyquery_text(title, &std::collections::HashSet::new())),
    );
    let title = titles.join(" ");
    let title = title.trim();
    if title == "登录" || title.contains(":: 登录") {
        return true;
    }
    let page_text: String = squashed_text(root).chars().take(1000).collect();
    LOGIN_MARKERS
        .iter()
        .any(|marker| page_text.contains(marker))
}

/// 概括没有得到可解析页面的搜索响应（Python `_describe_unusable_response`）。
///
/// `status_code` 为 `None` 表示没有响应（网络错误或超时）。
#[must_use]
pub fn describe_unusable_response(status_code: Option<u16>, body: &str) -> String {
    let Some(status_code) = status_code else {
        return "站点无响应（网络错误或超时）".into();
    };
    let head: String = body.chars().take(4096).collect();
    let title = HTML_TITLE_RE
        .captures(&head)
        .and_then(|captures| captures.get(1));
    let source = title.map_or(head.as_str(), |matched| matched.as_str());
    let summary: String = HTML_TAG_RE
        .replace_all(source, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect();
    if summary.is_empty() {
        return format!("HTTP {status_code}，响应内容为空");
    }
    let label = if title.is_some() {
        "页面标题"
    } else {
        "响应内容"
    };
    format!("HTTP {status_code}，{label}：{summary}")
}
