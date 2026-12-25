//! 裁定去掉的功能是否还在使用。清单以交接仓的裁定为准，注释里是工单号，不在这里自行增加。

use std::collections::BTreeSet;

use mp_config::{Environment, Settings, dotenv};
use mp_message::channel_settings::{self, CHANNEL_SETTINGS_KEY};
use mp_message::config::NOTIFICATIONS_KEY;
use serde_json::{Map, Value};
use sqlx::PgConnection;

use crate::reader::{Configs, Reader, describe, system_configs};
use crate::redact::Redactor;
use crate::report::{Item, Level};

pub const ITEM: (&str, &str) = ("removed", "已经去掉的功能");

/// 配置键、名称与保留的类型：通知渠道（#11）、媒体服务器（#14）、下载器与存储（#18）。
const SERVICES: [(&str, &str, &[&str], &str); 4] = [
    (
        "Notifications",
        "通知渠道",
        &["telegram", "wechat", "wechatclawbot"],
        "只保留 Telegram、企业微信和微信 ClawBot",
    ),
    ("MediaServers", "媒体服务器", &["emby"], "只保留 Emby"),
    (
        "Downloaders",
        "下载器",
        &["qbittorrent"],
        "只保留 qBittorrent",
    ),
    ("Storages", "存储", &["local"], "只保留本地存储"),
];

/// 已经去掉的元数据来源（#20）。
const MEDIA_SOURCES: [&str; 4] = ["bangumi", "anilist", "imdb", "tvdb"];

/// 已经做成内置功能的插件，切换后直接可用。
const BUILTIN_PLUGINS: &[&str] = &[
    "AutoSignIn",        // #105
    "DownloadSiteTag",   // #99
    "DownloaderHelper",  // #102
    "EpisodeGroupMeta",  // #103
    "RemoteIdentifiers", // #101
    "SiteStatistic",     // #104
    "SubscribeGroup",    // #100
    "USyncIdentifiers",  // #101
];
/// 切换稳定后才做的插件（#107）。
const LATER_PLUGINS: [&str; 1] = ["AIRecognizerEnhancer"];
/// 分类策略的配置键。
const CLASSIFICATION_KEY: &str = "MediaClassificationPolicy";
/// 站点自动更新：用保存的账号密码登录取 Cookie，随内置浏览器一起去掉（#118）。
const SITE_REFRESH: &str = "SiteRefresh";

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn services(item: &mut Item, redactor: &Redactor, value: &Value, index: usize) {
    let (_, label, kept, rule) = SERVICES[index];
    for entry in value.as_array().into_iter().flatten() {
        let kind = text(entry, "type");
        if kind.is_empty() || kept.contains(&kind) {
            continue;
        }
        // 存储没有启用开关，填过连接设置就算在用；很早的版本会自动带上一批空的条目。
        let empty = |value: &Value| value.is_null() || value.as_object().is_some_and(Map::is_empty);
        let enabled = match entry.get("enabled") {
            Some(enabled) => !matches!(enabled, Value::Null | Value::Bool(false)),
            None => !empty(&entry["config"]),
        };
        let level = if enabled { Level::Action } else { Level::Info };
        let state = if enabled { "" } else { "（没有启用）" };
        item.push(
            level,
            format!(
                "{label}{}（类型 {}）在 Rust 版里不可用{state}：{rule}",
                redactor.snippet(text(entry, "name")),
                redactor.clean(kind)
            ),
            if enabled {
                "换成保留的类型，或在 Python 版的设置里删掉它"
            } else {
                ""
            },
        );
    }
}

