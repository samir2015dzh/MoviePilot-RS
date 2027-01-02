//! 与 Python 版导出的配置契约（`contracts/config/`）逐项对拍。
//!
//! 夹具由 `scripts/export_config_contract.py` 从 Python 仓生成；测试只用临时目录，
//! secrets 目录总是显式指定或关闭，不读写真实的 `/run/secrets`、`/config` 与用户目录。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mp_config::{
    ConfigError, Environment, FIELDS, PyValue, RenameKind, SettingValues, Settings, dotenv, field,
    generic_convert,
};
use serde_json::Value;

const EXE_DIR: &str = "/opt/moviepilot";

fn contract(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/config")
        .join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {}: {e}", path.display()));
    let mut doc: Value = serde_json::from_str(&text).unwrap();
    // 官方 691689243（v3.3.1）把空结果的保存时间从 30 分钟改为 2 小时，契约按改之前的版本导出。
    for field in doc["fields"].as_array_mut().into_iter().flatten() {
        if field["name"] == "EMPTY_RESULT_CACHE_TTL" {
            field["default"] = Value::from(7200);
        }
    }
    if let Some(ttl) = doc.pointer_mut("/cases/0/output/values/EMPTY_RESULT_CACHE_TTL") {
        *ttl = Value::from(7200);
    }
    doc
}

fn sentinel_token(nbytes: usize) -> String {
    format!("<token_urlsafe:{nbytes}>")
}

fn test_env<K: Into<String>, V: Into<String>>(
    vars: impl IntoIterator<Item = (K, V)>,
) -> Environment {
    Environment::new(vars)
        .with_exe_dir(EXE_DIR)
        .with_token_generator(sentinel_token)
}

/// 夹具里的值转成 `PyValue`：`{"$float": "inf"}` 表示非有限浮点数，`<tmp>` 替换成临时目录。
fn expected(value: &Value, tmp: &str) -> PyValue {
    match value {
        Value::Object(map) if map.len() == 1 && map.contains_key("$float") => {
            PyValue::Float(map["$float"].as_str().unwrap().parse().unwrap())
        }
        Value::String(s) => PyValue::Str(s.replace("<tmp>", tmp)),
        Value::Array(items) => PyValue::List(items.iter().map(|v| expected(v, tmp)).collect()),
        Value::Object(map) => PyValue::Dict(
            map.iter()
                .map(|(k, v)| (k.clone(), expected(v, tmp)))
                .collect(),
        ),
        other => PyValue::from_json(other),
    }
}

