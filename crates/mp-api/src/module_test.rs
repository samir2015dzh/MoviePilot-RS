//! 模块连接测试（Python `ModuleManager.test` 与各模块的 `test`）。
//!
//! 未启用、未知或不移植的模块返回失败且没有说明，与 Python 对未运行模块的约定相同。
//!
//! 照搬的 Python 行为：TheMovieDb 与 Fanart 返回 4xx、5xx 时提示为网络连接失败，只有其余非 200 的响应带错误码；
//! 豆瓣只要有响应就算成功；企业微信取令牌重试用尽时为 500。
//!
//! 与 Python 的差异：
//!
//! - 失败说明经过 [`Scrubber`]，配置里的密钥与地址中的凭据换成 `***`；Python 直接给出异常文本。
//! - `PostgreSQL` 失败时只说明错误类别，不含连接地址与账号。
//! - 企业微信智能机器人模式尚未移植，按初始化失败提示。

use std::path::Path;
use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_message::channel::ChannelKind;
use mp_naming::directory::DirectoryConf;
use mp_notify::config::NotifyClient;
use mp_storage::instances::{StorageRecord, resolve_storage};
use serde_json::Value;

use crate::AppState;
use crate::operations::ProbeRequest;
use crate::response::ApiError;
use crate::routes::history::storage_records;
use crate::routes::settings::is_secret_key;
use crate::routes::system::{module_states, system_config};

/// 本地存储支持的整理方式。
const LOCAL_TRANSFER_TYPES: [&str; 5] = ["copy", "move", "link", "softlink", "reflink"];
const MASK: &str = "***";

type Outcome = Result<(bool, String), ApiError>;

/// 运行一个模块的连接测试，返回是否成功与说明。
pub(crate) async fn run(state: &AppState, module_id: &str) -> Outcome {
    let service = state.auth()?;
    let states = module_states(&service).await?;
    if !states
        .iter()
        .any(|module| module.active && module.spec["id"] == module_id)
    {
        return Ok((false, String::new()));
    }
    match module_id {
        "DoubanModule" => douban(state).await,
        "FanartModule" => fanart(state).await,
        "TheMovieDbModule" => themoviedb(state, &service).await,
        "FileManagerModule" => file_manager(&service).await,
        "FilterModule" => Ok((true, "模块无需探测".to_owned())),
        "IndexerModule" => Ok(indexer(state).await),
        "PostgreSQLModule" => Ok(postgresql(&service).await),
        "EmbyModule" => emby(state, &service).await,
        "QbittorrentModule" => qbittorrent(state, &service).await,
        "TelegramModule" => notification(state, &service, ChannelKind::Telegram).await,
        "WechatModule" => notification(state, &service, ChannelKind::Wechat).await,
        "WechatClawBotModule" => notification(state, &service, ChannelKind::WechatClawBot).await,
        _ => Ok((false, String::new())),
    }
}

fn failed(message: impl Into<String>) -> (bool, String) {
    (false, message.into())
}

/// `requests.Response` 只在状态码小于 400 时为真。
fn truthy_response(status: Option<u16>) -> Option<u16> {
    status.filter(|status| *status < 400)
}

async fn douban(state: &AppState) -> Outcome {
    let request = ProbeRequest {
        url: "https://movie.douban.com/".to_owned(),
        user_agent: None,
        proxy: None,
    };
    Ok(match state.operations().probe.status(request).await {
        Some(_) => (true, String::new()),
        None => failed("豆瓣网络连接失败"),
    })
}

async fn fanart(state: &AppState) -> Outcome {
    let request = ProbeRequest {
        url: "https://webservice.fanart.tv".to_owned(),
        user_agent: None,
        proxy: None,
    };
    let status = state.operations().probe.status(request).await;
    Ok(match truthy_response(status) {
        Some(200) => (true, String::new()),
        Some(status) => failed(format!("无法连接fanart，错误码：{status}")),
        None => failed("fanart网络连接失败"),
    })
}