/// 企业微信智能机器人模式还没有移植，切换后这个渠道收发都不行。
fn wechat_bots(item: &mut Item, redactor: &Redactor, value: &Value) {
    for entry in value.as_array().into_iter().flatten() {
        if text(entry, "type") == "wechat"
            && entry["enabled"] == true
            && text(&entry["config"], "WECHAT_MODE") == "bot"
        {
            item.action(
                format!(
                    "通知渠道{}是企业微信智能机器人模式，Rust 版还不支持，切换后不能收发消息",
                    redactor.snippet(text(entry, "name"))
                ),
                "改用企业微信应用模式，或换成 Telegram、微信 ClawBot",
            );
        }
    }
}

fn directories(item: &mut Item, redactor: &Redactor, value: &Value) {
    for entry in value.as_array().into_iter().flatten() {
        for (key, label) in [("storage", "下载目录"), ("library_storage", "媒体库目录")] {
            let storage = text(entry, key);
            if !matches!(storage, "" | "local") {
                item.action(
                    format!(
                        "目录设置{}的{label}放在存储 {} 上，Rust 版只支持本地存储",
                        redactor.snippet(text(entry, "name")),
                        redactor.clean(storage)
                    ),
                    "改用本地目录，或删掉这条目录设置",
                );
            }
        }
    }
}

/// 官方版的音乐功能与关键词分类条件，Rust 版都没有。
async fn official_only(
    conn: &mut PgConnection,
    item: &mut Item,
    configs: &Configs,
) -> Result<(), sqlx::Error> {
    let subscriptions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM public.subscribe WHERE type = '音乐'")
            .fetch_one(conn)
            .await?;
    let directories = configs.get("Directories").as_array();
    let directories = directories
        .into_iter()
        .flatten()
        .filter(|entry| text(entry, "media_type") == "音乐")
        .count();
    if subscriptions > 0 || directories > 0 {
        item.action(
            format!(
                "用到了官方版的音乐功能（音乐订阅 {subscriptions} 条、音乐目录 {directories} 条），Rust 版不处理音乐"
            ),
            "确认可以先不用；这些设置和记录都留着不动，退回官方版后照常使用",
        );
    }
    let rules = configs.get(CLASSIFICATION_KEY)["active"]["rules"].as_array();
    let keywords = rules
        .into_iter()
        .flatten()
        .filter(|rule| rule["when"].to_string().contains("\"media.keywords\""))
        .count();
    if keywords > 0 {
        item.action(
            format!(
                "有 {keywords} 条分类规则用了「关键词」条件，Rust 版不获取关键词，它们不会命中"
            ),
            "改用标题、风格等条件，或确认这些媒体可以落到后面的规则和兜底分类",
        );
    }
    Ok(())
}

fn plugins(item: &mut Item, installed: &BTreeSet<String>) {
    let list = |ids: Vec<&String>| {
        ids.iter()
            .map(|id| id.as_str())
            .collect::<Vec<_>>()
            .join("、")
    };
    let known = |ids: &[&str], id: &String| ids.contains(&id.as_str());
    let (builtin, rest): (Vec<_>, Vec<_>) = installed
        .iter()
        .filter(|id| *id != SITE_REFRESH)
        .partition(|id| known(BUILTIN_PLUGINS, id));
    let (later, gone): (Vec<_>, Vec<_>) =
        rest.into_iter().partition(|id| known(&LATER_PLUGINS, id));
    if !gone.is_empty() {
        item.action(
            format!(
                "Rust 版没有插件市场，也不能安装插件，这些插件切换后不可用：{}",
                list(gone)
            ),
            "确认可以不用它们；定时任务、签到这类依赖插件的事要另外安排",
        );
    }
    if !later.is_empty() {
        item.action(
            format!(
                "这些插件要等切换稳定后才做，刚切换时不可用：{}",
                list(later)
            ),
            "确认可以先不用，或推迟切换",
        );
    }
    if !builtin.is_empty() {
        item.info(format!(
            "这些插件已经是 Rust 版的内置功能，切换后可用，设置与数据直接沿用：{}",
            list(builtin)
        ));
    }
}

/// 配置里的开关，按 Python 的真假判断。
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

