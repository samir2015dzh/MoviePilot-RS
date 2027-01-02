//! 回放 `contracts/naming/{context,render,directory,target}.json`（`scripts/export_naming_contract.py`
//! 运行 Python 实现导出）。

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use mp_meta::{MediaType, MetaInfo};
use mp_naming::category::{category_path_below_media_type, classification_media_type};
use mp_naming::directory::get_media_root_path;
use mp_naming::target::{normalize_disc_folder_name, rename_subtitle};
use mp_naming::{
    CategoryResolution, CategoryResolver, DirQuery, DirectoryConf, DirectoryHelper, DiskTopology,
    Namer, NamingContext, NamingSettings, RenameBuildEvent, RenameError, RenameEvent, RenameHooks,
    RenameRequest, TargetError, TargetRequest, build_context, ensure_path_within_root,
};
use mp_recognize::MediaInfo;
use mp_storage::fileitem::FileItem;
use serde_json::{Map, Value, json};

const HOSTNAME: &str = "contract-host";

fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/naming")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 由元数据快照还原 `MetaInfo`（离散集号单独写入）。
fn meta_from_snapshot(snapshot: &Value) -> Option<MetaInfo> {
    let Value::Object(map) = snapshot else {
        return None;
    };
    let mut fields = map.clone();
    let episodes: Vec<i64> = fields
        .remove("episode_list")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut meta: MetaInfo = serde_json::from_value(Value::Object(fields)).unwrap();
    if meta.episode_list() != episodes {
        meta.set_episode_list(&episodes);
        assert_eq!(meta.episode_list(), episodes);
    }
    Some(meta)
}

/// `MediaInfo(**spec)`。
fn media_from_spec(spec: &Value) -> Option<MediaInfo> {
    let Value::Object(map) = spec else {
        return None;
    };
    let mut media = MediaInfo::new();
    for (key, value) in map {
        if key == "type" {
            media.set_type(value.as_str().and_then(MediaType::from_zh));
        } else {
            media.set(key, value.clone());
        }
    }
    Some(media)
}

fn episodes(spec: &Value) -> Option<Vec<Value>> {
    spec.as_array().cloned()
}

fn error_json(kind: &str, message: &str) -> Value {
    json!({"error": kind, "message": message})
}

fn rename_error_json(error: &RenameError) -> Value {
    match error {
        RenameError::Template(e) => error_json(e.kind, &e.message),
        RenameError::Invalid(message) => error_json("ValueError", message),
    }
}

/// 结果比较：成功值逐字相同；Python 报错时 Rust 也须报错，未知过滤器与路径错误的消息须一致。
fn same_outcome(actual: &Value, expected: &Value) -> bool {
    match (actual.get("error"), expected.get("error")) {
        (Some(_), Some(kind)) => {
            kind != "ValueError" && kind != "TemplateAssertionError"
                || actual["message"] == expected["message"]
        }
        (None, None) => actual == expected,
        _ => false,
    }
}

/// 导出时的 Python 默认设置（取自 `target.json`）。
fn settings() -> NamingSettings {
    let doc = load("target.json");
    let strings = |v: &Value| -> Vec<String> { serde_json::from_value(v.clone()).unwrap() };
    let defaults = &doc["defaults"];
    NamingSettings {
        movie_rename_format: defaults["MOVIE_RENAME_FORMAT"].as_str().unwrap().to_owned(),
        tv_rename_format: defaults["TV_RENAME_FORMAT"].as_str().unwrap().to_owned(),
        default_sub: defaults["DEFAULT_SUB"].as_str().map(str::to_owned),
        media_extensions: strings(&doc["media_extensions"]),
        subtitle_extensions: strings(&doc["subtitle_extensions"]),
        audio_extensions: strings(&doc["audio_extensions"]),
        instance_name: HOSTNAME.to_owned(),
    }
}

fn policy_resolver(doc: &Value) -> CategoryResolver {
    CategoryResolver::new(Some(doc["policy"].clone()))
}

fn contract_policy() -> Value {
    load("directory.json")["policy"].clone()
}

