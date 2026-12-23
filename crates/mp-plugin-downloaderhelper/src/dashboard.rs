//! 活动种子与实时速率两类仪表盘组件，每个目标下载器各一个。

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use mp_downloader::DownloaderConf;
use mp_downloader::pyfmt::truthy;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_plugin::{Dashboard, DashboardMeta};
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::Shared;
use crate::config::{Config, DEFAULT_DOWNLOADER, Widget};
use crate::fields::{Field, size};
use crate::torrent::{hash_of, tags_of};

/// 活动种子组件的标识前缀。
const ACTIVE: &str = "active_torrent_";
/// 实时速率组件的标识前缀。
const SPEED: &str = "speed_";
/// 剩余空间多久查一次。
const SPACE_TTL: Duration = Duration::from_mins(30);

const UPLOAD_ICON: &str = "M11 20H6.5q-2.28 0-3.89-1.57Q1 16.85 1 14.58q0-1.95 1.17-3.48q1.18-1.53 3.08-1.95q.63-2.3 2.5-3.72Q9.63 4 12 4q2.93 0 4.96 2.04Q19 8.07 19 11q1.73.2 2.86 1.5q1.14 1.28 1.14 3q0 1.88-1.31 3.19T18.5 20H13v-7.15l1.6 1.55L16 13l-4-4l-4 4l1.4 1.4l1.6-1.55Z";
const DOWNLOAD_ICON: &str = "M5 3h14a2 2 0 0 1 2 2v14c0 1.11-.89 2-2 2H5a2 2 0 0 1-2-2V5c0-1.1.9-2 2-2m3 14h8v-2H8zm8-7h-2.5V7h-3v3H8l4 4z";
const SPACE_ICON: &str = "M15 9H5V5h10m-3 14a3 3 0 0 1-3-3a3 3 0 0 1 3-3a3 3 0 0 1 3 3a3 3 0 0 1-3 3m5-16H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V7z";

/// 各下载器的剩余空间。
pub(crate) type Spaces = tokio::sync::Mutex<HashMap<String, (Instant, Option<Value>)>>;

/// 组件的目标下载器名称，“[系统默认]”换成实际的名称，去掉重复。
fn targets(shared: &Shared, widget: &Widget) -> Vec<String> {
    let configs = shared.downloaders.configs();
    let default = configs.iter().find(|conf| conf.is_default());
    let default = default.and_then(|conf| conf.name.clone());
    let mut names: Vec<String> = Vec::new();
    for target in &widget.targets {
        let name = if target == DEFAULT_DOWNLOADER {
            default.clone()
        } else {
            Some(target.clone())
        };
        if let Some(name) = name.filter(|name| !name.is_empty() && !names.contains(name)) {
            names.push(name);
        }
    }
    names.retain(|name| {
        let known = |conf: &&DownloaderConf| conf.name.as_ref() == Some(name);
        configs
            .iter()
            .find(known)
            .is_some_and(DownloaderConf::is_enabled)
            && shared.downloaders.instance(name).is_some()
    });
    names
}

/// 组件入口。
pub(crate) fn metas(shared: &Shared, config: &Config) -> Vec<DashboardMeta> {
    let of = |widget: &Widget, prefix: &str, title: &str| {
        let names = if widget.enabled {
            targets(shared, widget)
        } else {
            Vec::new()
        };
        let meta = |name: String| DashboardMeta {
            key: format!("{prefix}{name}"),
            name: format!("{title} #{name}"),
        };
        names.into_iter().map(meta).collect::<Vec<_>>()
    };
    let mut all = of(&config.active_widget, ACTIVE, "活动种子");
    all.extend(of(&config.speed_widget, SPEED, "实时速率"));
    all
}