/// 内置浏览器去掉以后（#118）会不一样的站点：只读名称与账号行数，账号密码不进结果。
async fn sites(
    conn: &mut PgConnection,
    item: &mut Item,
    settings: &Settings,
    redactor: &Redactor,
) -> Result<(), sqlx::Error> {
    let address = settings.flaresolverr_url.as_deref().unwrap_or_default();
    if address.trim().is_empty() {
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name::text FROM public.site WHERE render <> 0 ORDER BY id")
                .fetch_all(&mut *conn)
                .await?;
        if !names.is_empty() {
            let names: Vec<_> = names.iter().map(|name| redactor.snippet(name)).collect();
            item.review(
                format!(
                    "这些站点开着浏览器仿真，却没有填 FLARESOLVERR_URL：{}。Rust 版没有内置浏览器，只能用 \
                     FlareSolverr 打开它们，没有时测试站点、签到和生成 RSS 都会失败",
                    names.join("、")
                ),
                "不需要的，在站点编辑里关掉浏览器仿真（Rust 版里叫「用 FlareSolverr 打开」）；需要的，装好 \
                 FlareSolverr 并填写地址（Rust 版在「设定 → 站点」）",
            );
        }
    }

    let accounts: Vec<Value> = sqlx::query_scalar(
        "SELECT config_data FROM public.plugininstance \
         WHERE source_plugin_id = $1 AND is_enabled AND config_data IS NOT NULL",
    )
    .bind(SITE_REFRESH)
    .fetch_all(&mut *conn)
    .await?;
    let lines: usize = accounts
        .iter()
        .filter(|config| truthy(&config["enabled"]))
        .map(|config| {
            let lines = text(config, "siteconf").lines();
            lines.filter(|line| !line.trim().is_empty()).count()
        })
        .sum();
    if lines > 0 {
        item.review(
            format!(
                "站点自动更新（SiteRefresh）启用着，填了 {lines} 行账号。Rust 版没有这个功能，切换后不会再自动登录换 \
                 Cookie"
            ),
            "改用 CookieCloud 同步，或在 Cookie 失效时手动更新；原来的设置不会被改动",
        );
    }
    Ok(())
}

/// 环境变量优先，其次 `app.env` 的原文。
fn raw_setting(env: &Environment, name: &str) -> Option<String> {
    if let Some(value) = env.var(name) {
        return Some(value.to_owned());
    }
    dotenv::read_values(&env.env_file(), env.vars())
        .ok()?
        .into_iter()
        .find(|(key, _)| key == name)?
        .1
}

fn settings_leftovers(item: &mut Item, env: &Environment) {
    for name in ["SEARCH_SOURCE", "RECOGNIZE_SOURCE", "SCRAP_SOURCE"] {
        let raw = raw_setting(env, name).unwrap_or_default().to_lowercase();
        let removed: Vec<&str> = raw
            .split(',')
            .map(str::trim)
            .filter(|source| MEDIA_SOURCES.contains(source))
            .collect();
        if !removed.is_empty() {
            item.info(format!(
                "{name} 里写了已经去掉的来源 {}，启动时会自动去掉，不用处理",
                removed.join("、")
            ));
        }
    }
    // #21：缓存后端只剩进程内缓存。
    let cache = raw_setting(env, "CACHE_BACKEND_TYPE").unwrap_or_default();
    if cache.trim().eq_ignore_ascii_case("redis") {
        item.info("CACHE_BACKEND_TYPE 写的是 redis，这项设置已经没有作用，Redis 可以停掉");
    }
}