fn same(actual: &PyValue, expected: &PyValue) -> bool {
    match (actual, expected) {
        (PyValue::Float(a), PyValue::Float(b)) => {
            a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
        }
        (PyValue::List(a), PyValue::List(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))
        }
        (PyValue::Dict(a), PyValue::Dict(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|((k, x), (l, y))| k == l && same(x, y))
        }
        (a, b) => a == b,
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mp-config-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(&path).unwrap())
    }

    fn str(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn snapshot(&self) -> BTreeSet<String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                if path.is_dir() {
                    out.insert(format!("{rel}/"));
                    walk(root, &path, out);
                } else {
                    out.insert(rel);
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.0, &self.0, &mut out);
        out
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn field_catalog_matches_python() {
    let doc = contract("fields.json");
    let fields = doc["fields"].as_array().unwrap();
    // 官方 v3.3.6 加的清理天数，基线里还没有。
    let added =
        |spec: &&mp_config::FieldSpec| !spec.name.starts_with("DATA_CLEANUP_SUBSCRIBE_ACTIVITY_");
    let known: Vec<_> = FIELDS.iter().filter(added).collect();
    assert_eq!(FIELDS.len() - known.len(), 2);
    assert_eq!(fields.len(), known.len(), "字段数量");
    assert_eq!(
        usize::try_from(doc["meta"]["count"].as_u64().unwrap()).unwrap(),
        known.len()
    );
    let defaults = SettingValues::defaults(&test_env(Vec::<(String, String)>::new()));
    for (expected_field, spec) in fields.iter().zip(known) {
        let name = expected_field["name"].as_str().unwrap();
        assert_eq!(spec.name, name, "字段顺序");
        assert_eq!(
            spec.kind.python_type(),
            expected_field["type"].as_str().unwrap(),
            "{name} 类型"
        );
        assert_eq!(
            spec.ge,
            expected_field.get("ge").and_then(Value::as_i64),
            "{name} ge"
        );
        assert_eq!(
            spec.le,
            expected_field.get("le").and_then(Value::as_i64),
            "{name} le"
        );
        let policy = expected_field.get("policy");
        let converter = policy.and_then(|p| p["converter"].as_str());
        let validate = policy.and_then(|p| p["validate"].as_str());
        let sensitive = policy.is_some_and(|p| p["sensitive"].as_bool().unwrap());
        assert_eq!(
            spec.policy.converter.map(|c| match c {
                mp_config::Converter::ApiToken => "_normalize_api_token",
                mp_config::Converter::MediaSources => "_drop_removed_media_sources",
            }),
            converter,
            "{name} converter"
        );
        assert_eq!(
            spec.policy.validate.map(|v| match v {
                mp_config::Validator::RustAccel => "_validate_rust_accel",
                mp_config::Validator::SiteUserAgent => "_validate_site_user_agent",
            }),
            validate,
            "{name} validate"
        );
        assert_eq!(spec.policy.sensitive, sensitive, "{name} sensitive");
        let actual = defaults.get(name).unwrap();
        let want = expected(&expected_field["default"], "");
        assert!(
            same(&actual, &want),
            "{name} 默认值：{actual:?} != {want:?}"
        );
    }
}

#[test]
fn derived_members_are_covered() {
    let doc = contract("fields.json");
    let python: BTreeSet<&str> = doc["derived"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    // 每个 Python 派生属性或方法在 Rust 中的对应，或者未实现的原因。
    let rust: BTreeSet<&str> = [
        "CACHE_PATH",                // cache_path
        "CONF",                      // conf
        "CONFIG_PATH",               // config_path
        "COOKIE_PATH",               // cookie_path
        "DATABASE_BACKUP_PATH",      // database_backup_path
        "DB_POSTGRESQL_SOCKET_MODE", // db_postgresql_socket_mode
        "DB_POSTGRESQL_TARGET",      // db_postgresql_target
        "DB_POSTGRESQL_URL",         // db_postgresql_url
        "GITHUB_HEADERS",            // github_headers
        "INNER_CONFIG_PATH",         // inner_config_path
        "LOG_MAX_FILE_SIZE_BYTES",   // log_max_file_size_bytes
        "LOG_PATH",                  // log_path
        "MP_DOMAIN",                 // 未实现：依赖 UrlUtils.combine_url，随 URL 工具移植
        "NORMAL_USER_AGENT",         // NORMAL_USER_AGENT 常量
        "PACKAGE_CACHE_PATH",        // package_cache_path
        "PLUGIN_DATA_PATH",          // plugin_data_path
        "PROXY",                     // proxy
        "PROXY_SERVER",              // proxy_server
        "RENAME_FORMAT",             // rename_format
        "REPO_GITHUB_HEADERS",       // repo_github_headers
        "RESOURCE_VERSION_FLAG",     // resource_version_flag
        "ROOT_PATH",                 // root_path（可执行文件目录）
        "TEMP_PATH",                 // temp_path
        "TMDB_IMAGE_URL",            // tmdb_image_url
        "USER_AGENT",                // user_agent
        "VERSION_FLAG",              // version_flag
    ]
    .into_iter()
    .collect();
    assert_eq!(python, rust);
}

#[test]
fn converter_matches_python() {
    let doc = contract("units.json");
    let env = test_env(Vec::<(String, String)>::new());
    let defaults = SettingValues::defaults(&env);
    for case in doc["converter"].as_array().unwrap() {
        let name = case["field"].as_str().unwrap();
        let spec = field(name).unwrap();
        let value = expected(&case["value"], "");
        let original = expected(&case["original"], "");
        let default = defaults.get(name).unwrap();
        let (converted, needs_update) = generic_convert(spec, &value, &original, &default, &env);
        let label = format!("{name} {value:?} / {original:?}");
        assert_eq!(
            needs_update,
            case["needs_update"].as_bool().unwrap(),
            "{label}"
        );
        if case["converted"] == "<PydanticUndefined>" {
            // 已知差异：Python 对 default_factory 字段取到 PydanticUndefined，Rust 取真正的默认值。
            assert!(same(&converted, &default), "{label}");
            continue;
        }
        let want = expected(&case["converted"], "");
        assert!(
            same(&converted, &want),
            "{label}: {converted:?} != {want:?}"
        );
        assert_eq!(
            converted.py_str(),
            case["str_converted"].as_str().unwrap(),
            "{label}"
        );
    }
}

#[test]
fn lax_validation_matches_pydantic() {
    let doc = contract("units.json");
    let representative = |ty: &str| match ty {
        "bool" => "DEBUG",
        "int" => "PORT",
        "float" => "WRITE_TIMEOUT",
        "str" => "HOST",
        "Optional[str]" => "PROXY_HOST",
        "Optional[bool]" => "COOKIECLOUD_ENABLE_LOCAL",
        "Optional[int]" => "COOKIECLOUD_INTERVAL",
        "list[str]" => "RMT_SUBEXT",
        "list[int]" => "ANIME_GENREIDS",
        "dict[str, bool]" => "MODULE_ENABLE",
        "dict[str, Any]" => "DB_CONNECT_ARGS",
        other => panic!("未知类型 {other}"),
    };
    for case in doc["lax"].as_array().unwrap() {
        let ty = case["type"].as_str().unwrap();
        let name = representative(ty);
        assert_eq!(field(name).unwrap().kind.python_type(), ty);
        let value = expected(&case["value"], "");
        let result = SettingValues::coerce(name, &value);
        match case.get("ok") {
            Some(ok) => {
                let want = expected(ok, "");
                let got = result.unwrap_or_else(|e| panic!("{ty} {value:?}: {e}"));
                assert!(same(&got, &want), "{ty} {value:?}: {got:?} != {want:?}");
            }
            None => assert!(result.is_err(), "{ty} {value:?} 应失败"),
        }
    }
}

#[test]
fn dotenv_parse_matches_python_dotenv() {
    let doc = contract("units.json");
    let tmp = TempDir::new();
    for (index, case) in doc["dotenv_parse"].as_array().unwrap().iter().enumerate() {
        let text = case["text"].as_str().unwrap();
        let path = tmp.0.join(format!("case{index}.env"));
        fs::write(&path, text).unwrap();
        let environ = case["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
        let got = dotenv::read_values(&path, &environ).unwrap();
        let want: Vec<(String, Option<String>)> = case["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_owned(),
                    pair[1].as_str().map(str::to_owned),
                )
            })
            .collect();
        assert_eq!(got, want, "{text:?}");
    }
}

#[test]
fn dotenv_write_matches_python_dotenv() {
    let doc = contract("units.json");
    let tmp = TempDir::new();
    for (index, case) in doc["dotenv_write"].as_array().unwrap().iter().enumerate() {
        let path = tmp.0.join(format!("case{index}.env"));
        if let Some(text) = case["text"].as_str() {
            fs::write(&path, text).unwrap();
        }
        let op = case["op"].as_array().unwrap();
        let key = op[1].as_str().unwrap();
        match op[0].as_str().unwrap() {
            "set" => dotenv::set_key(&path, key, op[2].as_str().unwrap()).unwrap(),
            _ => {
                dotenv::unset_key(&path, key).unwrap();
            }
        }
        let after = fs::read_to_string(&path).ok();
        assert_eq!(after.as_deref(), case["after"].as_str(), "{case}");
    }
}

#[test]
fn python_str_repr_json_match() {
    let doc = contract("units.json");
    for case in doc["pystr"].as_array().unwrap() {
        let value = expected(&case["value"], "");
        assert_eq!(value.py_str(), case["str"].as_str().unwrap(), "{value:?}");
        assert_eq!(value.py_repr(), case["repr"].as_str().unwrap(), "{value:?}");
        assert_eq!(
            value.json_dumps(),
            case["json"].as_str().unwrap(),
            "{value:?}"
        );
    }
}

#[test]
fn derived_properties_match_python() {
    let doc = contract("units.json");
    for case in doc["properties"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let vars: Vec<(String, String)> = case
            .get("env")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let env = test_env(vars)
            .with_docker(case.get("docker").and_then(Value::as_bool).unwrap_or(false));
        let mut values = SettingValues::defaults(&env);
        for (name, value) in case["values"].as_object().unwrap() {
            values.set(name, &expected(value, "")).unwrap();
        }
        let s = Settings::from_values(env, values);
        let p = &case["properties"];
        assert_path_properties(id, &s, p);
        assert_service_properties(id, &s, p);
    }
}

fn assert_path_properties(id: &str, s: &Settings, p: &Value) {
    let path = |key: &str| PathBuf::from(p[key].as_str().unwrap());
    assert_eq!(s.version_flag(), p["VERSION_FLAG"], "{id}");
    assert_eq!(
        s.resource_version_flag(),
        p["RESOURCE_VERSION_FLAG"],
        "{id}"
    );
    assert_eq!(mp_config::NORMAL_USER_AGENT, p["NORMAL_USER_AGENT"], "{id}");
    assert_eq!(s.config_path(), path("CONFIG_PATH"), "{id}");
    assert_eq!(s.temp_path(), path("TEMP_PATH"), "{id}");
    assert_eq!(s.cache_path(), path("CACHE_PATH"), "{id}");
    assert_eq!(s.package_cache_path(), path("PACKAGE_CACHE_PATH"), "{id}");
    assert_eq!(s.plugin_data_path(), path("PLUGIN_DATA_PATH"), "{id}");
    assert_eq!(
        s.database_backup_path(),
        path("DATABASE_BACKUP_PATH"),
        "{id}"
    );
    assert_eq!(s.log_path(), path("LOG_PATH"), "{id}");
    assert_eq!(s.cookie_path(), path("COOKIE_PATH"), "{id}");
    let conf = s.conf();
    let c = &p["CONF"];
    for (key, value) in [
        ("torrents", conf.torrents),
        ("refresh", conf.refresh),
        ("tmdb", conf.tmdb),
        ("douban", conf.douban),
        ("fanart", conf.fanart),
        ("meta", conf.meta),
        ("scheduler", conf.scheduler),
        ("threadpool", conf.threadpool),
    ] {
        assert_eq!(value, c[key].as_i64().unwrap(), "{id} CONF.{key}");
    }
}

fn assert_service_properties(id: &str, s: &Settings, p: &Value) {
    let headers = |key: &str| -> Vec<(String, String)> {
        p[key]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect()
    };
    let proxy = s
        .proxy()
        .map(|p| serde_json::json!({"http": p.http, "https": p.https}));
    assert_eq!(proxy.unwrap_or(Value::Null), p["PROXY"], "{id} PROXY");
    let server = s.proxy_server().map(|ps| {
        let mut m = serde_json::Map::new();
        m.insert("server".into(), ps.server.into());
        if let Some(u) = ps.username {
            m.insert("username".into(), u.into());
        }
        if let Some(pw) = ps.password {
            m.insert("password".into(), pw.into());
        }
        Value::Object(m)
    });
    assert_eq!(
        server.unwrap_or(Value::Null),
        p["PROXY_SERVER"],
        "{id} PROXY_SERVER"
    );
    assert_eq!(
        s.db_postgresql_socket_mode(),
        p["DB_POSTGRESQL_SOCKET_MODE"],
        "{id}"
    );
    assert_eq!(s.db_postgresql_target(), p["DB_POSTGRESQL_TARGET"], "{id}");
    assert_eq!(s.db_postgresql_url(None), p["DB_POSTGRESQL_URL"], "{id}");
    assert_eq!(
        s.db_postgresql_url(Some("asyncpg")),
        p["DB_POSTGRESQL_URL(asyncpg)"],
        "{id}"
    );
    assert_eq!(s.github_headers(), headers("GITHUB_HEADERS"), "{id}");
    assert_eq!(
        s.repo_github_headers(None),
        headers("REPO_GITHUB_HEADERS(None)"),
        "{id}"
    );
    for repo in ["u1/r1", "u2/r2", "u3/r3"] {
        let key = format!("REPO_GITHUB_HEADERS({repo})");
        assert_eq!(
            s.repo_github_headers(Some(repo)),
            headers(&key),
            "{id} {key}"
        );
    }
    assert_eq!(
        s.rename_format(RenameKind::Tv),
        p["RENAME_FORMAT(TV)"],
        "{id}"
    );
    assert_eq!(
        s.rename_format(RenameKind::Movie),
        p["RENAME_FORMAT(MOVIE)"],
        "{id}"
    );
    assert_eq!(
        s.tmdb_image_url(None, "original")
            .map_or(Value::Null, Value::from),
        p["TMDB_IMAGE_URL(None)"],
        "{id}"
    );
    assert_eq!(
        s.tmdb_image_url(Some("/a.jpg"), "original").unwrap(),
        p["TMDB_IMAGE_URL(/a.jpg)"],
        "{id}"
    );
    assert_eq!(
        s.tmdb_image_url(Some("b.jpg"), "w500").unwrap(),
        p["TMDB_IMAGE_URL(b.jpg,w500)"],
        "{id}"
    );
    assert_eq!(
        s.log_max_file_size_bytes(),
        p["LOG_MAX_FILE_SIZE_BYTES"].as_i64().unwrap(),
        "{id}"
    );
}

/// 按夹具准备临时目录，返回环境与初始化参数。
fn prepare_load_case(input: &Value, tmp: &TempDir) -> (Environment, Vec<(String, PyValue)>) {
    let t = tmp.str();
    let home = tmp.0.join("home");
    let config = tmp.0.join("config");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&config).unwrap();
    if let Some(secrets) = input.get("secrets").and_then(Value::as_object) {
        let dir = tmp.0.join("secrets");
        fs::create_dir(&dir).unwrap();
        for (name, content) in secrets {
            match content.as_str() {
                Some(text) => fs::write(dir.join(name), text).unwrap(),
                None => fs::create_dir(dir.join(name.trim_end_matches('/'))).unwrap(),
            }
        }
    }
    if input.get("secrets_file").is_some() {
        fs::write(tmp.0.join("secrets"), "not a directory").unwrap();
    }
    if let Some(secrets) = input.get("home_secrets").and_then(Value::as_object) {
        fs::create_dir(home.join("sec")).unwrap();
        for (name, content) in secrets {
            fs::write(home.join("sec").join(name), content.as_str().unwrap()).unwrap();
        }
    }
    if let Some(text) = input.get("app_env").and_then(Value::as_str) {
        let path = config.join("app.env");
        fs::write(&path, text.replace("<tmp>", t)).unwrap();
        #[cfg(unix)]
        set_mode(
            &path,
            u32::try_from(
                input
                    .get("app_env_mode")
                    .and_then(Value::as_u64)
                    .unwrap_or(0o644),
            )
            .unwrap(),
        );
    }
    let vars: Vec<(String, String)> = input["full_env"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().replace("<tmp>", t)))
        .collect();
    let init = input
        .get("init")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), expected(v, t))).collect())
        .unwrap_or_default();
    (test_env(vars), init)
}

