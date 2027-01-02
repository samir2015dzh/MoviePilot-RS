//! 对照 `contracts/scraping/layout.json` 回放刮削文件命名与落盘规则、刮削开关解析。
//!
//! 需要查询存储的规则（父目录、已有文件）使用与导出脚本 `_FakeStorage` 相同应答的替身，并比较调用记录。

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mp_scrape::layout::{
    self, DirectoryCache, IMAGE_ALIASES, IMAGE_EXTENSIONS, IMAGE_METADATA_MAP, LayoutSettings,
};
use mp_scrape::storage::{BoxFuture, ScrapeStorage};
use mp_scrape::{ScrapingConfig, ScrapingMetadata, ScrapingOption, ScrapingPolicy, ScrapingTarget};
use mp_storage::{FileItem, pathutil};
use serde_json::{Map, Value, json};

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/scraping/layout.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

fn target_of(name: &str) -> ScrapingTarget {
    *ScrapingTarget::ALL
        .iter()
        .find(|t| t.name() == name)
        .expect("目标")
}

fn metadata_of(name: &str) -> ScrapingMetadata {
    *ScrapingMetadata::ALL
        .iter()
        .find(|m| m.name() == name)
        .expect("元数据")
}

fn policy_of(name: &str) -> ScrapingPolicy {
    *ScrapingPolicy::ALL
        .iter()
        .find(|p| p.name() == name)
        .expect("策略")
}

fn item(path: &str, kind: &str) -> FileItem {
    FileItem {
        storage: Some("local".to_owned()),
        path: Some(path.into()),
        kind: Some(kind.to_owned()),
        ..FileItem::default()
    }
}

fn named(storage: &str, path: &str, kind: &str, name: &str) -> FileItem {
    FileItem {
        storage: Some(storage.to_owned()),
        path: Some(path.into()),
        kind: Some(kind.to_owned()),
        name: Some(name.into()),
        ..FileItem::default()
    }
}

/// 父目录应答。
enum Parent {
    Lookup,
    Missing,
}

/// 导出脚本 `_FakeStorage` 的替身。
struct FakeStorage {
    parent: Parent,
    items: Option<Vec<String>>,
    dirs: Vec<String>,
    calls: Mutex<Vec<Value>>,
}

impl FakeStorage {
    fn new(parent: Parent, items: Option<Vec<String>>, dirs: Vec<String>) -> Self {
        Self {
            parent,
            items,
            dirs,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, call: Value) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Value {
        Value::from(self.calls.lock().unwrap().clone())
    }
}

impl ScrapeStorage for FakeStorage {
    fn list_files<'a>(
        &'a self,
        item: &'a FileItem,
        recursion: bool,
    ) -> BoxFuture<'a, Option<Vec<FileItem>>> {
        Box::pin(async move {
            let dir = item.path_str().unwrap_or_default().to_owned();
            self.record(json!(["list_files", dir, recursion]));
            let items = self.items.as_ref()?;
            let storage = item.storage.as_deref().unwrap_or_default();
            let mut children: Vec<FileItem> = items
                .iter()
                .map(|name| named(storage, &format!("{dir}/{name}"), "file", name))
                .collect();
            children.extend(
                self.dirs
                    .iter()
                    .map(|name| named(storage, &format!("{dir}/{name}"), "dir", name)),
            );
            Some(children)
        })
    }

    fn get_file_item<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
    ) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            let text = path.to_string_lossy().into_owned();
            self.record(json!(["get_file_item", storage, text]));
            let name = pathutil::name(path).to_string_lossy().into_owned();
            if self
                .items
                .as_ref()
                .is_some_and(|items| items.contains(&name))
            {
                return Some(named(storage, &text, "file", &name));
            }
            if self.dirs.contains(&name) {
                return Some(named(storage, &text, "dir", &name));
            }
            None
        })
    }

    fn get_parent_item<'a>(&'a self, item: &'a FileItem) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            let path = item.path_str().unwrap_or_default().to_owned();
            self.record(json!(["get_parent_item", path]));
            match self.parent {
                Parent::Missing => None,
                Parent::Lookup => Some(FileItem {
                    storage: item.storage.clone(),
                    path: Some(pathutil::parent(&path).into_os_string()),
                    kind: Some("dir".to_owned()),
                    ..FileItem::default()
                }),
            }
        })
    }

    fn upload_file<'a>(
        &'a self,
        _item: &'a FileItem,
        _path: &'a Path,
        _new_name: &'a OsStr,
    ) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async { None })
    }

    fn link_file<'a>(&'a self, _item: &'a FileItem, _target: &'a Path) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