async fn database(
    conn: &mut PgConnection,
    item: &mut Item,
    settings: &Settings,
    redactor: &Redactor,
) -> Result<(), sqlx::Error> {
    let mut keys: Vec<&str> = SERVICES.iter().map(|service| service.0).collect();
    keys.extend([
        "Directories",
        "UserInstalledPlugins",
        CHANNEL_SETTINGS_KEY,
        CLASSIFICATION_KEY,
    ]);
    let configs = system_configs(conn, &keys).await?;
    configs.report_broken(item);
    // 官方版 v3.3 起渠道以 ChannelSettings 为准，启动时折算成 Notifications；旧的 Notifications 不再更新。
    let settings_of_channels = configs.get(CHANNEL_SETTINGS_KEY);
    let channels = channel_settings::project(settings_of_channels).map(Value::Array);
    for (index, service) in SERVICES.iter().enumerate() {
        let value = match &channels {
            Some(channels) if service.0 == NOTIFICATIONS_KEY => channels,
            _ => configs.get(service.0),
        };
        if service.0 == NOTIFICATIONS_KEY {
            wechat_bots(item, redactor, value);
        }
        services(item, redactor, value, index);
    }
    for (name, limit) in channel_settings::limits(settings_of_channels) {
        item.review(
            format!("通知渠道{}{limit}", redactor.snippet(&name)),
            "确认可以接受；不能接受就先在官方版里改成对应的设置",
        );
    }
    directories(item, redactor, configs.get("Directories"));

    official_only(&mut *conn, item, &configs).await?;

    let mut installed: BTreeSet<String> = configs
        .get("UserInstalledPlugins")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| redactor.clean(id))
        .collect();
    let instances: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT source_plugin_id::text FROM public.plugininstance WHERE is_enabled",
    )
    .fetch_all(&mut *conn)
    .await?;
    installed.extend(instances.iter().map(|id| redactor.clean(id)));
    plugins(item, &installed);
    if installed.contains(SITE_REFRESH) {
        item.info("插件 SiteRefresh（站点自动更新）已经去掉，它的设置留着不动，也不再使用");
    }
    sites(conn, item, settings, redactor).await?;

    let sources: Vec<String> = MEDIA_SOURCES.iter().map(|s| (*s).to_owned()).collect();
    let subscriptions: Vec<(String, String)> = sqlx::query_as(
        "SELECT media_source::text, name::text FROM public.subscribe \
         WHERE media_source = ANY($1) ORDER BY id",
    )
    .bind(sources)
    .fetch_all(&mut *conn)
    .await?;
    for (source, name) in subscriptions {
        item.action(
            format!(
                "订阅{}用的是已经去掉的来源 {source}",
                redactor.snippet(&name)
            ),
            "在 Python 版里删掉它，改用 TheMovieDb 或豆瓣的条目重新订阅",
        );
    }

    // GitHub 授权登录不移植（#97 的裁定）；只看有没有，不读内容。
    let github: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.systemconfig WHERE key = 'GithubAuth' \
         AND value IS NOT NULL AND value::text NOT IN ('null', '{}', '\"\"'))",
    )
    .fetch_one(&mut *conn)
    .await?;
    if github {
        item.action(
            "用过 GitHub 授权登录，Rust 版没有这个功能，之前的授权不再使用",
            "需要访问 GitHub 时改在 app.env 里填 GITHUB_TOKEN",
        );
    }
    Ok(())
}

pub async fn check(
    reader: &mut Reader,
    env: &Environment,
    settings: &Settings,
    redactor: &Redactor,
) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    settings_leftovers(&mut item, env);
    match reader.begin().await {
        Err(reason) => item.unknown(format!("没能读取数据库里的设置：{reason}"), ""),
        Ok(mut tx) => {
            match database(&mut tx, &mut item, settings, redactor).await {
                Ok(()) => {
                    item.summary =
                        "查了通知渠道、媒体服务器、下载器、存储、目录、插件、站点、订阅来源和 GitHub 授权"
                            .into();
                }
                Err(error) => item.unknown(
                    format!("没能查完数据库里的设置：{}", describe(&error)),
                    "用能读取全部表的用户连接后再检查",
                ),
            }
            let _ = tx.rollback().await;
        }
    }
    item
}
