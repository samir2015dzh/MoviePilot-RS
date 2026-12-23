//! 下载远程词表。内容来自第三方，只当作文本处理；任何一处不对都算失败，由调用方保留现有的识别词。

use std::net::IpAddr;
use std::time::Duration;

use fancy_regex::RegexBuilder;
use mp_http::{ClientOptions, HttpClient, Method, RequestOptions, Url};
use mp_meta::custom_word_parts;
use serde_json::Value;
use tracing::{info, warn};

use crate::block::is_blank;

/// 尝试次数，含第一次。
const TRIES: u32 = 3;
/// 一个文件的大小上限。
pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
/// 一次同步的地址数上限，含清单里的。
pub const MAX_FILES: usize = 100;
/// 一次同步的行数上限。
pub const MAX_LINES: usize = 10_000;
/// 一行的字符数上限。
pub const MAX_LINE_CHARS: usize = 2_000;
/// 一条识别词里每个正则编译后的大小上限；超过的跳过。
const MAX_REGEX_BYTES: usize = 1024 * 1024;
/// 编译后超过这个大小的算作大的，最多 [`MAX_LARGE`] 条，再多的跳过。
const LARGE_REGEX_BYTES: usize = 128 * 1024;
const MAX_LARGE: usize = 200;

/// 访问远程词表的网络设置。
#[derive(Debug, Clone)]
pub struct Network {
    /// 代理地址。
    pub proxy: Option<String>,
    /// 访问 GitHub 时的请求头（令牌与 `User-Agent`），没有配置令牌时为空。
    pub github_headers: Vec<(String, String)>,
    /// 连接与每次读取的时限，原插件为 15 秒；一个文件从请求到读完最多用它的四倍。
    pub timeout: Duration,
    /// 第一次失败后等多久再试，之后每次加倍；原插件为 5 秒。
    pub retry_delay: Duration,
}

/// 日志里用的地址：不带查询参数、片段与账号。
fn shown(url: &str) -> String {
    let Ok(mut url) = Url::parse(url) else {
        return "（写错的地址）".to_owned();
    };
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

/// Etherpad 的页面地址换成导出纯文本的地址；写法照原插件，按整个地址判断。
fn real_url(url: &str) -> String {
    if url.contains("etherpad") && !url.contains("export") {
        format!("{url}/export/txt")
    } else {
        url.to_owned()
    }
}

/// 可以带上 GitHub 令牌的地址。
fn is_github(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            ["github.com", "githubusercontent.com"].iter().any(|name| {
                host.strip_suffix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
            })
        })
}

/// 本机或内网的地址；只看直接写 IP 的与 `localhost`。
fn is_internal(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let v4 = |ip: std::net::Ipv4Addr| {
        ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()
    };
    match bare.parse() {
        Ok(IpAddr::V4(ip)) => v4(ip),
        Ok(IpAddr::V6(ip)) => ip.to_ipv4_mapped().map_or_else(
            || {
                ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
            },
            v4,
        ),
        Err(_) => bare == "localhost" || bare.ends_with(".localhost"),
    }
}

/// 清单里的地址能不能访问：清单由第三方维护，不能借它访问内网。
fn check_listed(url: &str, list: &str) -> Result<(), String> {
    let host = |url: &str| Url::parse(url).ok()?.host_str().map(str::to_owned);
    let target = host(url).ok_or_else(|| "清单里有写错的地址".to_owned())?;
    if is_internal(&target) && host(list).as_ref() != Some(&target) {
        return Err(format!("清单里的地址 {} 指向内网，不访问", shown(url)));
    }
    Ok(())
}

/// 访问这个地址要带的请求头。
fn headers(network: &Network, url: &str) -> Option<Vec<(String, Option<String>)>> {
    let headers = network.github_headers.iter();
    let headers = headers.map(|(key, value)| (key.clone(), Some(value.clone())));
    (is_github(url) && !network.github_headers.is_empty()).then(|| headers.collect())
}

async fn get(network: &Network, url: &str) -> Result<String, String> {
    let name = shown(url);
    let client = HttpClient::new(ClientOptions {
        headers: headers(network, url),
        proxy: network.proxy.clone(),
        timeout: Some(network.timeout),
        ..ClientOptions::default()
    });
    let options = RequestOptions {
        timeout: Some(network.timeout * 4),
        ..RequestOptions::default()
    };
    let mut response = client
        .request_stream(Method::GET, url, options)
        .await
        .map_err(|error| format!("文件 {name} 下载失败：{error}"))?;
    if response.status() != 200 {
        return Err(format!(
            "文件 {name} 下载失败：状态码 {}",
            response.status().as_u16()
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("文件 {name} 没有读完：{}", mp_http::HttpError::from(error)))?
    {
        if body.len() + chunk.len() > MAX_FILE_BYTES {
            return Err(format!("文件 {name} 太大，不是识别词"));
        }
        body.extend_from_slice(&chunk);
    }
    check_text(body).map_err(|reason| format!("文件 {name} {reason}"))
}

/// 内容是不是文本；网页、空内容与限流提示都不算。
fn check_text(body: Vec<u8>) -> Result<String, &'static str> {
    let text = String::from_utf8(body).map_err(|_| "不是 UTF-8 文本")?;
    if is_blank(&text) {
        return Err("是空的");
    }
    if text.contains('\0') {
        return Err("不是文本");
    }
    let lower = text.trim_start_matches('\u{feff}').to_lowercase();
    let start = lower.trim_start();
    if lower.contains("doctype html")
        || ["<html", "<head", "<?xml"]
            .iter()
            .any(|tag| start.starts_with(tag))
    {
        return Err("返回的是网页，不是识别词");
    }
    if text.contains("try again later") {
        return Err("暂时不能访问，对方要求稍后再试");
    }
    Ok(text)
}

/// 一份词表，按行拆开。
fn words(text: &str) -> Result<Vec<String>, &'static str> {
    if matches!(serde_json::from_str(text), Ok(Value::Object(_))) {
        return Err("返回的是 JSON，不是识别词");
    }
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| line.trim_end_matches('\r').to_owned())
        .collect();
    if lines
        .iter()
        .any(|line| line.chars().count() > MAX_LINE_CHARS)
    {
        return Err("有特别长的行，不是识别词");
    }
    Ok(lines)
}