async fn themoviedb(state: &AppState, service: &AuthService) -> Outcome {
    let (domain, request) = {
        let settings = service.settings();
        let domain = settings.tmdb_api_domain.clone();
        let request = ProbeRequest {
            url: format!(
                "https://{domain}/3/movie/550?api_key={}",
                settings.tmdb_api_key
            ),
            user_agent: Some(mp_config::NORMAL_USER_AGENT.to_owned()),
            proxy: mp_http::proxy_from_settings(&settings),
        };
        (domain, request)
    };
    let status = state.operations().probe.status(request).await;
    // 反向代理的域名可以写成 `账号:口令@域名`。
    let shown = clean_urls(&format!("https://{domain}"));
    let domain = shown.strip_prefix("https://").unwrap_or(&shown);
    Ok(match truthy_response(status) {
        Some(200) => (true, String::new()),
        Some(status) => failed(format!("无法连接 {domain}，错误码：{status}")),
        None => failed(format!("{domain} 网络连接失败")),
    })
}

async fn file_manager(service: &AuthService) -> Outcome {
    let directories = DirectoryConf::list(&system_config(service, "Directories").await?);
    let records = storage_records(service).await?;
    let problem = tokio::task::spawn_blocking(move || check_directories(&directories, &records))
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(problem.map_or((true, String::new()), failed))
}

/// 目录配置的首个问题。
fn check_directories(directories: &[DirectoryConf], records: &[StorageRecord]) -> Option<String> {
    if directories.is_empty() {
        return Some("未设置任何目录".to_owned());
    }
    directories
        .iter()
        .find_map(|directory| check_directory(directory, records))
}

fn check_directory(conf: &DirectoryConf, records: &[StorageRecord]) -> Option<String> {
    let filled = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
    let name = conf.name.as_deref().unwrap_or("None");
    let local = |storage: &Option<String>| storage.as_deref() == Some("local");
    let transfer_type = filled(&conf.transfer_type);

    let Some(download) = filled(&conf.download_path) else {
        return Some(format!("{name} 的下载目录未设置"));
    };
    if local(&conf.storage) && !Path::new(&download).exists() {
        return Some(format!("{name} 的下载目录 {download} 不存在"));
    }
    if let Some(transfer_type) = &transfer_type {
        let Some(library) = filled(&conf.library_path) else {
            return Some(format!("{name} 的媒体库目录未设置"));
        };
        if local(&conf.library_storage) && !Path::new(&library).exists() {
            return Some(format!("{name} 的媒体库目录 {library} 不存在"));
        }
        let action = match transfer_type.as_str() {
            "link" => Some("硬链接"),
            "reflink" => Some("引用链接"),
            _ => None,
        };
        if let Some(action) = action
            && local(&conf.storage)
            && local(&conf.library_storage)
            && !mp_storage::system::is_same_disk(Path::new(&download), Path::new(&library))
        {
            return Some(format!(
                "{name} 的下载目录 {download} 与媒体库目录 {library} 不在同一磁盘，无法{action}"
            ));
        }
    }
    // 只有本地存储，自身总是可用；没有对应实现的存储不检查。
    let storage = filled(&conf.storage)?;
    let transfer_type = transfer_type?;
    (resolve_storage(records, &storage).is_local()
        && !LOCAL_TRANSFER_TYPES.contains(&transfer_type.as_str()))
    .then(|| format!("{name} 的存储不支持 {transfer_type} 整理方式"))
}

