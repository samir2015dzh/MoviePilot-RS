//! 一次用户数据解析的上下文（Python `SiteParserBase` 的实例状态与 `_get_page_content`）。

use std::collections::HashSet;

use jiff::civil::DateTime;
use mp_http::DetectMode;
use mp_lxml::Document;
use mp_torrent::pyurl::{UrlError, urljoin, urlsplit_raw};
use serde_json::{Map, Value};

use crate::adapter::SearchFailure;
use crate::http::{SiteBody, SiteRequest, SiteResponse};
use crate::module::{SiteAccess, rate_config};
use crate::page::{is_logged_in, is_valid_http_header_value, under_challenge};
use crate::time::{normalize_datetime, now};
use crate::value::{py_str, site_name, text_or_empty, truthy};

/// 单个请求的超时秒数。
const TIMEOUT: u64 = 60;

/// 解析失败（Python 解析器抛出的异常）。整个站点本次没有用户数据。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ParseError(pub String);

impl ParseError {
    /// 页面或接口结构与约定不符（Python `AttributeError`、`TypeError`、`IndexError` 等）。
    pub(crate) fn structure() -> Self {
        Self("站点页面或接口结构无效".to_owned())
    }
}

impl From<mp_lxml::XPathError> for ParseError {
    fn from(error: mp_lxml::XPathError) -> Self {
        Self(error.to_string())
    }
}

impl From<UrlError> for ParseError {
    fn from(error: UrlError) -> Self {
        Self(error.to_string())
    }
}

impl From<SearchFailure> for ParseError {
    fn from(error: SearchFailure) -> Self {
        Self(error.message)
    }
}

impl From<String> for ParseError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

/// 解析步骤的结果。
pub(crate) type Step<T = ()> = Result<T, ParseError>;

/// 认证方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Mode {
    /// 用 Cookie 访问网页
    #[default]
    Cookie,
    /// 用 API Key 或 Token 访问接口
    ApiKey,
}

/// 一条未读消息：标题、时间、正文，以及可选的来源标识（用于持久化去重）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct UnreadMessage {
    pub head: Option<String>,
    pub date: Option<String>,
    pub content: Option<String>,
    /// 解析器提供来源标识时为 `Some`
    #[allow(clippy::option_option)]
    pub source: Option<Option<String>>,
}

/// 解析到的用户数据。身份字段保留站点原值，由 `SiteUserData` 统一校验。
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Account {
    pub username: Value,
    pub userid: Value,
    pub user_level: Value,
    pub join_at: Value,
    pub bonus: Option<f64>,
    pub upload: i64,
    pub download: i64,
    pub ratio: Option<f64>,
    pub seeding: i64,
    pub leeching: i64,
    pub seeding_size: i64,
    pub leeching_size: i64,
    /// 做种人数与种子大小
    pub seeding_info: Vec<[i64; 2]>,
    pub message_unread: i64,
    pub message_unread_contents: Vec<UnreadMessage>,
    pub err_msg: Option<String>,
}

/// 请求参数与请求头。
pub(crate) type Params = Vec<(String, Value)>;
pub(crate) type Headers = Vec<(String, String)>;

/// 一类页面的地址与请求选项；`url` 为 `None` 或空时不请求。
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Page {
    pub url: Option<String>,
    pub params: Params,
    pub headers: Headers,
    /// 参数为空时也用 POST
    pub post: bool,
}

impl Page {
    pub(crate) fn at(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..Self::default()
        }
    }

    /// 有效的页面地址。
    pub(crate) fn target(&self) -> Option<&str> {
        self.url.as_deref().filter(|url| !url.is_empty())
    }
}