/// 词表清单：词表名到地址。
fn mapping(text: &str, list: &str) -> Result<Vec<(String, String)>, String> {
    let name = shown(list);
    let Ok(Value::Object(items)) = serde_json::from_str(text) else {
        return Err(format!(
            "清单 {name} 格式不对，应为 词表名 -> 词表地址 的 JSON 对象"
        ));
    };
    if items.is_empty() {
        return Err(format!("清单 {name} 是空的"));
    }
    let mut files = Vec::with_capacity(items.len());
    for (label, url) in items {
        let url = url.as_str().map(str::trim).unwrap_or_default();
        if url.is_empty() {
            return Err(format!("清单 {name} 格式不对：词表地址必须是非空字符串"));
        }
        check_listed(url, list)?;
        files.push((label, url.to_owned()));
    }
    info!("清单 {name} 里有 {} 个词表", files.len());
    Ok(files)
}

/// 依次下载全部地址，任何一个失败就整体失败。
async fn fetch_once(network: &Network, urls: &[&str]) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let mut files = 0;
    for url in urls {
        let listed = if url.to_lowercase().ends_with(".json") {
            let list = real_url(url);
            let items = mapping(&get(network, &list).await?, &list)?;
            items.into_iter().map(|(_, url)| url).collect()
        } else {
            vec![(*url).to_owned()]
        };
        files += listed.len();
        if files > MAX_FILES {
            return Err(format!("词表超过 {MAX_FILES} 个"));
        }
        for url in listed {
            let url = real_url(&url);
            let text = get(network, &url).await?;
            let found = words(&text).map_err(|reason| format!("文件 {} {reason}", shown(&url)))?;
            info!("词表 {} 有 {} 行", shown(&url), found.len());
            lines.extend(found);
            if lines.len() > MAX_LINES {
                return Err(format!("识别词超过 {MAX_LINES} 行"));
            }
        }
    }
    Ok(lines)
}

/// 下载全部地址，失败时整体重试；`urls` 一行一个。
pub(crate) async fn fetch(network: &Network, urls: &str) -> Result<Vec<String>, String> {
    let urls: Vec<&str> = urls
        .split('\n')
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .collect();
    let mut delay = network.retry_delay;
    let mut left = TRIES;
    let lines = loop {
        left -= 1;
        match fetch_once(network, &urls).await {
            Err(reason) if left > 0 => {
                warn!("{reason}，{} 秒后重试", delay.as_secs());
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            result => break result?,
        }
    };
    // 试编译占 CPU，放到阻塞线程。
    tokio::task::spawn_blocking(move || affordable(lines))
        .await
        .map_err(|_| "检查识别词时发生内部错误".to_owned())
        .map(|(lines, skipped)| {
            if skipped > 0 {
                warn!("有 {skipped} 行识别词的正则太大，识别时会占用大量内存，没有写入");
            }
            lines
        })
}

/// 识别时要编译的正则是否都不超过 `limit`。写坏的正则编译不出来，识别时会被忽略，不占内存。
fn fits(line: &str, limit: usize) -> bool {
    let Ok(Some(parts)) = custom_word_parts(line) else {
        return true;
    };
    parts.patterns.iter().all(|(_, pattern)| {
        match RegexBuilder::new(pattern)
            .delegate_size_limit(limit)
            .build()
        {
            Err(fancy_regex::Error::CompileError(error)) => !matches!(
                *error,
                fancy_regex::CompileError::InnerError(ref inner) if inner.size_limit().is_some()
            ),
            _ => true,
        }
    })
}

/// 去掉编译后太大的行，返回留下的与去掉的行数。
fn affordable(lines: Vec<String>) -> (Vec<String>, usize) {
    let total = lines.len();
    let mut large = 0;
    let kept: Vec<String> = lines
        .into_iter()
        .filter(|line| {
            if fits(line, LARGE_REGEX_BYTES) {
                return true;
            }
            large += 1;
            large <= MAX_LARGE && fits(line, MAX_REGEX_BYTES)
        })
        .collect();
    let skipped = total - kept.len();
    (kept, skipped)
}

#[cfg(test)]
mod tests;