async fn indexer(state: &AppState) -> (bool, String) {
    // 站点资源没有启动或读取失败时，同样没有可用站点。
    let indexers = match state.sites_api() {
        Ok(sites) => sites.indexers().await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    if indexers.is_empty() {
        failed("未配置站点或未通过用户认证")
    } else {
        (true, String::new())
    }
}

async fn postgresql(service: &AuthService) -> (bool, String) {
    match sqlx::query("SELECT 1").execute(service.pool()).await {
        Ok(_) => (true, String::new()),
        Err(error) => failed(format!("PostgreSQL连接失败：{}", database_problem(&error))),
    }
}

/// 数据库错误的类别；原始错误可能带连接地址与账号。
fn database_problem(error: &sqlx::Error) -> &'static str {
    match error {
        sqlx::Error::Database(_) => "数据库返回错误",
        sqlx::Error::Io(_) => "网络连接错误",
        sqlx::Error::Tls(_) => "TLS 连接错误",
        sqlx::Error::PoolTimedOut => "等待连接超时",
        sqlx::Error::PoolClosed => "连接池已关闭",
        _ => "未知错误",
    }
}

/// 模块的全部启用实例都没有建成（Python 此时模块处于失败状态，提示首个错误）。
fn load_failure(error: &str) -> (bool, String) {
    failed(if error.is_empty() {
        "模块初始化或重载失败".to_owned()
    } else {
        format!("模块初始化或重载失败：{error}")
    })
}

async fn emby(state: &AppState, service: &Arc<AuthService>) -> Outcome {
    let scrubber = Scrubber::for_config(&system_config(service, "MediaServers").await?);
    let runtime = state.mediaserver(service).await?;
    let module = runtime.module();
    let outcome = match module.get_init_errors().first() {
        Some((_, error)) if module.get_instances().is_empty() => load_failure(error),
        _ => module.test().await.unwrap_or_default(),
    };
    Ok(scrubber.outcome(outcome))
}

async fn qbittorrent(state: &AppState, service: &Arc<AuthService>) -> Outcome {
    let scrubber = Scrubber::for_config(&system_config(service, "Downloaders").await?);
    let runtime = state.downloader(service).await?;
    let module = runtime.qbittorrent();
    let outcome = match module.get_init_errors().first() {
        Some((_, error)) if module.get_instances().is_empty() => load_failure(error),
        _ => module.test().await.unwrap_or_default(),
    };
    Ok(scrubber.outcome(outcome))
}

async fn notification(state: &AppState, service: &AuthService, kind: ChannelKind) -> Outcome {
    let scrubber = Scrubber::for_config(&system_config(service, "Notifications").await?);
    let messages = state.messages()?;
    let title = kind.module().1;
    let channels: Vec<_> = messages
        .channels()
        .into_iter()
        .filter(|channel| channel.kind == kind)
        .collect();
    let failures = messages.init_failures();
    if let Some(failure) = failures.iter().find(|f| f.kind == kind.as_type()) {
        let outcome = if channels.is_empty() {
            load_failure(&failure.error)
        } else {
            let name = failure.name.as_deref().filter(|name| !name.is_empty());
            let name = name.unwrap_or("未命名");
            failed(format!("初始化{title} {name} 失败：{}", failure.error))
        };
        return Ok(scrubber.outcome(outcome));
    }
    if channels.is_empty() {
        return Ok(failed(""));
    }
    for channel in channels {
        let (ready, message) = match &channel.instance.client {
            NotifyClient::Telegram(client) => (client.get_state(), String::new()),
            NotifyClient::Wechat(client) => match client.get_state().await {
                Ok(ready) => (ready, String::new()),
                Err(error) => {
                    let error = scrubber.clean(&error.to_string());
                    return Err(ApiError::internal(&format!("企业微信测试失败：{error}")));
                }
            },
            NotifyClient::WechatClawBot(client) => {
                let (ready, message) = client.test_connection().await;
                let message = match message {
                    Value::Null => String::new(),
                    Value::String(text) => text,
                    other => other.to_string(),
                };
                (ready, message)
            }
        };
        if !ready {
            let name = channel.instance.conf.name.as_deref().unwrap_or("None");
            let suffix = if message.is_empty() {
                String::new()
            } else {
                format!("：{message}")
            };
            return Ok(scrubber.outcome(failed(format!("{title} {name} 未就绪{suffix}"))));
        }
    }
    Ok((true, String::new()))
}