fn layout_settings(overrides: Option<&Value>) -> LayoutSettings {
    let flag = |key: &str| {
        overrides
            .and_then(|o| o.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(true)
    };
    LayoutSettings {
        season_image_to_root: flag("SCRAP_SEASON_IMAGE_TO_ROOT"),
        image_alias: flag("SCRAP_IMAGE_ALIAS"),
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn opt_text(value: &Value) -> Option<&str> {
    value.as_str()
}

#[test]
fn naming_rules() {
    let contract = contract();
    for case in contract["suffix"].as_array().unwrap() {
        assert_eq!(
            layout::normalize_image_suffix(opt_text(&case["input"])),
            case["output"].as_str().unwrap(),
            "{case}"
        );
    }
    for case in contract["filename"].as_array().unwrap() {
        assert_eq!(
            Value::from(layout::normalize_image_filename(opt_text(&case["input"]))),
            case["output"],
            "{case}"
        );
    }
    for case in contract["metadata_type"].as_array().unwrap() {
        let current = opt_text(&case["current"]).map(|path| item(path, "file"));
        let (metadata, is_4k) = layout::image_metadata_type(
            case["image"].as_str().unwrap(),
            target_of(case["item_type"].as_str().unwrap()),
            current.as_ref(),
        );
        assert_eq!(
            Value::from(metadata.map(ScrapingMetadata::name)),
            case["metadata"],
            "{case}"
        );
        assert_eq!(Value::from(is_4k), case["is_4k"], "{case}");
    }
    for case in contract["season_filter"].as_array().unwrap() {
        let result = layout::matches_image_season(
            case["image"].as_str().unwrap(),
            target_of(case["item_type"].as_str().unwrap()),
            case["season"].as_i64(),
        );
        assert_eq!(Value::from(result), case["result"], "{case}");
    }
    for case in contract["type_stems"].as_array().unwrap() {
        let stems = layout::image_type_stems(
            Path::new(case["path"].as_str().unwrap()),
            metadata_of(case["metadata"].as_str().unwrap()),
        );
        assert_eq!(
            Value::from(stems.into_iter().collect::<Vec<_>>()),
            case["stems"],
            "{case}"
        );
    }
}

#[tokio::test]
async fn target_paths() {
    let contract = contract();
    let cases = contract["targets"].as_array().unwrap();
    assert_eq!(
        cases.len() as u64,
        contract["meta"]["counts"]["targets"].as_u64().unwrap()
    );
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let explicit = case["parent"]
            .as_object()
            .map(|p| item(p["path"].as_str().unwrap(), "dir"));
        let parent_mode = if case["parent"] == "lookup" {
            Parent::Lookup
        } else {
            Parent::Missing
        };
        let storage = FakeStorage::new(parent_mode, Some(Vec::new()), Vec::new());
        let current = item(
            case["current"]["path"].as_str().unwrap(),
            case["current"]["type"].as_str().unwrap(),
        );
        let item_type = target_of(case["item_type"].as_str().unwrap());
        let metadata = metadata_of(case["metadata"].as_str().unwrap());
        let hint = opt_text(&case["hint"]);
        let settings = layout_settings(case.get("settings"));
        let targets = layout::target_paths(
            &storage,
            &settings,
            &current,
            item_type,
            metadata,
            hint,
            explicit.as_ref(),
        )
        .await;
        let (single_item, single_path) = layout::target_path(
            &storage,
            &current,
            item_type,
            metadata,
            hint,
            explicit.as_ref(),
        )
        .await;
        let targets: Vec<Value> = targets
            .iter()
            .map(|(i, p)| json!([i.path_str(), path_text(p)]))
            .collect();
        assert_eq!(Value::from(targets), case["targets"], "{name}");
        assert_eq!(
            json!([
                single_item.path_str(),
                single_path.as_deref().map(path_text)
            ]),
            case["single"],
            "{name}"
        );
        assert_eq!(storage.calls(), case["calls"], "{name}");
    }
}

#[test]
fn aliases() {
    let contract = contract();
    for case in contract["aliases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let config = ScrapingConfig::from_value(case.get("switchs")).expect("开关");
        let targets: Vec<(FileItem, Option<PathBuf>)> = case["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    item(pair[0].as_str().unwrap(), "dir"),
                    pair[1].as_str().map(PathBuf::from),
                )
            })
            .collect();
        let expanded = layout::expand_with_aliases(
            &layout_settings(case.get("settings")),
            &config,
            targets,
            target_of(case["item_type"].as_str().unwrap()),
        );
        let expanded: Vec<Value> = expanded
            .iter()
            .map(|(i, p)| json!([i.path_str(), p.as_deref().map(path_text)]))
            .collect();
        assert_eq!(Value::from(expanded), case["expanded"], "{name}");
    }
}

fn raises(err: &mp_scrape::PyError) -> Value {
    json!({"raises": err.class, "message": err.message})
}