/// 解析流程依次访问的页面，默认值为 `NexusPHP` 的通用地址。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pages {
    /// 用户基础信息；没有时用首页
    pub basic: Page,
    /// 用户详情
    pub detail: Page,
    /// 详情页是否要求先解析出用户 ID
    pub detail_requires_userid: bool,
    /// 流量
    pub traffic: Page,
    /// 用户未读消息与系统未读消息；共用请求选项
    pub user_mail: Option<String>,
    pub system_mail: Option<String>,
    pub mail_params: Params,
    pub mail_headers: Headers,
    /// 消息正文的请求选项
    pub mail_content_params: Params,
    pub mail_content_headers: Headers,
    /// 做种列表
    pub seeding: Page,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            basic: Page::default(),
            detail: Page::at("userdetails.php?id="),
            detail_requires_userid: true,
            traffic: Page::at("index.php"),
            user_mail: Some("messages.php?action=viewmailbox&box=1&unread=yes".to_owned()),
            system_mail: Some("messages.php?action=viewmailbox&box=-2&unread=yes".to_owned()),
            mail_params: Params::new(),
            mail_headers: Headers::new(),
            mail_content_params: Params::new(),
            mail_content_headers: Headers::new(),
            seeding: Page::at("getusertorrentlistajax.php?userid="),
        }
    }
}

/// 解析上下文。
pub(crate) struct Session<'a> {
    pub access: &'a SiteAccess,
    /// 站点索引定义与用户配置
    pub site: &'a Value,
    pub name: String,
    pub mode: Mode,
    /// 首页地址
    pub site_url: String,
    /// 首页的网络位置
    pub host: String,
    /// 首页的协议与网络位置
    pub base_url: String,
    pub cookie: Option<String>,
    pub apikey: String,
    pub token: String,
    pub ua: Option<String>,
    pub proxy: Option<String>,
    pub detect: DetectMode,
    /// 首页正文
    pub index: String,
    pub user: Account,
    pub pages: Pages,
    /// 每个请求都附加的请求头
    pub extra_headers: Headers,
    /// 站点给出的明确做种汇总，优先于明细统计
    pub summary_seeding: Option<i64>,
    pub summary_seeding_size: Option<i64>,
    /// 用脚本翻页的做种列表：已读到的页号（0 为首屏）与统计过的种子
    pub ajax_page: u32,
    pub ajax_torrents: HashSet<String>,
    /// 未读数未知时仍读取消息列表
    pub read_force: bool,
    /// 是否读取站点消息（`SITE_MESSAGE`）
    pub messages: bool,
    /// 解析不到用户时能否改用其他解析模型
    pub allow_fallback: bool,
}

impl<'a> Session<'a> {
    /// 以站点配置创建；`url` 为解析入口地址。
    pub(crate) fn new(
        access: &'a SiteAccess,
        site: &'a Value,
        url: &str,
        messages: bool,
    ) -> Step<Self> {
        let settings = access.settings();
        let split = urlsplit_raw(url)?;
        let host = split.netloc.unwrap_or_default();
        Ok(Self {
            access,
            site,
            name: site_name(site),
            mode: Mode::Cookie,
            site_url: url.to_owned(),
            base_url: format!("{}://{host}", split.scheme.unwrap_or_default()),
            host,
            cookie: Some(text_or_empty(site.get("cookie"))).filter(|c| !c.is_empty()),
            apikey: text_or_empty(site.get("apikey")),
            token: text_or_empty(site.get("token")),
            ua: settings.site_ua(site.get("ua").and_then(Value::as_str)),
            proxy: settings.proxy.filter(|_| truthy(site.get("proxy"))),
            detect: settings.detect,
            index: String::new(),
            user: Account {
                bonus: Some(0.0),
                ratio: Some(0.0),
                ..Account::default()
            },
            pages: Pages::default(),
            extra_headers: Headers::new(),
            summary_seeding: None,
            summary_seeding_size: None,
            ajax_page: 0,
            ajax_torrents: HashSet::new(),
            read_force: false,
            messages,
            allow_fallback: true,
        })
    }

    /// 用户 ID 是否存在且有效，避免空 ID 触发无效的详情与做种请求。
    pub(crate) fn has_userid(&self) -> bool {
        match &self.user.userid {
            Value::String(id) => !matches!(mp_config::py_strip(id), "" | "0"),
            id => truthy(Some(id)),
        }
    }