#[test]
fn context_cases() {
    let doc = load("context.json");
    let resolver = CategoryResolver::new(Some(contract_policy()));
    let settings = settings();
    let namer = Namer {
        settings: &settings,
        resolver: &resolver,
        hooks: &mp_naming::NoRenameHooks,
    };
    let mut failures = Vec::new();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let meta = meta_from_snapshot(&case["meta_snapshot"]);
        let media = media_from_spec(&case["media"]);
        let episodes = episodes(&case["episodes"]);
        let file_ext = case["file_ext"].as_str();
        let kwargs = case["kwargs"].as_object().cloned().unwrap_or_default();
        let built = build_context(
            meta.as_ref(),
            media.as_ref(),
            file_ext,
            episodes.as_deref(),
            &kwargs,
            HOSTNAME,
        );
        if Value::Object(built.plain()) != case["build"] {
            failures.push(format!("{name} build: {}", Value::Object(built.plain())));
        }
        let (Some(meta), Some(media)) = (meta, media) else {
            continue;
        };
        match namer.naming_dict(&meta, &media, file_ext, episodes.as_deref()) {
            Err(error) => {
                if rename_error_json(&error) != case["naming"] {
                    failures.push(format!("{name} naming: {error:?}"));
                }
            }
            Ok(naming) => {
                if Value::Object(naming.plain()) != case["naming"] {
                    failures.push(format!("{name} naming: {}", Value::Object(naming.plain())));
                }
                for (template_name, expected) in case["renders"].as_object().unwrap() {
                    let template = doc["templates"][template_name].as_str().unwrap();
                    let actual = match mp_naming::jinja::render(template, naming.template_value()) {
                        Ok(text) => Value::String(text),
                        Err(e) => error_json(e.kind, &e.message),
                    };
                    if !same_outcome(&actual, expected) {
                        failures.push(format!(
                            "{name} render {template_name}: {actual} != {expected}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 已知与 jinja2 不同的模板（契约仍按 Python 结果记录，这里断言差异依旧存在）。
fn known_gap(name: &str, expected: &Value) -> bool {
    match name {
        // 不支持字符串 `%` 运算符。
        "percent_operator" => expected.is_string(),
        // 对未定义变量切片：jinja2 报 UndefinedError，minijinja 得到空列表。
        "slice_head" | "slice_range" | "slice_tail" | "slice_step" | "non_ascii_slice" => {
            expected.get("error").is_some()
        }
        _ => false,
    }
}

#[test]
fn renders() {
    let doc = load("render.json");
    let mut failures = Vec::new();
    for case in doc["renders"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let template = case["template"].as_str().unwrap();
        for (ctx_name, expected) in case["results"].as_object().unwrap() {
            let ctx = mp_naming::jinja::json_value(&doc["contexts"][ctx_name]);
            let actual = match mp_naming::jinja::render(template, ctx) {
                Ok(text) => Value::String(text),
                Err(e) => error_json(e.kind, &e.message),
            };
            let same = same_outcome(&actual, expected);
            if same == known_gap(name, expected) {
                failures.push(format!("{name} [{ctx_name}]: {actual} != {expected}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 模拟插件：记录事件载荷并按契约中的插件行为改写。
struct Plugin {
    kind: String,
    events: Mutex<Vec<Value>>,
}

fn source_item_path(item: Option<&FileItem>) -> Value {
    item.and_then(FileItem::path_str)
        .map_or(Value::Null, |p| Value::String(p.to_owned()))
}

impl RenameHooks for Plugin {
    fn rename_build(&self, event: &mut RenameBuildEvent<'_>) {
        self.events.lock().unwrap().push(json!({
            "event": "transfer.rename.build",
            "template_string": event.template_string,
            "rename_dict": event.rename_dict.plain(),
            "source_path": event.source_path,
            "source_item": source_item_path(event.source_item),
        }));
        match self.kind.as_str() {
            "build_add" | "both" => {
                event
                    .rename_dict
                    .values
                    .insert("effect".into(), json!("SDR"));
            }
            "build_replace" => {
                let mut values = event.rename_dict.values.clone();
                values.insert("codec".into(), json!("H265"));
                event.rename_dict = NamingContext::from_values(values);
            }
            _ => {}
        }
    }

    fn rename(&self, event: &mut RenameEvent<'_>) {
        self.events.lock().unwrap().push(json!({
            "event": "transfer.rename",
            "template_string": event.template_string,
            "rename_dict": event.rename_dict.plain(),
            "render_str": event.render_str,
            "path": event.path,
            "source_path": event.source_path,
            "source_item": source_item_path(event.source_item),
        }));
        let (updated, text) = match self.kind.as_str() {
            "rename_upper" | "both" => (true, event.render_str.to_uppercase()),
            "rename_unflagged" => (false, "IGNORED.mkv".to_owned()),
            "rename_empty" => (true, String::new()),
            "rename_escape" => (true, "../escape.mkv".to_owned()),
            "rename_absolute" => (true, "/etc/passwd".to_owned()),
            _ => return,
        };
        event.updated = updated;
        event.updated_str = Some(text);
    }
}

fn fileitem(spec: &Value) -> FileItem {
    let text = |key: &str| spec[key].as_str().map(OsString::from);
    FileItem {
        storage: spec["storage"].as_str().map(str::to_owned),
        path: text("path"),
        kind: spec["type"].as_str().map(str::to_owned),
        name: text("name"),
        basename: text("basename"),
        extension: text("extension"),
        ..FileItem::default()
    }
}

#[test]
fn rename_path_and_within_root() {
    let doc = load("render.json");
    let mut failures = Vec::new();
    for case in doc["rename_path"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let plugin = Plugin {
            kind: case["plugin"].as_str().unwrap().to_owned(),
            events: Mutex::new(Vec::new()),
        };
        let item = case.get("source_item").map(fileitem);
        let context = NamingContext::from_values(case["rename_dict"].as_object().unwrap().clone());
        let result = mp_naming::get_rename_path(
            RenameRequest {
                template_string: case["template"].as_str().unwrap(),
                path: case["path"].as_str(),
                source_path: case["source_path"].as_str(),
                source_item: item.as_ref(),
            },
            context,
            &plugin,
        );
        let actual = match &result {
            Ok(path) => json!({"path": path}),
            Err(error) => rename_error_json(error),
        };
        if !same_outcome(&actual, &case["result"]) {
            failures.push(format!("{name}: {actual} != {}", case["result"]));
        }
        let events = Value::Array(plugin.events.into_inner().unwrap());
        if events != case["events"] {
            failures.push(format!("{name} events: {events} != {}", case["events"]));
        }
    }
    for case in doc["within_root"].as_array().unwrap() {
        let root = mp_naming::pypath::normalize(case["root"].as_str().unwrap());
        let target = mp_naming::pypath::normalize(case["target"].as_str().unwrap());
        let actual = match ensure_path_within_root(&root, &target) {
            Ok(path) => json!({"path": path}),
            Err(message) => error_json("ValueError", &message),
        };
        if actual != case["result"] {
            failures.push(format!("within_root {case}: {actual}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 首段路径相同即视为同盘（与导出脚本的替身相同）。
struct FirstSegment;

impl DiskTopology for FirstSegment {
    fn is_same_disk(&self, src: &str, dest: &str) -> bool {
        let head = |p: &str| {
            p.split('/')
                .find(|s| !s.is_empty())
                .unwrap_or_default()
                .to_owned()
        };
        head(src) == head(dest)
    }
}

fn resolution_json(value: &CategoryResolution) -> Value {
    json!({
        "category_id": value.category_id, "path": value.path, "state": value.state,
        "policy_revision": value.policy_revision, "message": value.message,
        "requested": value.requested(), "usable": value.usable(), "stable": value.stable(),
        "downgraded": value.downgraded(),
    })
}

fn result_json(value: Result<impl serde::Serialize, String>) -> Value {
    match value {
        Ok(v) => serde_json::to_value(v).unwrap(),
        Err(message) => error_json("ValueError", &message),
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn directory_rules() {
    let doc = load("directory.json");
    let resolver = policy_resolver(&doc);
    let dirs = DirectoryConf::list(&doc["directories"]);
    let storages = mp_storage::instances::storages(&doc["storages"]).unwrap();
    let helper = DirectoryHelper::new(
        dirs.clone(),
        storages,
        resolver.clone(),
        Arc::new(FirstSegment),
    );
    let index_of = |d: Option<&DirectoryConf>| {
        d.map_or(Value::Null, |d| {
            json!(
                helper
                    .dirs()
                    .iter()
                    .position(|x| std::ptr::eq(x, d))
                    .unwrap()
            )
        })
    };
    let medias: Map<String, Value> = doc["media"].as_object().unwrap().clone();
    let media = |name: &str| media_from_spec(&medias[name]);
    let mut failures = Vec::new();
    let mut check = |what: String, actual: Value, expected: &Value| {
        if &actual != expected {
            failures.push(format!("{what}: {actual} != {expected}"));
        }
    };

    for case in doc["media_type"].as_array().unwrap() {
        check(
            format!("media_type {}", case["value"]),
            json!(classification_media_type(case["value"].as_str())),
            &case["result"],
        );
    }
    let no_policy = CategoryResolver::new(None);
    for case in doc["resolve"].as_array().unwrap() {
        let target = if case["no_policy"] == true {
            &no_policy
        } else {
            &resolver
        };
        let result = target.resolve(
            case["category_id"].as_str(),
            case.get("path_snapshot"),
            case["media_type"].as_str(),
        );
        check(
            format!("resolve {case}"),
            resolution_json(&result),
            &case["result"],
        );
    }
    for (name, expected) in doc["resolve_media"].as_object().unwrap() {
        let result = helper.resolve_media_category(media(name).as_ref());
        check(
            format!("resolve_media {name}"),
            resolution_json(&result),
            expected,
        );
    }
    for case in doc["below_media_type"].as_array().unwrap() {
        let segments: Vec<String> = serde_json::from_value(case["segments"].clone()).unwrap();
        let result = category_path_below_media_type(
            &segments,
            case["media_type"].as_str(),
            case["type_folder_enabled"] == true,
        );
        check(
            format!("below {case}"),
            result_json(result),
            &case["result"],
        );
    }
    for case in doc["media_root"].as_array().unwrap() {
        let result = get_media_root_path(
            case["format"].as_str().unwrap(),
            case["path"].as_str().unwrap(),
        );
        check(format!("media_root {case}"), json!(result), &case["result"]);
    }
    for case in doc["library_path"].as_array().unwrap() {
        let directory = &dirs[usize::try_from(case["directory"].as_u64().unwrap()).unwrap()];
        let m = media(case["media"].as_str().unwrap()).unwrap();
        let result = helper.build_media_library_path(
            directory,
            &m,
            case["need_type_folder"].as_bool(),
            case["need_category_folder"].as_bool(),
        );
        check(
            format!("library_path {case}"),
            result_json(result),
            &case["result"],
        );
        let result = helper.build_media_library_path(
            directory,
            &m,
            case["need_type_folder"].as_bool(),
            case["need_category_folder"].as_bool(),
        );
        check(
            format!("dest_dir {case}"),
            result_json(result),
            &case["dest_dir"],
        );
    }
    for case in doc["download_path"].as_array().unwrap() {
        let directory = &dirs[usize::try_from(case["directory"].as_u64().unwrap()).unwrap()];
        let m = media(case["media"].as_str().unwrap()).unwrap();
        let result = helper.build_media_download_path(
            directory.download_path.as_deref().unwrap(),
            directory,
            &m,
        );
        check(
            format!("download_path {case}"),
            result_json(result),
            &case["result"],
        );
    }
    for case in doc["directory_category"].as_array().unwrap() {
        let directory = &dirs[usize::try_from(case["directory"].as_u64().unwrap()).unwrap()];
        let m = media(case["media"].as_str().unwrap());
        if m.is_some() {
            let result = helper.category_path_for_directory(directory, m.as_ref());
            check(
                format!("directory_category {case}"),
                json!(result),
                &case["result"],
            );
        }
        check(
            format!("rank {case}"),
            json!(helper.media_match_rank(directory, m.as_ref(), false)),
            &case["rank"],
        );
        check(
            format!("rank_stale {case}"),
            json!(helper.media_match_rank(directory, m.as_ref(), true)),
            &case["rank_stale_allowed"],
        );
    }
    for case in doc["dest_path"].as_array().unwrap() {
        let m = media(case["media"].as_str().unwrap()).unwrap();
        let result = helper.get_dest_path(
            &m,
            case["target_path"].as_str().unwrap(),
            case["need_type_folder"] == true,
            case["need_category_folder"] == true,
        );
        check(
            format!("dest_path {case}"),
            result_json(result),
            &case["result"],
        );
    }
    for case in doc["get_dir"].as_array().unwrap() {
        let m = media(case["media"].as_str().unwrap());
        let query = DirQuery {
            include_unsorted: case["include_unsorted"] == true,
            storage: case["storage"].as_str(),
            src_path: case["src_path"].as_str(),
            target_storage: case["target_storage"].as_str(),
            dest_path: case["dest_path"].as_str(),
        };
        check(
            format!("get_dir {case}"),
            index_of(helper.get_dir(m.as_ref(), &query)),
            &case["result"],
        );
    }
    let indices = |list: Vec<&DirectoryConf>| {
        Value::Array(list.into_iter().map(|d| index_of(Some(d))).collect())
    };
    check(
        "download_dirs".into(),
        indices(helper.download_dirs()),
        &doc["download_dirs"],
    );
    check(
        "library_dirs".into(),
        indices(helper.library_dirs()),
        &doc["library_dirs"],
    );
    check(
        "local_download_dirs".into(),
        indices(helper.local_download_dirs()),
        &doc["local_download_dirs"],
    );
    check(
        "local_library_dirs".into(),
        indices(helper.local_library_dirs()),
        &doc["local_library_dirs"],
    );
    for (name, expected) in doc["download_dir"].as_object().unwrap() {
        check(
            format!("download_dir {name}"),
            index_of(helper.download_dir(media(name).as_ref())),
            expected,
        );
    }
    for case in doc["by_save_path"].as_array().unwrap() {
        let m = media(case["media"].as_str().unwrap());
        let result =
            helper.get_download_dir_by_save_path(m.as_ref(), case["save_path"].as_str().unwrap());
        check(
            format!("by_save_path {case}"),
            index_of(result),
            &case["result"],
        );
    }
    for case in doc["by_task_path"].as_array().unwrap() {
        let m = media(case["media"].as_str().unwrap());
        let result =
            helper.get_download_dir_by_task_path(m.as_ref(), case["task_path"].as_str().unwrap());
        check(
            format!("by_task_path {case}"),
            index_of(result),
            &case["result"],
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn transfer_targets() {
    let doc = load("target.json");
    let resolver = CategoryResolver::new(Some(contract_policy()));
    let base = settings();
    let mut failures = Vec::new();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut settings = base.clone();
        for (key, value) in case["settings"].as_object().cloned().unwrap_or_default() {
            let value = value.as_str().map(str::to_owned);
            match key.as_str() {
                "MOVIE_RENAME_FORMAT" => settings.movie_rename_format = value.unwrap(),
                "TV_RENAME_FORMAT" => settings.tv_rename_format = value.unwrap(),
                "DEFAULT_SUB" => settings.default_sub = value,
                other => panic!("{other}"),
            }
        }
        let namer = Namer {
            settings: &settings,
            resolver: &resolver,
            hooks: &mp_naming::NoRenameHooks,
        };
        let meta = meta_from_snapshot(&case["meta_snapshot"]).unwrap();
        let media = media_from_spec(&case["media"]).unwrap();
        let item = fileitem(&case["fileitem"]);
        let episodes = episodes(&case["episodes"]);
        let result = namer.plan_target(
            &meta,
            &media,
            TargetRequest {
                fileitem: &item,
                target_path: "/library",
                need_rename: case["need_rename"] != false,
                need_notify: true,
                episodes: episodes.as_deref(),
            },
        );
        let actual = match result {
            Ok(plan) => {
                json!({
                    "final_target_path": plan.final_target_path,
                    "root_target_path": plan.root_target_path,
                    "skip_reason": plan.skip_reason,
                    "need_notify": plan.need_notify,
                    "items": plan.items,
                    "meta": {
                        "begin_season": plan.meta.begin_season, "end_season": plan.meta.end_season,
                        "total_season": plan.meta.total_season,
                        "begin_episode": plan.meta.begin_episode, "end_episode": plan.meta.end_episode,
                        "total_episode": plan.meta.total_episode,
                    },
                })
            }
            Err(TargetError::Rejected(message)) => {
                error_json("TransferPlanningRejectedError", &message)
            }
            Err(TargetError::Rename(error)) => rename_error_json(&error),
        };
        if !same_outcome(&actual, &case["result"]) {
            failures.push(format!("{name}: {actual} != {}", case["result"]));
        }
    }
    for case in doc["subtitles"].as_array().unwrap() {
        let file = case["name"].as_str().unwrap();
        let extension = file.rsplit('.').next().unwrap();
        let result = rename_subtitle(
            file,
            extension,
            "/target/24 Hours.2001.S02E01.[tmdbid=14064].srt",
            case["default_sub"].as_str(),
        );
        // 官方 2f493ad9b 起认得 `.English.`，基线还没有。
        let mut expected = case["result"].as_str().unwrap().to_owned();
        if file.contains(".English.") {
            let default = case["default_sub"] == "eng";
            let tag = if default { ".default.eng" } else { ".eng" };
            expected = expected.replace(&format!(".{extension}"), &format!("{tag}.{extension}"));
        }
        if result != expected {
            failures.push(format!("subtitle {case}: {result}"));
        }
    }
    for case in doc["disc_names"].as_array().unwrap() {
        let result = normalize_disc_folder_name(case["value"].as_str());
        // 官方 0550826ab 起盘号后面不能再跟数字或字母。
        let expected = match case["value"].as_str() {
            Some("disc1000") => Value::Null,
            _ => case["result"].clone(),
        };
        if json!(result) != expected {
            failures.push(format!("disc {case}: {result:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `validate_download_save_path`：期望值由 Python `app.application.directory` 对同一组目录配置计算
/// （存储身份快照为空）。
#[test]
fn download_save_path_validation() {
    let dirs = DirectoryConf::list(&json!([
        {"name": "电影", "priority": 1, "storage": "local", "download_path": "/downloads/movies"},
        {"name": "剧集", "priority": 2, "storage": "local", "download_path": "/downloads/tv/"},
        {"name": "网盘", "priority": 3, "storage": "alipan", "download_path": "/cloud/dl"},
        {"name": "网盘2", "priority": 4, "storage": "u115", "download_path": "/cloud/dl/sub"},
        {"name": "坏", "priority": 5, "storage": "local", "download_path": "relative/x"},
    ]));
    let helper = DirectoryHelper::new(
        dirs,
        Vec::new(),
        CategoryResolver::new(None),
        Arc::new(FirstSegment),
    );
    let ok = |s: &str| Ok::<String, String>(s.to_owned());
    let err = |s: &str| Err::<String, String>(s.to_owned());
    let cases = [
        ("/downloads/movies", ok("/downloads/movies")),
        (" /downloads/movies/a b/ ", ok("/downloads/movies/a b")),
        ("/downloads/other", err("保存路径不在允许的下载目录范围内")),
        ("电影", ok("/downloads/movies")),
        (" 剧集 ", ok("/downloads/tv")),
        ("不存在", err("未找到名为「不存在」的下载目录")),
        ("alipan:/cloud/dl/x", ok("alipan:/cloud/dl/x")),
        ("/cloud/dl/x", ok("alipan:/cloud/dl/x")),
        (
            "/cloud/dl/sub/y",
            err("保存路径匹配多个存储，请选择明确的存储目录"),
        ),
        ("u115:/cloud/dl", err("保存路径不在允许的下载目录范围内")),
        ("", err("保存路径不能为空")),
        ("/downloads/movies/../tv", err("保存路径不能包含上级目录")),
        ("C:\\dl", err("保存路径不在允许的下载目录范围内")),
        ("坏", err("未找到名为「坏」的下载目录")),
        ("foo/bar", err("保存路径必须是绝对路径")),
    ];
    for (input, expected) in cases {
        assert_eq!(
            helper.validate_download_save_path(input),
            expected,
            "{input:?}"
        );
    }
}