#[test]
fn switches() {
    let contract = contract();
    for case in contract["config"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let config = match ScrapingConfig::from_value(Some(&case["config"])) {
            Ok(config) => config,
            Err(err) => {
                assert_eq!(raises(&err)["raises"], case["raises"], "{name}");
                assert_eq!(raises(&err)["message"], case["message"], "{name}");
                continue;
            }
        };
        assert!(case.get("raises").is_none(), "{name} 应失败");
        let mut table = Map::new();
        for target in ScrapingTarget::ALL {
            for metadata in ScrapingMetadata::ALL {
                table.insert(
                    format!("{}/{}", target.name(), metadata.name()),
                    Value::from(config.option(*target, *metadata).policy.name()),
                );
            }
        }
        assert_eq!(Value::Object(table), case["options"], "{name}");
        let mut raw = Map::new();
        for (a, b) in [
            ("Movie", "NFO"),
            ("movie", "nfo"),
            ("电影", "NFO"),
            ("movienfo", ""),
            ("", ""),
        ] {
            let value = match config.option_raw(a, b) {
                Ok(option) => Value::from(option.policy.name()),
                Err(err) => raises(&err),
            };
            raw.insert(format!("{a}/{b}"), value);
        }
        assert_eq!(Value::Object(raw), case["raw_lookups"], "{name}");
    }
    let defaults: Map<String, Value> = ScrapingConfig::default_keys()
        .into_iter()
        .map(|key| (key, Value::from("MISSINGONLY")))
        .collect();
    assert_eq!(Value::Object(defaults), contract["default_config"]);
    for case in contract["option_parse"].as_array().unwrap() {
        match ScrapingOption::parse("movie", "nfo", &case["value"]) {
            Ok(option) => assert_eq!(Value::from(option.policy.name()), case["policy"], "{case}"),
            Err(err) => {
                let actual = raises(&err);
                assert_eq!(actual["raises"], case["raises"], "{case}");
                assert_eq!(actual["message"], case["message"], "{case}");
            }
        }
    }
    for case in contract["should_scrape"].as_array().unwrap() {
        let option = ScrapingOption {
            target: ScrapingTarget::Movie,
            metadata: ScrapingMetadata::Poster,
            policy: policy_of(case["policy"].as_str().unwrap()),
        };
        let result = mp_scrape::chain::should_scrape(
            &option,
            case["exists"].as_bool().unwrap(),
            case["overwrite"].as_bool().unwrap(),
        );
        assert_eq!(Value::from(result), case["result"], "{case}");
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| a.iter().map(|v| v.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn existing_images() {
    let contract = contract();
    for case in contract["exists"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let items = case["items"].as_array().map(|_| strings(&case["items"]));
        let storage = FakeStorage::new(Parent::Lookup, items, strings(&case["dirs"]));
        let directory = item(case["dir"].as_str().unwrap(), "dir");
        let mut cache = DirectoryCache::new();
        let mut result = vec![
            layout::image_exists_for_type(
                &storage,
                &directory,
                Path::new(case["image"].as_str().unwrap()),
                metadata_of(case["metadata"].as_str().unwrap()),
                &mut cache,
                false,
            )
            .await,
        ];
        if let Some(twice) = case.get("twice").and_then(Value::as_str) {
            result.push(
                layout::image_exists_for_type(
                    &storage,
                    &directory,
                    Path::new(twice),
                    ScrapingMetadata::Thumb,
                    &mut cache,
                    false,
                )
                .await,
            );
        }
        assert_eq!(Value::from(result), case["result"], "{name}");
        assert_eq!(storage.calls(), case["calls"], "{name}");
    }
}

#[test]
fn constants() {
    let contract = contract();
    let constants = &contract["constants"];
    let map: Map<String, Value> = IMAGE_METADATA_MAP
        .iter()
        .map(|(key, metadata)| ((*key).to_owned(), Value::from(metadata.name())))
        .collect();
    assert_eq!(Value::Object(map), constants["image_metadata_map"]);
    let aliases: Map<String, Value> = IMAGE_ALIASES
        .iter()
        .map(|(key, values)| ((*key).to_owned(), Value::from(values.to_vec())))
        .collect();
    assert_eq!(Value::Object(aliases), constants["image_aliases"]);
    assert_eq!(
        Value::from(IMAGE_EXTENSIONS.to_vec()),
        constants["image_extensions"]
    );
    let targets: BTreeMap<&str, &str> = ScrapingTarget::ALL
        .iter()
        .map(|t| (t.name(), t.value()))
        .collect();
    assert_eq!(json!(targets), json!(constants["targets"]));
    let metadata: BTreeMap<&str, &str> = ScrapingMetadata::ALL
        .iter()
        .map(|m| (m.name(), m.value()))
        .collect();
    assert_eq!(json!(metadata), json!(constants["metadata"]));
    let policies: BTreeMap<&str, &str> = ScrapingPolicy::ALL
        .iter()
        .map(|p| (p.name(), p.value()))
        .collect();
    assert_eq!(json!(policies), json!(constants["policies"]));
    let config_dir = std::env::temp_dir().join(format!("mp-scrape-layout-{}", std::process::id()));
    let settings = mp_config::Settings::load_with(
        mp_config::Environment::new(vec![(
            "CONFIG_DIR".to_owned(),
            config_dir.display().to_string(),
        )]),
        Vec::new(),
    )
    .expect("配置可以加载");
    let _ = std::fs::remove_dir_all(&config_dir);
    assert_eq!(
        Value::from(settings.rename_format_s0_names.clone()),
        constants["season_zero_names"]
    );
}
