//! 站点 RSS 地址的生成配方、过期响应与地址规则（Python `app/modules/indexer/rss.py` 与 `app/domain/site.py`）。

use mp_lxml::Document;
use mp_torrent::pyurl::{
    Netloc, UrlError, normalize_http_url, py_isspace, unquote, urljoin, urlsplit_raw, urlunsplit,
};

/// 生成页返回的认证参数必须整体更新，不能混用旧凭据、签名或有效期。
const AUTH_PARAMS: [&str; 16] = [
    "passkey",
    "rsskey",
    "authkey",
    "key",
    "token",
    "auth",
    "auth_token",
    "access_token",
    "apikey",
    "api_key",
    "sign",
    "signature",
    "par",
    "uid",
    "userid",
    "user_id",
];
/// 有效期和时间参数可能也是用户配置；只有生成页返回新值时才替换。
const TIME_PARAMS: [&str; 6] = ["timestamp", "expires", "expire", "expiry", "exp", "t"];

/// 匹配全部链接的选择器：候选还要带订阅标记。
const ANY_LINK: &str = "//a/@href";

/// 站点 RSS 链接的获取方式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    /// RSS 配置页面的完整地址
    pub url: String,
    /// 获取生成链接的页面选择器
    pub xpath: &'static str,
    /// 获取链接时提交的表单字段
    pub params: Vec<(&'static str, i64)>,
    /// 是否必须用 `FlareSolverr` 打开（页面由脚本生成）
    pub render: bool,
    /// 是否用 GET 读取（默认 POST 提交生成表单）
    pub get: bool,
    /// 提交前要先从生成页取的防跨站令牌
    pub token: Option<FormToken>,
}

/// 表单里的防跨站令牌。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormToken {
    /// 令牌选择器
    pub xpath: &'static str,
    /// 随表单提交时的字段名
    pub field: &'static str,
}

/// 专站相对于通用配方的差异。
struct Special {
    domain: &'static str,
    url: Option<&'static str>,
    xpath: Option<&'static str>,
    params: Params,
    render: bool,
    get: bool,
    token: Option<FormToken>,
}

/// 表单字段：在通用字段上增改，或整体替换。
enum Params {
    Extend(&'static [(&'static str, i64)]),
    Replace(&'static [(&'static str, i64)]),
}

const DEFAULT_PARAMS: [(&str, i64); 4] = [
    ("inclbookmarked", 0),
    ("itemsmalldescr", 1),
    ("showrows", 50),
    ("search_mode", 1),
];

const fn special(domain: &'static str) -> Special {
    Special {
        domain,
        url: None,
        xpath: None,
        params: Params::Extend(&[]),
        render: false,
        get: false,
        token: None,
    }
}

/// Gazelle 站点：从推送管理页的头部读取全站种子订阅。
const fn gazelle(domain: &'static str, page: &'static str) -> Special {
    Special {
        url: Some(page),
        xpath: Some("//link[contains(@href, 'feeds.php?feed=torrents_all')]/@href"),
        params: Params::Replace(&[]),
        get: true,
        ..special(domain)
    }
}