fn check_values(id: &str, settings: &Settings, want: &serde_json::Map<String, Value>, t: &str) {
    for spec in FIELDS {
        let actual = settings.get(spec.name).unwrap();
        // 基线里没有官方 v3.3.6 加的清理天数。
        let Some(raw) = want.get(spec.name) else {
            assert!(spec.name.starts_with("DATA_CLEANUP_SUBSCRIBE_ACTIVITY_"));
            continue;
        };
        // Python 的 update_setting 不做类型校验，内存里可能留着字符串；按字段类型转换后比较。
        let want = SettingValues::coerce(spec.name, &expected(raw, t))
            .unwrap_or_else(|e| panic!("{id} {}：期望值无法转换：{e}", spec.name));
        assert!(
            same(&actual, &want),
            "{id} {}: {actual:?} != {want:?}",
            spec.name
        );
    }
}

fn check_error(id: &str, err: &ConfigError, want: &Value) {
    match (err, want["kind"].as_str().unwrap()) {
        (ConfigError::Source { field, origin }, "SettingsError") => {
            assert_eq!(*field, want["field"], "{id}");
            assert_eq!(origin.python_name(), want["source"], "{id}");
        }
        (ConfigError::Validation { errors }, "ValidationError") => {
            let mut fields: Vec<&str> = errors.iter().map(|e| e.field).collect();
            fields.sort_unstable();
            let want: Vec<&str> = want["fields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(fields, want, "{id}");
        }
        (ConfigError::UnsupportedDatabaseType { .. }, "UnsupportedDatabaseTypeError") => {
            assert_eq!(err.to_string(), want["message"], "{id}");
        }
        (err, kind) => panic!("{id}: 错误类型不符：{err:?} vs {kind}"),
    }
}

/// 依次执行夹具中的 `update_setting` 与 `update_settings`，比对结果。
fn check_updates(id: &str, case: &Value, settings: &mut Settings, t: &str) {
    let output = &case["output"];
    if let Some(updates) = output.get("updates").and_then(Value::as_array) {
        for update in updates {
            let key = update["key"].as_str().unwrap();
            let value = expected(&update["value"], t);
            let result = settings.update_setting(key, &value);
            assert_eq!(
                result.success,
                update["success"].as_bool(),
                "{id} {key} {value:?}"
            );
            assert_eq!(
                result.message,
                update["message"].as_str().unwrap().replace("<tmp>", t),
                "{id} {key} {value:?}"
            );
        }
    }
    if let Some(many) = output.get("update_many").and_then(Value::as_object) {
        let items: Vec<(String, PyValue)> = case["input"]["update_many"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), expected(v, t)))
            .collect();
        let results = settings.update_settings(items);
        assert_eq!(results.len(), many.len(), "{id}");
        for ((key, result), (want_key, want)) in results.iter().zip(many) {
            assert_eq!(key, want_key, "{id}");
            assert_eq!(result.success, want["success"].as_bool(), "{id} {key}");
            assert_eq!(
                result.message,
                want["message"].as_str().unwrap(),
                "{id} {key}"
            );
        }
    }
}