    /// 用户 ID 的文本；没有时为 `None`（Python `str(None)`）。
    pub(crate) fn userid(&self) -> String {
        py_str(&self.user.userid)
    }

    /// 相对站点根地址的完整地址。
    pub(crate) fn url(&self, path: &str) -> Step<String> {
        Ok(urljoin(&self.base_url, path)?)
    }

    /// 日期文本规范化（`normalize_datetime`），当前时间取宿主本地时间。
    pub(crate) fn datetime(&self, value: &str) -> Value {
        self.datetime_at(value, now(self.access.tz()))
    }

    /// 接口返回的日期（文本或时间戳）规范化。
    pub(crate) fn json_datetime(&self, value: Option<&Value>) -> Value {
        normalize_datetime(value, now(self.access.tz()), self.access.tz())
    }

    fn datetime_at(&self, value: &str, now: DateTime) -> Value {
        normalize_datetime(Some(&value.into()), now, self.access.tz())
    }

    /// 累加一页做种统计。
    pub(crate) fn add_seeding(&mut self, rows: Vec<[i64; 2]>) {
        self.user.seeding += i64::try_from(rows.len()).unwrap_or(i64::MAX);
        self.user.seeding_size += rows.iter().map(|row| row[1]).sum::<i64>();
        self.user.seeding_info.extend(rows);
    }

    /// 默认的登录判断；未登录时写入失败原因。
    pub(crate) fn check_login(&mut self, html: &str) -> bool {
        let logged_in = is_logged_in(html);
        if !logged_in {
            self.user
                .err_msg
                .get_or_insert_with(|| "未检测到已登陆，请检查cookies是否过期".to_owned());
            tracing::warn!("{} 未登录，跳过后续操作", self.name);
        }
        logged_in
    }

    /// 本次请求的请求头；与 Python 相同，值无效时写入失败原因并返回 `None`。
    fn request_headers(&mut self, headers: &Headers) -> Option<Headers> {
        let mut merged = Headers::new();
        let mut put = |name: &str, value: &str| match merged.iter_mut().find(|(k, _)| k == name) {
            Some((_, old)) => value.clone_into(old),
            None => merged.push((name.to_owned(), value.to_owned())),
        };
        if self.mode == Mode::Cookie
            && let Some(ua) = &self.ua
        {
            put("User-Agent", ua);
        }
        if headers.is_empty() {
            put(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            );
        }
        for (name, value) in headers.iter().chain(&self.extra_headers) {
            put(name, value);
        }
        let invalid: Vec<&str> = merged
            .iter()
            .filter(|(_, value)| !is_valid_http_header_value(value))
            .map(|(name, _)| name.as_str())
            .collect();
        if invalid.is_empty() {
            return Some(merged);
        }
        let fields = invalid.join(", ");
        tracing::warn!("{} 用户数据请求头无效，异常字段：{fields}", self.name);
        self.user.err_msg = Some(format!(
            "请求头包含非法字符（{fields}），请检查站点 UA 或认证配置"
        ));
        // 换其他解析模型也无法恢复，跳过无意义的回退探测。
        self.allow_fallback = false;
        None
    }

    /// 请求完整地址并返回可供解析的文本；请求失败、状态码不支持、JSON 无效或遇到人机验证时为空串。
    ///
    /// 站点要求放慢访问时出错，整次放弃：只读到一部分的数据会把做种数记少。
    pub(crate) async fn fetch(&mut self, url: &str, page: &Page) -> Step<String> {
        let Some(headers) = self.request_headers(&page.headers) else {
            return Ok(String::new());
        };
        let json_reply = header(&headers, "Accept").is_some_and(|v| v.contains("application/json"));
        let request = self.request(url, page, headers);
        Ok(match self.send(request).await? {
            Some(response) => self.text(&response, json_reply),
            None => String::new(),
        })
    }