fn map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// 组件内容；没有启用或不是目标下载器时为 `None`。
pub(crate) async fn show(
    shared: &Shared,
    config: &Config,
    spaces: &Spaces,
    tz: &TimeZone,
    key: &str,
) -> Option<Dashboard> {
    let find = |widget: &Widget, prefix: &str| {
        let name = key.strip_prefix(prefix).filter(|_| widget.enabled)?;
        targets(shared, widget)
            .into_iter()
            .find(|known| known == name)
    };
    let (name, title, width, refresh, active) =
        if let Some(name) = find(&config.active_widget, ACTIVE) {
            (
                name,
                "活动种子",
                &config.widget_size,
                &config.active_widget.refresh,
                true,
            )
        } else {
            let name = find(&config.speed_widget, SPEED)?;
            (
                name,
                "实时速率",
                &json!(4),
                &config.speed_widget.refresh,
                false,
            )
        };
    let client = shared.downloaders.instance(&name)?;
    let connected = client.api().is_some();
    let mut attrs = map(json!({"title": format!("{title} #{name}")}));
    if connected {
        attrs.insert("refresh".to_owned(), refresh.clone());
    }
    let elements = if active {
        let rows = if connected {
            active_rows(config, &client, tz).await
        } else {
            Vec::new()
        };
        active_elements(&config.fields, rows, connected)
    } else {
        speed_elements(&transfer(&client, spaces, &name).await)
    };
    Some(Dashboard {
        cols: map(
            json!({"cols": 12, "xxl": width, "xl": width, "lg": width, "md": width, "sm": 12, "xs": 12}),
        ),
        attrs,
        elements,
    })
}

/// 活动的与没下载完的任务，新添加的在前；有排除标签的不列出。
async fn active_rows(config: &Config, client: &Qbittorrent, tz: &TimeZone) -> Vec<Value> {
    let (mut torrents, failed) = client.get_torrents(None, Some("active"), None).await;
    if failed {
        return Vec::new();
    }
    let known: Vec<Option<String>> = torrents.iter().map(hash_of).collect();
    let (downloading, _) = client.get_torrents(None, Some("downloading"), None).await;
    let more = |torrent: &Value| hash_of(torrent).is_some_and(|hash| !known.contains(&Some(hash)));
    torrents.extend(downloading.into_iter().filter(more));
    torrents.retain(|torrent| !config.excludes(&tags_of(torrent)));
    torrents.sort_by_key(|torrent| Reverse(torrent.get("added_on").and_then(Value::as_i64)));
    if config.fields.is_empty() {
        return Vec::new();
    }
    let row = |torrent: &Value| {
        let cells = config.fields.iter().map(|field| {
            json!({"component": "td", "props": {"class": "whitespace-nowrap"}, "text": field.show(torrent, tz)})
        });
        json!({"component": "tr", "props": {"class": "text-sm"}, "content": cells.collect::<Vec<_>>()})
    };
    torrents.iter().map(row).collect()
}

fn active_elements(fields: &[Field], mut rows: Vec<Value>, connected: bool) -> Vec<Value> {
    if rows.is_empty() {
        let text = if connected {
            "暂无数据"
        } else {
            "目标下载器配置无效"
        };
        rows.push(json!({
            "component": "tr", "props": {"class": "text-sm"},
            "content": [{"component": "td", "props": {"colspan": fields.len(), "class": "text-center"}, "text": text}],
        }));
    }
    let head = fields.iter().map(|field| {
        json!({"component": "th", "props": {"class": "text-start ps-4"}, "text": field.title()})
    });
    vec![
        json!({
            "component": "style", "type": "text/css",
            "text": ".dashboard-active-torrent-widget .v-table__wrapper::-webkit-scrollbar {display: none;}",
        }),
        json!({
            "component": "VTable",
            "props": {
                "class": "dashboard-active-torrent-widget", "hover": true, "fixed-header": true, "density": "compact",
                "style": {"height": "242px"},
            },
            "content": [
                {"component": "thead", "content": head.collect::<Vec<_>>()},
                {"component": "tbody", "content": rows},
            ],
        }),
    ]
}

/// 下载器的传输信息，都是显示用的文字。
struct Transfer {
    download_speed: String,
    upload_speed: String,
    download_size: String,
    upload_size: String,
    free_space: String,
}

