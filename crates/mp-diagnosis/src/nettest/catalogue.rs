//! 网络测试目标目录（Python `app/application/nettest/catalogue.py`）。
//!
//! 每次使用时按当前部署设置与已启用的模块重新生成。与 Python 不同：没有 `pip_proxy`（检查 Python 依赖源）与
//! `plugin_market`（插件市场），这两项功能已不存在。

use std::collections::BTreeSet;

use mp_config::{NORMAL_USER_AGENT, Settings, py_strip};
use mp_torrent::pyurl::{Netloc, SplitUrl, urlsplit_raw};

const README: &str = "https://github.com/jxxghp/MoviePilot/blob/v2/README.md";
const RAW_README: &str = "https://raw.githubusercontent.com/jxxghp/MoviePilot/v2/README.md";
const GITHUB_API: &str = "https://api.github.com";

/// 探测方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// HTTP GET
    Get,
    /// HTTP POST，正文为空的 JSON 对象
    Post,
    /// WebSocket 握手
    WebSocket,
}

/// 一个测试目标的完整规则。地址可能带密钥，因此不实现 `Debug`。
#[derive(Clone, PartialEq, Eq)]
pub struct Rule {
    /// 目标编号
    pub id: &'static str,
    /// 展示名称
    pub name: &'static str,
    /// 前端图标名
    pub icon: &'static str,
    /// 实际请求的地址
    pub url: String,
    /// 是否经系统代理
    pub proxy: bool,
    /// 允许继续跟随的重定向地址前缀
    pub redirects: Vec<String>,
    /// 探测方式
    pub probe: Probe,
    /// 任一启用时才列出；空为总是列出
    pub modules: &'static [&'static str],
    /// 视为成功的状态码
    pub success: &'static [u16],
    /// 成功时正文必须包含的文本，不区分大小写
    pub expected: Option<&'static str>,
    /// 正文不含该文本时的说明
    pub invalid_message: Option<&'static str>,
    /// 探测的是加速代理时的名称
    pub proxy_name: Option<&'static str>,
    /// 专用请求头，非空时只发送它们
    pub headers: Vec<(String, String)>,
    /// 代替请求地址展示的入口
    pub display: Option<String>,
}

/// 返回给前端的目标信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// 目标编号
    pub id: &'static str,
    /// 展示名称
    pub name: &'static str,
    /// 只含协议、主机与端口的地址
    pub address: String,
    /// 前端图标名
    pub icon: &'static str,
}

impl Rule {
    fn new(id: &'static str, name: &'static str, icon: &'static str, url: &str) -> Self {
        Self {
            id,
            name,
            icon,
            url: url.to_owned(),
            proxy: true,
            redirects: Vec::new(),
            probe: Probe::Get,
            modules: &[],
            success: &[200],
            expected: None,
            invalid_message: None,
            proxy_name: None,
            headers: Vec::new(),
            display: None,
        }
    }

    fn redirects(mut self, prefixes: &[&str]) -> Self {
        self.redirects = prefixes.iter().map(|prefix| (*prefix).to_owned()).collect();
        self
    }

    fn modules(mut self, modules: &'static [&'static str]) -> Self {
        self.modules = modules;
        self
    }

    fn direct(mut self) -> Self {
        self.proxy = false;
        self
    }

    /// 前端所需的信息，不含路径、查询参数与凭据。
    #[must_use]
    pub fn target(&self) -> Target {
        Target {
            id: self.id,
            name: self.name,
            address: display_address(self.display.as_deref().unwrap_or(&self.url)),
            icon: self.icon,
        }
    }
}

/// 只保留协议、主机与非默认端口；协议不认识或地址无法解析时为空（Python `_safe_display_address`）。
#[must_use]
pub fn display_address(url: &str) -> String {
    let address = || {
        let parts = urlsplit_raw(url).ok()?;
        let netloc = parts.netloc?;
        let (hostname, port) = (Netloc(&netloc).hostname()?, Netloc(&netloc).port().ok()?);
        let scheme = parts.scheme?;
        let default = match scheme.as_str() {
            "http" | "ws" => Some(80),
            "https" | "wss" => Some(443),
            "socks5" | "socks5h" => None,
            _ => return None,
        };
        let host = if hostname.contains(':') {
            format!("[{hostname}]")
        } else {
            hostname
        };
        Some(match port.filter(|port| *port != 0) {
            Some(port) if Some(port) != default => format!("{scheme}://{host}:{port}"),
            _ => format!("{scheme}://{host}"),
        })
    };
    address().unwrap_or_default()
}

/// 主机与端口都能解析的地址（Python `_address_label` 有结果）。
fn has_address(url: &str) -> bool {
    urlsplit_raw(url).is_ok_and(|parts| {
        let netloc = parts.netloc.unwrap_or_default();
        Netloc(&netloc).hostname().is_some() && Netloc(&netloc).port().is_ok()
    })
}

