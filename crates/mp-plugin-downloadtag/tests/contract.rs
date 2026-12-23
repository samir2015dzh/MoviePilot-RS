//! 与 Python 真实插件对拍：`contracts/download_tag/`（`scripts/export_download_tag_contract.py` 导出）。
//!
//! 每个场景用同样的数据跑一遍，逐步比较发给下载器的请求与识别调用，最后比较任务、标签定义、插件配置与数据。
//! 与 Python 有意不同的地方只有下面列出的几种改写，见 crate 说明；写在 [`DIFFERENCES`] 里的必须真的不同，否则失败。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::path::PathBuf;

use jiff::tz::TimeZone;
use mp_plugin::ServiceTrigger;
use mp_plugin_downloadtag::config::{Config, parse_tracker_mappings};
use mp_plugin_downloadtag::{MANIFEST, form, services};
use serde_json::{Value, json};
use support::webui::Qb;
use support::{Harness, Setup, TestSites, describe};

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_tag")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|cause| panic!("读取 {} 失败：{cause}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

fn strings(value: &Value) -> Vec<String> {
    let texts = value.as_array().into_iter().flatten();
    texts
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// 某一步里 Python 发出、Rust 有意不发的请求：场景、第几步、路径、任务编号、分类或标签。
const DIFFERENCES: &[(&str, usize, &str, u64, &str)] = &[
    // 添加事件不覆盖已有分类。
    ("事件：已有分类", 0, "torrents/setCategory", 1, "电影"),
    ("事件：重复投递", 1, "torrents/setCategory", 1, "电影"),
    // 不是电影也不是电视剧，不设分类。
    ("事件：系列类型", 0, "torrents/setCategory", 1, "电视"),
    ("补全：系列与未知类型", 0, "torrents/setCategory", 1, "电视"),
    ("补全：系列与未知类型", 0, "torrents/setCategory", 2, "电视"),
    // 剧名标签的开关关着，不动剧名标签。
    (
        "补全：开关关着的旧标签",
        0,
        "torrents/removeTags",
        1,
        "电影一",
    ),
];

/// 上述差异造成的最终状态：场景、任务编号、字段、Rust 的值。
const FINAL_DIFFERENCES: &[(&str, u64, &str, &str)] = &[
    ("事件：已有分类", 1, "category", "手工分类"),
    ("事件：系列类型", 1, "category", ""),
    ("补全：系列与未知类型", 1, "category", ""),
    ("补全：系列与未知类型", 2, "category", ""),
    ("补全：开关关着的旧标签", 1, "tags", "电影一, 站点-甲站"),
];

fn hash(index: u64) -> String {
    format!("{index:040x}")
}

/// 从 Python 的请求序列得到 Rust 应发的序列。
fn expected(scenario: &Value, step: usize, backfill: bool, python: &Value) -> Vec<Value> {
    let name = scenario["name"].as_str().expect("场景名");
    let mut requests = list(python);
    // 逐条列出的差异。
    for (_, _, path, index, value) in DIFFERENCES
        .iter()
        .filter(|(scenario, at, ..)| *scenario == name && *at == step)
    {
        let hashes = json!(hash(*index));
        let position = requests.iter().position(|item| {
            let form = &item["form"];
            let texts = [&form["category"], &form["tags"]];
            item["path"] == *path
                && form["hashes"] == hashes
                && texts.iter().any(|text| {
                    text.as_str()
                        .is_some_and(|text| text.split(',').any(|part| part == *value))
                })
        });
        let position = position.unwrap_or_else(|| panic!("{name}：Python 没有发出 {path} {value}"));
        let form = &mut requests[position]["form"];
        let left: Vec<String> = form["tags"]
            .as_str()
            .unwrap_or_default()
            .split(',')
            .filter(|tag| !tag.is_empty() && tag != value)
            .map(str::to_owned)
            .collect();
        if left.is_empty() {
            requests.remove(position);
        } else {
            form["tags"] = json!(left.join(","));
        }
    }
    // 清理时不删别人的标签。
    let foreign = strings(&scenario["foreign"]);
    for item in &mut requests {
        if item["path"] == "torrents/deleteTags" {
            let tags = item["form"]["tags"].as_str().unwrap_or_default();
            let left: Vec<&str> = tags
                .split(',')
                .filter(|tag| !foreign.iter().any(|known| known == tag))
                .collect();
            item["form"]["tags"] = json!(left.join(","));
        }
    }
    requests.retain(|item| item["path"] != "torrents/deleteTags" || item["form"]["tags"] != "");
    // 先加新标签再移除旧标签。
    let mut index = 0;
    while index + 1 < requests.len() {
        let (first, second) = (&requests[index], &requests[index + 1]);
        if first["path"] == "torrents/removeTags"
            && second["path"] == "torrents/addTags"
            && first["form"]["hashes"] == second["form"]["hashes"]
        {
            requests.swap(index, index + 1);
            index += 1;
        }
        index += 1;
    }
    // 补全时设置分类之前重新查一次任务。
    if backfill {
        let mut checked = Vec::new();
        let mut last = Value::Null;
        for item in requests {
            let target = json!([item["client"], item["form"]["hashes"]]);
            if item["path"] == "torrents/setCategory" && target != last {
                checked.push(json!({
                    "client": item["client"], "method": "POST", "path": "torrents/info", "form": {"hashes": item["form"]["hashes"]},
                }));
                last = target;
            }
            checked.push(item);
        }
        requests = checked;
    }
    requests
}

fn setup(contract: &Value, scenario: &Value) -> Setup {
    let clients = list(&scenario["clients"]).into_iter().map(|spec| {
        let fail = list(&spec["fail"]).into_iter().map(|item| {
            (
                item["path"].as_str().expect("路径").to_owned(),
                item["times"].as_u64().expect("次数"),
                u16::try_from(item["status"].as_u64().expect("状态码")).expect("状态码"),
            )
        });
        let qb = Qb {
            torrents: list(&spec["torrents"]),
            tags: strings(&spec["tags"]).into_iter().collect(),
            categories: strings(&spec["categories"]),
            fail: fail.collect(),
            ..Qb::default()
        };
        let name = spec["name"].as_str().expect("名称").to_owned();
        (name, qb, spec["connected"] != false)
    });
    let sites = list(&contract["sites"]).into_iter().map(|site| {
        let text = |key: &str| site[key].as_str().expect("站点").to_owned();
        (text("domain"), text("name"))
    });
    Setup {
        clients: clients.collect(),
        sites: TestSites {
            sites: sites.collect(),
            ..TestSites::default()
        },
        media: scenario["media"].clone(),
        history: list(&scenario["history"]),
        config: scenario["config"].clone(),
        data: scenario["data"].clone(),
    }
}

async fn replay(index: usize, contract: &Value, scenario: &Value) {
    let name = scenario["name"].as_str().expect("场景名");
    let h = Harness::new(&format!("dltag{index}"), setup(contract, scenario)).await;
    let initial = expected(scenario, usize::MAX, false, &scenario["init"]["requests"]);
    // “立即运行一次”会在 3 秒后自己开始；清理标签的初始编号在后台读取。
    h.wait_requests(initial.len()).await;
    let once = scenario["steps"][0]["step"]["kind"] == "once";
    if !once {
        assert_eq!(h.requests(), initial, "{name}：加载");
    }
    for (at, item) in list(&scenario["steps"]).iter().enumerate() {
        let step = &item["step"];
        let kind = step["kind"].as_str().expect("步骤");
        let backfill = once || step["id"] == "DownloadSiteTag";
        let wanted = expected(scenario, at, backfill, &item["requests"]);
        match kind {
            "service" => h.run(step["id"].as_str().expect("服务")).await,
            "once" => h.wait_requests(wanted.len()).await,
            "event" => h.added(step["data"].clone()).await,
            _ => {
                let client = h.client(step["client"].as_str().expect("下载器"));
                match step["index"].as_u64() {
                    Some(index) => client.qb().remove(&hash(index)),
                    None => client.qb().restart(),
                }
            }
        }
        assert_eq!(h.requests(), wanted, "{name}：第 {at} 步 {step}");
        let calls = std::mem::take(&mut *h.media.calls.lock().expect("锁"));
        assert_eq!(calls, list(&item["calls"]), "{name}：第 {at} 步的识别");
    }
    let last = &scenario["final"];
    let foreign = strings(&scenario["foreign"]);
    for client in &h.clients {
        let mut wanted = last["clients"][client.name()].clone();
        for (_, index, key, value) in FINAL_DIFFERENCES
            .iter()
            .filter(|(scenario, ..)| *scenario == name)
        {
            for torrent in wanted["torrents"].as_array_mut().into_iter().flatten() {
                if torrent["hash"] == hash(*index) {
                    assert_ne!(torrent[key], *value, "{name}：差异已经不存在");
                    torrent[key] = json!(value);
                }
            }
        }
        // 没有删掉的标签定义。
        let mut tags = strings(&wanted["tags"]);
        let kept = client.qb().tags.clone();
        tags.extend(foreign.iter().filter(|tag| kept.contains(*tag)).cloned());
        tags.sort();
        tags.dedup();
        wanted["tags"] = json!(tags);
        assert_eq!(client.qb().state(), wanted, "{name}：{}", client.name());
    }
    // 别人的标签一个都没少。
    for tag in &foreign {
        assert!(
            h.clients
                .iter()
                .any(|client| client.qb().tags.contains(tag)),
            "{name}：{tag} 被删了"
        );
    }
    assert_eq!(
        Value::Object(h.config().await),
        last["config"],
        "{name}：配置"
    );
    assert_eq!(h.data().await, last["data"], "{name}：数据");
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenarios() {
    let contract = load("scenarios.json");
    let scenarios = list(&contract["scenarios"]);
    assert_eq!(contract["meta"]["scenarios"], scenarios.len());
    for (name, ..) in DIFFERENCES {
        assert!(scenarios.iter().any(|item| item["name"] == *name), "{name}");
    }
    for (index, scenario) in scenarios.iter().enumerate() {
        replay(index, &contract, scenario).await;
    }
}

#[test]
fn attributes() {
    let contract = load("config.json");
    let manifest = json!({
        "plugin_name": MANIFEST.name, "plugin_desc": MANIFEST.desc, "plugin_icon": MANIFEST.icon, "plugin_version": MANIFEST.version,
        "plugin_author": MANIFEST.author, "author_url": MANIFEST.author_url, "plugin_order": MANIFEST.order, "auth_level": MANIFEST.auth_level,
    });
    assert_eq!(manifest, contract["attributes"]);
    assert_eq!(MANIFEST.id, "DownloadSiteTag");
}

#[test]
fn configuration() {
    let contract = load("config.json");
    for case in list(&contract["configs"]) {
        let name = &case["name"];
        let config = Config::from_map(case["config"].as_object().expect("配置"));
        let mut fields = json!({
            "interval": config.interval, "interval_cron": config.interval_cron, "interval_time": config.interval_time,
            "interval_unit": config.interval_unit, "category_movie": config.category_movie, "category_tv": config.category_tv,
            "category_anime": config.category_anime,
        });
        let mut wanted = case["fields"].clone();
        if name == "没有配置" {
            // 没有配置时插件不会启用，Python 的分类名是空的，这里直接用默认名。
            for key in ["category_movie", "category_tv", "category_anime"] {
                assert!(wanted[key].is_null());
                wanted[key] = fields[key].take();
                fields[key] = wanted[key].clone();
            }
        }
        assert_eq!(fields, wanted, "{name}");
        let flags = json!({
            "enabled": config.enabled, "enabled_media_tag": config.media_tag, "enabled_media_recognize": config.recognize,
            "enabled_tag": config.site_tag, "enabled_category": config.category, "enabled_del_tags": config.clean_tags,
        });
        assert_eq!(flags, case["flags"], "{name}");
        assert_eq!(
            json!([config.site_prefix, config.media_prefix]),
            case["prefixes"],
            "{name}"
        );
        assert_eq!(json!(config.trackers), case["trackers"], "{name}");
        let services = if config.enabled {
            services(&config, TimeZone::UTC)
        } else {
            Vec::new()
        };
        let wanted = list(&case["services"]);
        assert_eq!(services.len(), wanted.len(), "{name}");
        for (service, wanted) in services.iter().zip(&wanted) {
            let mut service_view = describe(service);
            service_view["kwargs"] = match &service.trigger {
                ServiceTrigger::Interval(every) if wanted["kwargs"]["hours"].is_null() => {
                    json!({"minutes": every.as_mins()})
                }
                ServiceTrigger::Interval(every) => json!({"hours": every.as_hours()}),
                _ => json!({}),
            };
            assert_eq!(service_view, *wanted, "{name}");
        }
    }
}

#[test]
fn tracker_mappings() {
    let contract = load("config.json");
    for case in list(&contract["mappings"]) {
        let text = case["text"].as_str().expect("文字");
        assert_eq!(
            json!(parse_tracker_mappings(text)),
            case["result"],
            "{text:?}"
        );
    }
}

#[test]
fn form_matches() {
    let contract = load("config.json");
    let form = form(&["下载器一".to_owned()]);
    assert_eq!(Value::Array(form.conf), contract["form"]["conf"]);
    assert_eq!(Value::Object(form.model), contract["form"]["model"]);
}

/// 识别结果的缓存键与 Python 相同，切换后原有的识别结果接着用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_keys() {
    let contract = load("config.json");
    for (index, case) in list(&contract["cache_keys"]).iter().enumerate() {
        let name = case["name"].as_str().expect("名称");
        let torrent = json!({"hash": hash(1), "name": name, "size": 1, "added_on": 1, "tags": "", "category": "", "trackers": []});
        let qb = Qb {
            torrents: vec![torrent],
            ..Qb::default()
        };
        let h = Harness::new(&format!("dltagkey{index}"), Setup {
            clients: vec![("下载器一".to_owned(), qb, true)],
            config: json!({"enabled": true, "enabled_media_tag": true, "enabled_media_recognize": true, "downloaders": ["下载器一"], "tracker_mappings_str": ""}),
            media: json!({"recognize": {}}),
            ..Setup::default()
        })
        .await;
        h.run("DownloadSiteTag").await;
        let data = h.data().await;
        let keys: Vec<&String> = data["MediaTitleCacheV2"]
            .as_object()
            .into_iter()
            .flat_map(|cache| cache.keys())
            .collect();
        assert_eq!(json!(keys), case["keys"], "{name}");
        h.finish().await;
    }
}