/// 从说明文字里去掉凭据：配置中敏感字段的值，以及地址里的账号口令与查询参数。
#[derive(Debug)]
pub(crate) struct Scrubber {
    /// 敏感值，长的在前
    secrets: Vec<String>,
}

impl Scrubber {
    /// 收集一份配置里全部敏感字段的值。
    pub(crate) fn for_config(config: &Value) -> Self {
        let mut secrets = Vec::new();
        collect_secrets(config, false, &mut secrets);
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        Self { secrets }
    }

    fn outcome(&self, (success, message): (bool, String)) -> (bool, String) {
        (success, self.clean(&message))
    }

    pub(crate) fn clean(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.secrets {
            text = text.replace(secret.as_str(), MASK);
        }
        clean_urls(&text)
    }
}

fn collect_secrets(value: &Value, secret: bool, out: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, item) in object {
                collect_secrets(item, secret || is_secret_key(key), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_secrets(item, secret, out);
            }
        }
        Value::String(text) if secret && !text.trim().is_empty() => {
            out.push(text.trim().to_owned());
            let encoded: String = form_urlencoded::byte_serialize(text.trim().as_bytes()).collect();
            if encoded != text.trim() {
                out.push(encoded);
            }
        }
        _ => {}
    }
}

/// 地址里的 `账号:口令@` 与查询参数换成 `***`。
fn clean_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, tail) = rest.split_at(at + "://".len());
        out.push_str(before);
        let boundary = |c: char| {
            c.is_whitespace() || !c.is_ascii() || matches!(c, '"' | '\'' | '<' | '>' | ')' | '(')
        };
        let end = tail.find(boundary).unwrap_or(tail.len());
        let (url, after) = tail.split_at(end);
        let authority_end = url.find(['/', '?', '#']).unwrap_or(url.len());
        let (authority, path) = url.split_at(authority_end);
        match authority.rsplit_once('@') {
            Some((_, host)) => {
                out.push_str(MASK);
                out.push('@');
                out.push_str(host);
            }
            None => out.push_str(authority),
        }
        match path.split_once('?') {
            Some((path, _)) => {
                out.push_str(path);
                out.push('?');
                out.push_str(MASK);
            }
            None => out.push_str(path),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn messages_carry_no_credentials() {
        let scrubber = Scrubber::for_config(&json!([
            {"name": "甲", "config": {"host": "http://127.0.0.1:1", "apikey": "synthetic key/1"}},
            {"config": {"username": "admin", "password": "synthetic-password"}},
            {"config": {"TELEGRAM_TOKEN": "1:synthetic", "nested": [{"secret": ["synthetic"]}]}},
        ]));
        for (text, want) in [
            ("无法连接Emby服务器：甲", "无法连接Emby服务器：甲"),
            ("key synthetic key/1 坏", "key *** 坏"),
            ("key synthetic+key%2F1 坏", "key *** 坏"),
            ("口令synthetic-password。", "口令***。"),
            (
                "GET https://api.example.org/bot1:synthetic/getMe 失败",
                "GET https://api.example.org/bot***/getMe 失败",
            ),
            (
                "http://user:pw@host:1/a?token=1&b=2，以及 http://host/b",
                "http://***@host:1/a?***，以及 http://host/b",
            ),
            ("(http://a?x=1)与://", "(http://a?***)与://"),
        ] {
            assert_eq!(scrubber.clean(text), want, "{text}");
        }
    }

    #[test]
    fn database_errors_are_reduced_to_a_category() {
        let error = sqlx::Error::Configuration("postgresql://u:synthetic@host/db".into());
        assert_eq!(database_problem(&error), "未知错误");
        assert_eq!(database_problem(&sqlx::Error::PoolTimedOut), "等待连接超时");
    }
}