/// Python `UrlUtils.standardize_base_url`。
fn standardize_base_url(host: &str) -> String {
    if host.is_empty() {
        return String::new();
    }
    let slash = if host.ends_with('/') { "" } else { "/" };
    let scheme = if host.starts_with("http://") || host.starts_with("https://") {
        ""
    } else {
        "http://"
    };
    format!("{scheme}{host}{slash}")
}

/// 当前的测试目标，按展示顺序；`enabled` 为已启用模块的标识。
#[must_use]
pub fn build_rules(settings: &Settings, version: &str, enabled: &BTreeSet<String>) -> Vec<Rule> {
    let mut rules = Vec::new();
    rules.extend(network_proxy(settings));
    rules.extend(github(settings));
    rules.extend(metadata(settings, version));
    rules.extend(notification());
    rules.extend(services(settings));
    rules.retain(|rule| {
        rule.modules.is_empty() || rule.modules.iter().any(|id| enabled.contains(*id))
    });
    rules
}

/// 以 GitHub 身份请求 API，验证系统代理；没有配置代理或代理地址无法解析时不列出。
fn network_proxy(settings: &Settings) -> Option<Rule> {
    let address = match settings.proxy_host.as_deref() {
        Some(host) if !host.is_empty() => host.to_owned(),
        _ => settings.proxy()?.https,
    };
    let address = py_strip(&address);
    let full = format!("http://{address}");
    if !has_address(address) && !has_address(&full) {
        return None;
    }
    let mut rule = Rule::new("network_proxy", "网络代理", "site", GITHUB_API)
        .redirects(&["https://api.github.com/"]);
    rule.headers = settings.github_headers();
    rule.display = Some(if address.contains("://") {
        address.to_owned()
    } else {
        full
    });
    Some(rule)
}

fn github(settings: &Settings) -> [Rule; 4] {
    let mirror = standardize_base_url(settings.github_proxy.as_deref().unwrap_or(""));
    let page = |id, name, url: &str, origin: &str| {
        let target = format!("{mirror}{url}");
        let mirrored = format!("{mirror}{origin}");
        let mut rule = Rule::new(id, name, "github", &target);
        rule.expected = Some("MoviePilot");
        if mirror.is_empty() {
            rule.invalid_message = Some("无效响应");
            rule.display = Some(url.to_owned());
            rule.redirects(&[origin])
        } else {
            rule.invalid_message = Some("Github加速代理已失效，请检查配置");
            rule.proxy_name = Some("Github加速代理");
            rule.display = Some(mirror.clone());
            rule.redirects(&[origin, &mirrored])
        }
    };
    let mut rules = [
        page(
            "github_proxy_web",
            "GitHub 网页访问",
            README,
            "https://github.com/",
        ),
        Rule::new("github_api", "GitHub API", "github", GITHUB_API)
            .redirects(&["https://api.github.com/"]),
        Rule::new(
            "github_codeload",
            "GitHub 归档下载",
            "github",
            "https://codeload.github.com",
        )
        .redirects(&["https://codeload.github.com/", "https://github.com/"]),
        page(
            "github_proxy_raw",
            "GitHub 源码下载",
            RAW_README,
            "https://raw.githubusercontent.com/",
        ),
    ];
    for rule in &mut rules {
        rule.headers = settings.github_headers();
    }
    rules
}

fn metadata(settings: &Settings, version: &str) -> Vec<Rule> {
    const TMDB: &[&str] = &["TheMovieDbModule"];
    const DOUBAN: &[&str] = &["DoubanModule"];
    let key = &settings.tmdb_api_key;
    let tmdb = |id, name, domain: &str| {
        let url = format!("https://{domain}/3/movie/550?api_key={key}");
        Rule::new(id, name, "tmdb", &url)
            .redirects(&[&format!("https://{domain}/3/")])
            .modules(TMDB)
    };
    let mut web = Rule::new(
        "tmdb_web",
        "TMDB 网站",
        "tmdb",
        "https://www.themoviedb.org",
    )
    .redirects(&["https://www.themoviedb.org/"])
    .modules(TMDB);
    // 站点对自称浏览器、但 TLS 握手特征不符的请求返回 403 校验页，用程序自己的 UA 才能反映连通性。
    web.headers = vec![("User-Agent".to_owned(), settings.user_agent(version))];
    let mut rules = vec![
        tmdb("tmdb_api", "TMDB API", "api.themoviedb.org"),
        tmdb("tmdb_api_alt", "TMDB API 备用域名", "api.tmdb.org"),
        web,
        Rule::new(
            "fanart_api",
            "Fanart 图库服务",
            "fanart",
            "https://webservice.fanart.tv",
        )
        .redirects(&["https://webservice.fanart.tv/"])
        .modules(&["FanartModule"]),
        Rule::new(
            "douban_api",
            "豆瓣媒体服务",
            "douban",
            "https://frodo.douban.com",
        )
        .direct()
        .redirects(&[
            "https://frodo.douban.com/",
            "https://www.douban.com/doubanapp/frodo",
        ])
        .modules(DOUBAN),
        Rule::new(
            "douban_web",
            "豆瓣网页服务",
            "douban",
            "https://movie.douban.com",
        )
        .redirects(&["https://movie.douban.com/"])
        .modules(DOUBAN),
    ];
    let domain = settings.tmdb_api_domain.as_str();
    if !matches!(domain, "" | "api.themoviedb.org" | "api.tmdb.org") {
        rules.insert(
            2,
            tmdb("tmdb_api_configured", "TMDB API 自定义域名", domain),
        );
    }
    rules
}