const SPECIALS: [Special; 24] = [
    Special {
        url: Some("p_rss/rss_create.php"),
        xpath: Some("//a[contains(@href, 'rss.php?key=')]/@href"),
        params: Params::Replace(&[]),
        get: true,
        ..special("star-space.net")
    },
    Special {
        xpath: Some("//*[@id='layui-layer100001']/div[2]/div/p[4]/a/@href"),
        ..special("hares.top")
    },
    Special {
        xpath: Some("//a[contains(@href, 'torrentrss.php')]/@href"),
        ..special("et8.org")
    },
    Special {
        xpath: Some(
            "//span[contains(@class, 'ccopy') and contains(@data-v, 'torrentrss.php') \
             and contains(@data-v, 'linktype=dl')]/@data-v",
        ),
        params: Params::Replace(&[
            ("showrows", 10),
            ("inclbookmarked", 0),
            ("itemsmalldescr", 1),
        ]),
        ..special("pttime.org")
    },
    Special {
        xpath: Some("//a[@class='gen_rsslink']/@href"),
        render: true,
        ..special("ourbits.club")
    },
    Special {
        xpath: Some("//textarea/text()"),
        url: Some(
            "rsstools.php?c51=51&c52=52&c53=53&c54=54&c108=108&c109=109&c62=62&c63=63&c67=67\
             &c69=69&c70=70&c73=73&c76=76&c75=75&c74=74&c87=87&c88=88&c99=99&c90=90\
             &c58=58&c103=103&c101=101&c60=60",
        ),
        ..special("totheglory.im")
    },
    Special {
        xpath: Some(
            "(//a[contains(@href, '/rss/') and contains(normalize-space(.), 'RSS All Torrents') \
             and not(contains(normalize-space(.), 'Exclude'))])[1]/@href",
        ),
        url: Some("rss"),
        get: true,
        ..special("monikadesign.uk")
    },
    Special {
        xpath: Some(ANY_LINK),
        url: Some("user/rss"),
        render: true,
        ..special("zhuque.in")
    },
    Special {
        params: Params::Extend(&[("rsscart", 0)]),
        ..special("hdwing.org")
    },
    Special {
        xpath: Some("//button[@data-rss-key='latest' and @data-rss-dl='1']/@data-rss-copy-text"),
        params: Params::Extend(&[("torrent_type", 1), ("exp", 180)]),
        ..special("audiences.me")
    },
    Special {
        params: Params::Replace(&[
            ("inclbookmarked", 0),
            ("itemsmalldescr", 1),
            ("paid", 0),
            ("search_mode", 0),
            ("showrows", 30),
        ]),
        ..special("shadowflow.org")
    },
    Special {
        params: Params::Extend(&[("exp", 180)]),
        ..special("hddolby.com")
    },
    Special {
        params: Params::Extend(&[("exp", 180)]),
        ..special("uhddolby.com")
    },
    Special {
        params: Params::Extend(&[("exp", 180)]),
        ..special("hdhome.org")
    },
    Special {
        params: Params::Extend(&[("exp", 180)]),
        ..special("pthome.net")
    },
    Special {
        params: Params::Extend(&[("size", 0)]),
        ..special("ptsbao.club")
    },
    Special {
        params: Params::Extend(&[("search_mode", 0), ("paid", 2)]),
        ..special("leaves.red")
    },
    Special {
        params: Params::Extend(&[("search_mode", 0)]),
        ..special("hdtime.org")
    },
    Special {
        params: Params::Replace(&[
            ("showrows", 50),
            ("inclbookmarked", 0),
            ("itemsmalldescr", 1),
            ("https", 1),
        ]),
        ..special("m-team.io")
    },
    Special {
        params: Params::Extend(&[("inclautochecked", 1), ("trackerssl", 1)]),
        token: Some(FormToken {
            xpath: "//input[@name='_csrf']/@value",
            field: "_csrf",
        }),
        ..special("u2.dmhy.org")
    },
    Special {
        token: Some(FormToken {
            xpath: "//form[@action='getrss.php']//input[@name='_token']/@value",
            field: "_token",
        }),
        ..special("ubits.club")
    },
    gazelle("greatposterwall.com", "user.php?action=notify"),
    gazelle("dicmusic.com", "user.php?action=notify"),
    gazelle("jpopsuki.eu", "index.php"),
];

/// `get_rss_recipe`：按主机的精确或子域匹配选择专站配方，未登记的站点使用通用配方。
///
/// # Errors
///
/// 站点地址无法解析。
pub fn recipe(url: &str) -> Result<Recipe, UrlError> {
    let netloc = urlsplit_raw(url)?.netloc.unwrap_or_default();
    let hostname = Netloc(&netloc)
        .hostname()
        .unwrap_or_default()
        .to_lowercase();
    let found = SPECIALS.iter().find(|s| {
        hostname
            .strip_suffix(s.domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });
    let mut params = DEFAULT_PARAMS.to_vec();
    match found.map(|s| &s.params) {
        Some(Params::Replace(fields)) => params = fields.to_vec(),
        Some(Params::Extend(fields)) => {
            for (name, value) in *fields {
                match params.iter_mut().find(|(n, _)| n == name) {
                    Some(slot) => slot.1 = *value,
                    None => params.push((name, *value)),
                }
            }
        }
        None => {}
    }
    Ok(Recipe {
        url: urljoin(url, found.and_then(|s| s.url).unwrap_or("getrss.php"))?,
        xpath: found
            .and_then(|s| s.xpath)
            .unwrap_or("//a[@class='faqlink']/@href"),
        params,
        render: found.is_some_and(|s| s.render),
        get: found.is_some_and(|s| s.get),
        token: found.and_then(|s| s.token),
    })
}

/// `_extract_rss_token`：生成页表单里的第一个非空令牌。
#[must_use]
pub fn extract_token(html: &str, token: FormToken) -> Option<String> {
    let values = Document::html(html)?.root().strings(token.xpath).ok()?;
    values
        .iter()
        .map(|value| value.trim_matches(py_isspace))
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `_extract_rss_link`：从后往前取第一个可抓取的候选；没有时为 `None`。
#[must_use]
pub fn extract_link(html: &str, recipe: &Recipe) -> Option<String> {
    let document = Document::html(html)?;
    let values = match document.root().strings(recipe.xpath) {
        Ok(values) => values,
        Err(error) => {
            tracing::error!("RSS 链接选择器 {} 无效：{error}", recipe.xpath);
            return None;
        }
    };
    values
        .iter()
        .rev()
        .find_map(|value| normalize_link(value, &recipe.url, recipe.xpath == ANY_LINK))
}

/// `normalize_rss_link`：补全为 HTTP(S) 地址，拒绝空锚点、页面脚本与带账号的地址；`broad` 时还要求路径或参数带
/// 订阅标记。
#[must_use]
pub fn normalize_link(value: &str, base_url: &str, broad: bool) -> Option<String> {
    let value = value.trim_matches(py_isspace);
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    let candidate = normalize_http_url(&urljoin(base_url, value).ok()?)?;
    let parts = urlsplit_raw(&candidate).ok()?;
    let netloc = parts.netloc.unwrap_or_default();
    if netloc.contains('@') {
        return None;
    }
    let path = parts.path.to_lowercase();
    let marked = path.contains("rss")
        || path.contains("feed")
        || parse_query(parts.query.as_deref().unwrap_or(""))
            .iter()
            .any(|(key, value)| !value.is_empty() && is_auth(key));
    (!broad || marked).then_some(candidate)
}

fn is_auth(key: &str) -> bool {
    AUTH_PARAMS.contains(&key.to_lowercase().as_str())
}

/// `parse_qsl(query, keep_blank_values=True)`。
fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let decode = |text: &str| unquote(&text.replace('+', " "));
            (decode(key), decode(value))
        })
        .collect()
}