    /// 按站点额度发出请求；没有响应时为 `None`。
    ///
    /// # Errors
    ///
    /// 站点要求放慢访问。
    pub(crate) async fn send(&self, request: SiteRequest) -> Step<Option<SiteResponse>> {
        let rate = rate_config(self.site);
        self.access.pace(&rate).await?;
        let Ok(response) = self.access.http().send(request).await else {
            tracing::warn!("{} 用户数据请求未收到响应", self.name);
            return Ok(None);
        };
        match self.access.throttled(&rate, &response) {
            Some(reason) => Err(reason.into()),
            None => Ok(Some(response)),
        }
    }

    fn request(&self, url: &str, page: &Page, headers: Headers) -> SiteRequest {
        let post = page.post || !page.params.is_empty();
        let body = if !post {
            SiteBody::Empty
        } else if header(&headers, "Content-Type") == Some("application/json") {
            SiteBody::Json(Value::Object(
                page.params.iter().cloned().collect::<Map<_, _>>(),
            ))
        } else if page.params.is_empty() {
            SiteBody::Empty
        } else {
            SiteBody::Form(
                page.params
                    .iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, v)| (k.clone(), py_str(v)))
                    .collect(),
            )
        };
        SiteRequest {
            post,
            url: url.to_owned(),
            headers,
            cookie: self.cookie.clone().filter(|_| self.mode == Mode::Cookie),
            proxy: self.proxy.clone(),
            timeout: Some(TIMEOUT),
            body,
            follow_redirects: true,
            ..SiteRequest::default()
        }
    }

    /// 响应里可供解析的文本。
    fn text(&self, response: &SiteResponse, json_reply: bool) -> String {
        if response.status != 200 {
            // 不输出带用户标识或令牌的地址，保留状态码用于诊断入口失效和访问限制。
            tracing::warn!("{} 用户数据请求返回 HTTP {}", self.name, response.status);
        }
        if json_reply {
            if !matches!(response.status, 200 | 403 | 500) {
                return String::new();
            }
            return match serde_json::from_slice::<Value>(&response.content) {
                Ok(value) => value.to_string(),
                Err(error) => {
                    tracing::error!("{} API响应JSON解析失败: {error}", self.name);
                    String::new()
                }
            };
        }
        // 网页只使用成功响应的正文（Python 对错误状态的解码结果为空）。
        if response.status != 200 {
            return String::new();
        }
        if under_challenge(&response.text) {
            tracing::warn!("{} 检测到Cloudflare，请更新Cookie和UA", self.name);
            return String::new();
        }
        mp_http::decode::decode_html(
            &response.content,
            response.header("content-type"),
            self.detect,
        )
    }

    /// 请求相对站点根地址的页面。
    pub(crate) async fn fetch_page(&mut self, path: &str, page: &Page) -> Step<String> {
        let url = self.url(path)?;
        self.fetch(&url, page).await
    }
}

fn header<'h>(headers: &'h Headers, name: &str) -> Option<&'h str> {
    let found = headers.iter().find(|(key, _)| key == name);
    found.map(|(_, value)| value.as_str())
}

/// `etree.HTML(text)`：没有任何元素时为 `None`；带编码声明的文本同 `lxml` 报错。
pub(crate) fn html(text: &str) -> Step<Option<Document>> {
    let declared = text.strip_prefix("<?xml").is_some_and(|rest| {
        let head = rest.split('>').next().unwrap_or_default();
        super::text::re!(r#"\sencoding\s*=\s*["'][^"']*["']"#).is_match(head)
    });
    if declared {
        return Err(ParseError("页面文本带有编码声明，无法解析".to_owned()));
    }
    Ok(Document::html(text))
}

/// 根元素至少有一个子节点的页面（`DomUtils.has_child_elements`）。
pub(crate) fn page(text: &str) -> Step<Option<Document>> {
    Ok(html(text)?.filter(|document| document.root().child_count() > 0))
}

/// 必须有根元素的页面；没有时 Python 会因 `None` 报错。
pub(crate) fn required(text: &str) -> Step<Document> {
    html(text)?.ok_or_else(ParseError::structure)
}