fn notification() -> [Rule; 5] {
    let mut socket = Rule::new(
        "wechat_bot_websocket",
        "企业微信机器人长连接",
        "wechat",
        "wss://openws.work.weixin.qq.com",
    )
    .direct()
    .modules(&["WechatModule"]);
    socket.probe = Probe::WebSocket;
    let mut claw = Rule::new(
        "wechatclawbot_api",
        "微信 ClawBot 服务",
        "wechat",
        "https://ilinkai.weixin.qq.com/ilink/bot/getconfig",
    )
    .redirects(&["https://ilinkai.weixin.qq.com/"])
    .modules(&["WechatClawBotModule"]);
    claw.probe = Probe::Post;
    claw.success = &[200, 400, 401, 404, 405];
    claw.display = Some("https://ilinkai.weixin.qq.com".to_owned());
    let mut cdn = Rule::new(
        "wechatclawbot_cdn",
        "微信 ClawBot 媒体 CDN",
        "wechat",
        "https://novac2c.cdn.weixin.qq.com/c2c",
    )
    .redirects(&["https://novac2c.cdn.weixin.qq.com/"])
    .modules(&["WechatClawBotModule"]);
    // CDN 对不带下载参数的请求固定返回 400，能返回就说明连通。
    cdn.success = &[200, 400, 403, 404];
    [
        Rule::new(
            "telegram_api",
            "Telegram 通知",
            "telegram",
            "https://api.telegram.org",
        )
        .redirects(&["https://api.telegram.org/", "https://core.telegram.org/"])
        .modules(&["TelegramModule"]),
        Rule::new(
            "wechat_api",
            "企业微信通知",
            "wechat",
            "https://qyapi.weixin.qq.com/cgi-bin/gettoken",
        )
        .direct()
        .redirects(&["https://qyapi.weixin.qq.com/"])
        .modules(&["WechatModule"]),
        socket,
        claw,
        cdn,
    ]
}

fn services(settings: &Settings) -> Vec<Rule> {
    let filled = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    let mut rules = vec![
        service(
            "moviepilot_server",
            "MoviePilot 中心服务",
            &settings.mp_server_host,
        ),
        service("ocr_service", "验证码识别服务", &settings.ocr_host),
    ];
    if filled(&settings.cookiecloud_key)
        && filled(&settings.cookiecloud_password)
        && settings.cookiecloud_enable_local != Some(true)
    {
        rules.push(service(
            "cookiecloud_service",
            "CookieCloud 服务",
            &settings.cookiecloud_host,
        ));
    }
    rules.into_iter().flatten().collect()
}

/// 可配置的 HTTPS 服务；协议不是 HTTPS、带账号、查询参数或片段，或无法解析时不列出。
fn service(id: &'static str, name: &'static str, url: &str) -> Option<Rule> {
    let url = py_strip(url);
    let parts = urlsplit_raw(url).ok()?;
    let filled = |text: Option<&str>| text.is_some_and(|text| !text.is_empty());
    let SplitUrl {
        scheme,
        netloc,
        path,
        query,
        fragment,
    } = &parts;
    let netloc = netloc.as_deref()?;
    let view = Netloc(netloc);
    if scheme.as_deref() != Some("https")
        || view.hostname().is_none()
        || filled(view.username())
        || filled(view.password())
        || filled(query.as_deref())
        || filled(fragment.as_deref())
        || view.port().is_err()
    {
        return None;
    }
    let slash = |text: &str| if text.ends_with('/') { "" } else { "/" };
    let prefix = format!("https://{netloc}{path}{}", slash(path));
    let target = format!("{url}{}", slash(url));
    Some(Rule::new(id, name, "site", &target).redirects(&[&prefix]))
}

/// 没有专用请求头的目标使用的浏览器标识。
pub(crate) const DEFAULT_USER_AGENT: &str = NORMAL_USER_AGENT;