/// `quote_plus`。
fn quote_plus(out: &mut String, text: &str) {
    use std::fmt::Write as _;
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
}

/// `renew_rss_link`：用生成页的新认证参数续期，保留原链接的分类、条数等自定义筛选。
///
/// 使用生成页返回的入口，兼容域名、协议和路径迁移；编码在路径或 `par` 中的不透明凭据随生成结果整体更新。
#[must_use]
pub fn renew_link(previous: Option<&str>, generated: &str) -> String {
    let old = previous
        .and_then(normalize_http_url)
        .and_then(|url| urlsplit_raw(&url).ok());
    let (Some(old), Ok(new)) = (old, urlsplit_raw(generated)) else {
        return generated.to_owned();
    };
    let generated_params = parse_query(new.query.as_deref().unwrap_or(""));
    let refreshed = |key: &str| {
        let key = key.to_lowercase();
        is_auth(&key)
            || (TIME_PARAMS.contains(&key.as_str())
                && generated_params
                    .iter()
                    .any(|(k, _)| k.to_lowercase() == key))
    };
    let mut merged = parse_query(old.query.as_deref().unwrap_or(""));
    merged.retain(|(key, _)| !refreshed(key));
    let kept = merged.len();
    for (key, value) in &generated_params {
        if !merged[..kept].iter().any(|(k, _)| k == key) {
            merged.push((key.clone(), value.clone()));
        }
    }
    let mut query = String::new();
    for (key, value) in &merged {
        if !query.is_empty() {
            query.push('&');
        }
        quote_plus(&mut query, key);
        query.push('=');
        quote_plus(&mut query, value);
    }
    let some = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    // 路径本身携带票据时必须采用新路径，避免续期后继续访问旧票据。
    urlunsplit(
        new.scheme.as_deref(),
        new.netloc.as_deref(),
        &new.path,
        some(&query).as_deref(),
        new.fragment.as_deref().and_then(some).as_deref(),
    )
}

/// 站点明确给出的过期文案（已按 [`expiration_text`] 统一）。
const EXPIRED: [&str; 3] = [
    "rss 链接已过期,您需要获得一个新的!",
    "rss link has expired,you need to get a new one!",
    "rss link has expired,you need to get new!",
];

/// `is_rss_expired`：站点明确给出的过期响应；其他错误不冒充过期。
#[must_use]
pub fn is_expired(text: &str) -> bool {
    if crate::feed::is_rss_document(text) {
        return false;
    }
    if !text.contains('<') {
        return EXPIRED.contains(&expiration_text(text).as_str());
    }
    let Some(document) = Document::html(text) else {
        return false;
    };
    let root = document.root();
    let body = root
        .select("//body")
        .ok()
        .and_then(|bodies| bodies.into_iter().next())
        .unwrap_or(root);
    let words = body
        .strings(".//text()[not(ancestor::script) and not(ancestor::style)]")
        .unwrap_or_default();
    EXPIRED.contains(&expiration_text(&words.join(" ")).as_str())
}

/// 统一过期提示的实体、换行、标点和大小写，仍要求完整文案匹配。
fn expiration_text(text: &str) -> String {
    let text = unescape(text).replace('，', ",").replace('！', "!");
    let words: Vec<_> = text.split(py_isspace).filter(|w| !w.is_empty()).collect();
    let mut out = words.join(" ");
    for mark in [",", "!"] {
        out = out.replace(&format!(" {mark}"), mark);
        out = out.replace(&format!("{mark} "), mark);
    }
    out.to_lowercase()
}

/// `html.unescape`：只展开过期文案与副标题里常见的字符，其余实体保留。
pub(crate) fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let len = rest[1..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '#')
            .map_or(rest.len(), |i| i + 1);
        let name = &rest[1..len];
        let number = name.strip_prefix('#').and_then(|digits| {
            let hex = digits.strip_prefix(['x', 'X']);
            let code = hex.map_or_else(|| digits.parse(), |hex| u32::from_str_radix(hex, 16));
            code.ok().and_then(char::from_u32)
        });
        let named = || {
            Some(match name {
                "nbsp" | "ensp" | "emsp" | "thinsp" | "Tab" | "NewLine" => ' ',
                "comma" => ',',
                "excl" => '!',
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "middot" => '·',
                _ => return None,
            })
        };
        if let Some(c) = number.or_else(named) {
            out.push(c);
            rest = rest[len..].strip_prefix(';').unwrap_or(&rest[len..]);
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}