#[test]
fn load_and_update_cases_match_python() {
    let doc = contract("load_cases.json");
    let cases = doc["cases"].as_array().unwrap();
    let base_values = cases[0]["output"]["values"].as_object().unwrap().clone();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let output = &case["output"];
        let tmp = TempDir::new();
        let t = tmp.str().to_owned();
        let (env, init) = prepare_load_case(&case["input"], &tmp);
        let before = tmp.snapshot();
        let result = Settings::load_with(env, init);

        match (&result, output.get("error")) {
            (Err(err), Some(want)) => check_error(id, err, want),
            (Ok(_), Some(want)) => panic!("{id}: 应失败：{want}"),
            (Err(err), None) => panic!("{id}: 不应失败：{err:?}"),
            (Ok(_), None) => {}
        }

        if let Ok(mut settings) = result {
            let mut want = base_values.clone();
            if let Some(diff) = output.get("values_diff").and_then(Value::as_object) {
                want.extend(diff.clone());
            }
            check_values(id, &settings, &want, &t);
            let secret_fields: Vec<&str> = output["secret_fields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(
                settings
                    .secret_fields()
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                secret_fields,
                "{id}"
            );

            check_updates(id, case, &mut settings, &t);
            if let Some(diff) = output
                .get("values_after_update_diff")
                .and_then(Value::as_object)
            {
                let mut want = base_values.clone();
                want.extend(diff.clone());
                check_values(&format!("{id}（更新后）"), &settings, &want, &t);
            }
        }

        let env_file = tmp.0.join("config/app.env");
        let after = fs::read_to_string(&env_file).ok();
        let want_after = output["app_env_after"]
            .as_str()
            .map(|s| s.replace("<tmp>", &t));
        assert_eq!(after, want_after, "{id} app.env");
        #[cfg(unix)]
        if let Some(mode) = output.get("app_env_mode_after").and_then(Value::as_u64) {
            assert_eq!(u64::from(mode_of(&env_file)), mode, "{id} app.env 权限");
        }
        let created: Vec<String> = tmp.snapshot().difference(&before).cloned().collect();
        let want_created: Vec<&str> = output["created_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(created, want_created, "{id} 新建路径");
    }
}