async fn transfer(client: &Qbittorrent, spaces: &Spaces, name: &str) -> Transfer {
    let zero = || "0.00B".to_owned();
    let mut shown = Transfer {
        download_speed: "0.00B/s".to_owned(),
        upload_speed: "0.00B/s".to_owned(),
        download_size: zero(),
        upload_size: zero(),
        free_space: zero(),
    };
    if client.api().is_none() {
        return shown;
    }
    if let Some(info) = client.transfer_info().await.filter(|info| !info.is_empty()) {
        shown.download_speed = format!("{}/s", size(info.get("dl_info_speed")));
        shown.upload_speed = format!("{}/s", size(info.get("up_info_speed")));
        shown.download_size = size(info.get("dl_info_data"));
        shown.upload_size = size(info.get("up_info_data"));
    }
    if let Some(free) = free_space(client, spaces, name).await {
        shown.free_space = size(Some(&free));
    }
    shown
}

async fn free_space(client: &Qbittorrent, spaces: &Spaces, name: &str) -> Option<Value> {
    let mut spaces = spaces.lock().await;
    if let Some((at, free)) = spaces.get(name)
        && at.elapsed() < SPACE_TTL
    {
        return free.clone();
    }
    match client.api()?.sync_maindata(&json!(0)).await {
        Ok(data) => {
            let state = data.get("server_state").filter(|state| truthy(state));
            let free =
                state.map(|state| state.get("free_space_on_disk").cloned().unwrap_or_default());
            spaces.insert(name.to_owned(), (Instant::now(), free.clone()));
            free
        }
        Err(cause) => {
            warn!("下载器[{name}] - 查询剩余空间失败：{cause}");
            None
        }
    }
}

fn speed_item(icon: &str, label: &str, value: &str, last: bool) -> Value {
    if value.is_empty() {
        return Value::Null;
    }
    let mut style = map(json!({
        "display": "grid", "grid-template-areas": "\"prepend content append\"",
        "grid-template-columns": "max-content 1fr auto",
    }));
    if !last {
        style.insert("padding-bottom".to_owned(), json!("16px"));
    }
    json!({
        "component": "div", "props": {"style": style},
        "content": [{
            "component": "div", "props": {"style": {"grid-area": "prepend", "height": "21px"}},
            "content": [{
                "component": "svg",
                "props": {
                    "class": "v-icon notranslate v-icon--size-default iconify iconify--mdi", "rounded": true,
                    "width": "1em", "height": "1em", "viewBox": "0 0 24 24", "style": {"top": "-1px"},
                },
                "content": [{"component": "path", "props": {"fill": "currentColor", "d": icon}}],
            }],
        }, {
            "component": "div", "props": {"style": {"grid-area": "content", "margin-left": "15px"}},
            "content": [{"component": "h6", "props": {"class": "text-sm font-weight-medium mb-1"}, "text": label}],
        }, {
            "component": "div", "props": {"style": {"grid-area": "append"}},
            "content": [{"component": "h6", "props": {"class": "text-sm font-weight-medium mb-2"}, "text": value}],
        }],
    })
}

fn speed_elements(data: &Transfer) -> Vec<Value> {
    vec![json!({
        "component": "div", "props": {"style": {"padding": "16px 0 0 0"}},
        "content": [{
            "component": "div",
            "content": [
                {"component": "p", "props": {"class": "text-h5 me-2"}, "text": format!("↑{}", data.upload_speed)},
                {"component": "p", "props": {"class": "text-h4 me-2"}, "text": format!("↓{}", data.download_speed)},
            ],
        }, {
            "component": "div", "props": {"class": "card-list mt-9"},
            "content": [
                speed_item(UPLOAD_ICON, "总上传量", &data.upload_size, false),
                speed_item(DOWNLOAD_ICON, "总下载量", &data.download_size, false),
                speed_item(SPACE_ICON, "磁盘剩余空间", &data.free_space, true),
            ],
        }],
    })]
}
