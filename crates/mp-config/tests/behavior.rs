//! 关键行为的直观用例（完整对拍见 `contract.rs`）。全部使用临时目录，secrets 目录显式指定。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use mp_config::{ConfigError, Environment, PyValue, Settings, reject_unsupported_database_type};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("mp-config-behavior-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("secrets")).unwrap();
        Self { root }
    }

    fn env(&self, extra: &[(&str, &str)]) -> Environment {
        let mut vars = vec![
            (
                "CONFIG_DIR".to_owned(),
                self.root.join("config").display().to_string(),
            ),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                self.root.join("secrets").display().to_string(),
            ),
            ("HOME".to_owned(), self.root.display().to_string()),
        ];
        vars.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        Environment::new(vars)
    }

    fn app_env(&self) -> PathBuf {
        self.root.join("config/app.env")
    }

    fn secret(&self, name: &str, value: &str) {
        fs::write(self.root.join("secrets").join(name), value).unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn source_priority_is_init_env_dotenv_secrets_default() {
    let sb = Sandbox::new();
    fs::write(sb.app_env(), "PORT=2\nNGINX_PORT=12\nTZ=UTC\n").unwrap();
    sb.secret("PORT", "3");
    sb.secret("NGINX_PORT", "13");
    sb.secret("TZ", "Asia/Tokyo");
    sb.secret("HOST", "127.0.0.9");
    let env = sb.env(&[("PORT", "1"), ("NGINX_PORT", "11")]);
    let s = Settings::load_with(env, vec![("PORT".into(), PyValue::str("4"))]).unwrap();
    assert_eq!(s.port, 4);
    assert_eq!(s.nginx_port, 11);
    assert_eq!(s.tz, "UTC");
    assert_eq!(s.host, "127.0.0.9");
    assert_eq!(s.api_v1_str, "/api/v1");
    assert_eq!(s.listen_port().unwrap(), 4);
    // 有 secret 文件的字段都受保护，包括被更高优先级来源遮蔽的。
    assert_eq!(
        s.secret_fields()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["HOST", "NGINX_PORT", "PORT", "TZ"]
    );
}

#[test]
fn invalid_scalars_fall_back_to_default_and_are_written_back() {
    let sb = Sandbox::new();
    fs::write(
        sb.app_env(),
        "# 注释保留\nDEBUG=1\nPORT=abc\nWRITE_TIMEOUT=2\nHOST=' x '\n",
    )
    .unwrap();
    let s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    assert!(s.debug);
    assert_eq!(s.port, 3001);
    assert!((s.write_timeout - 2.0).abs() < f64::EPSILON);
    assert_eq!(s.host, "x");
    assert_eq!(
        fs::read_to_string(sb.app_env()).unwrap(),
        "# 注释保留\nDEBUG='True'\nPORT='3001'\nWRITE_TIMEOUT='2.0'\nHOST='x'\n"
    );
}

#[test]
fn invalid_values_from_env_are_not_written() {
    let sb = Sandbox::new();
    let s = Settings::load_with(sb.env(&[("PORT", "abc")]), Vec::new()).unwrap();
    assert_eq!(s.port, 3001);
    assert!(!sb.app_env().exists());
}

#[test]
fn complex_and_constrained_values_fail_loading() {
    let sb = Sandbox::new();
    let err = Settings::load_with(sb.env(&[("RMT_SUBEXT", ".a,.b")]), Vec::new()).unwrap_err();
    assert!(matches!(
        err,
        ConfigError::Source {
            field: "RMT_SUBEXT",
            ..
        }
    ));
    let err = Settings::load_with(sb.env(&[("API_WORKERS", "0")]), Vec::new()).unwrap_err();
    assert!(matches!(&err, ConfigError::Validation { errors } if errors[0].field == "API_WORKERS"));
}

#[test]
fn short_api_token_is_replaced_with_random_token() {
    let sb = Sandbox::new();
    fs::write(sb.app_env(), "API_TOKEN=short\n").unwrap();
    let s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    let token = s.api_token.clone().unwrap();
    assert_eq!(token.len(), 22);
    assert_eq!(
        fs::read_to_string(sb.app_env()).unwrap(),
        format!("API_TOKEN='{token}'\n")
    );
    assert_eq!(s.secret_key.len(), 43);
}

#[test]
fn update_setting_writes_and_respects_guards() {
    let sb = Sandbox::new();
    sb.secret("HOST", "127.0.0.1");
    let mut s = Settings::load_with(sb.env(&[("TZ", "UTC")]), Vec::new()).unwrap();

    let r = s.update_setting("PORT", &PyValue::str("8080"));
    assert_eq!((r.success, r.message.as_str()), (Some(true), ""));
    assert_eq!(s.port, 8080);
    let r = s.update_setting("PORT", &PyValue::from(8080));
    assert_eq!(r.success, None);
    let r = s.update_setting(
        "RMT_SUBEXT",
        &PyValue::List(vec![PyValue::str(".a"), PyValue::str("é")]),
    );
    assert_eq!(r.success, Some(true));
    assert_eq!(
        fs::read_to_string(sb.app_env()).unwrap(),
        "PORT='8080'\nRMT_SUBEXT='[\".a\", \"\\\\u00e9\"]'\n"
    );

    let r = s.update_setting("TZ", &PyValue::str("Asia/Tokyo"));
    assert_eq!(r.success, Some(false));
    assert_eq!(
        r.message,
        "配置项 'TZ' 已在环境变量中设置，请手动更新以保持一致性"
    );
    let r = s.update_setting("HOST", &PyValue::str("0.0.0.0"));
    assert_eq!(
        r.message,
        "配置项 'HOST' 由 secret 文件管理，请修改文件并重启"
    );
    let r = s.update_setting("CONFIG_PATH", &PyValue::str("/x"));
    assert_eq!(r.message, "配置项 'CONFIG_PATH' 不存在");

    // Rust 版额外拒绝会让下次启动失败的值。
    let r = s.update_setting("RMT_SUBEXT", &PyValue::str(".a,.b"));
    assert_eq!(r.success, Some(false));
    let r = s.update_setting("API_WORKERS", &PyValue::from(0));
    assert_eq!(r.success, Some(false));
    assert_eq!(s.api_workers, 1);

    let r = s.update_setting("PORT", &PyValue::None);
    assert_eq!(r.success, Some(true));
    assert_eq!(s.port, 3001);
}

/// 值里的换行、引号、注释符与反斜杠都留在引号内：不会写出额外的键，重新加载后原样读回。
#[test]
fn values_cannot_inject_other_keys() {
    let sb = Sandbox::new();
    let hostile = [
        "a\nSUPERUSER='evil'",
        "a'\nSUPERUSER='evil'\nX='",
        "a\\'\nSUPERUSER=evil\n#",
        "a\\",
        "a\\\\'",
        "a # SUPERUSER=evil",
        "\"a\"\r\nSUPERUSER=evil",
        "=a\nexport SUPERUSER=evil",
    ];
    for value in hostile {
        fs::write(sb.app_env(), "SUPERUSER=owner\nPORT=3001\n").unwrap();
        let mut s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
        let r = s.update_setting("TORRENT_TAG", &PyValue::str(value));
        assert_eq!(r.success, Some(true), "{value:?}：{}", r.message);
        assert_eq!(s.torrent_tag, value);
        // 再写一次别的键：解析刚写入的内容不会把它拆开。
        assert_eq!(
            s.update_setting("PORT", &PyValue::from(8080)).success,
            Some(true)
        );
        let loaded = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
        // 与 Python 一样以通用换行读取文件，回车换行读回时成为换行。
        assert_eq!(loaded.torrent_tag, value.replace("\r\n", "\n"), "{value:?}");
        assert_eq!((loaded.superuser.as_str(), loaded.port), ("owner", 8080));
    }
}

/// 改写只动目标行：注释、未知键、空行、顺序与文件权限保持原样，也不留下临时文件。
#[cfg(unix)]
#[test]
fn rewriting_keeps_comments_unknown_keys_and_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let sb = Sandbox::new();
    let text = "# 我的配置\n\nPORT=3001 # 端口\nMY_OWN_KEY=keep me\nexport OTHER=\"x\"\nTORRENT_TAG=old\n# 结尾";
    fs::write(sb.app_env(), text).unwrap();
    fs::set_permissions(sb.app_env(), fs::Permissions::from_mode(0o640)).unwrap();
    let mut s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    assert_eq!(
        s.update_setting("TORRENT_TAG", &PyValue::str("new"))
            .success,
        Some(true)
    );
    assert_eq!(
        s.update_setting("NGINX_PORT", &PyValue::from(4000)).success,
        Some(true)
    );
    assert_eq!(
        fs::read_to_string(sb.app_env()).unwrap(),
        format!(
            "{}\nNGINX_PORT='4000'\n",
            text.replace("TORRENT_TAG=old", "TORRENT_TAG='new'")
        )
    );
    let mode = fs::metadata(sb.app_env()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);
    assert_eq!(
        fs::read_dir(sb.root.join("config"))
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter(|name| name.starts_with(".tmp_"))
            .count(),
        0
    );
}

/// 改写失败时原文件逐字节不变，内存里的值也不变。
#[test]
fn failed_rewrite_leaves_file_and_memory_untouched() {
    let sb = Sandbox::new();
    fs::write(sb.app_env(), "PORT=3001\n").unwrap();
    let mut s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    // 不是 UTF-8，无法解析，改写必须放弃。
    let broken = b"PORT=3001\nNOTE=\xff\xfe\n";
    fs::write(sb.app_env(), broken).unwrap();
    let r = s.update_setting("PORT", &PyValue::from(8080));
    assert_eq!(r.success, Some(false));
    assert!(!r.message.is_empty());
    assert_eq!(s.port, 3001);
    assert_eq!(fs::read(sb.app_env()).unwrap(), broken);
}

/// 密钥类字段：提示不带值，签发用的密钥不接受空值。
#[test]
fn secrets_stay_out_of_messages_and_signing_keys_stay_set() {
    let sb = Sandbox::new();
    let mut s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    let before = s.secret_key.clone();
    for key in ["SECRET_KEY", "RESOURCE_SECRET_KEY"] {
        for value in [PyValue::str(""), PyValue::str("   ")] {
            let r = s.update_setting(key, &value);
            assert_eq!(r.success, Some(false), "{key}");
            assert_eq!(r.message, format!("配置项 '{key}' 不能为空"));
        }
    }
    assert_eq!(s.secret_key, before);
    for key in ["GITHUB_TOKEN", "COOKIECLOUD_PASSWORD", "SECRET_KEY"] {
        let r = s.update_setting(key, &PyValue::str("  hunter2-value  "));
        assert_eq!(r.success, Some(true), "{key}");
        assert_eq!(
            r.message,
            format!("配置项 '{key}' 的值无效，已替换为安全值")
        );
    }
    assert_eq!(s.secret_key, "hunter2-value");
}

#[test]
fn legacy_db_type_is_rejected() {
    let sb = Sandbox::new();
    for (value, ok) in [
        ("", true),
        (" PostgreSQL ", true),
        ("postgresql", true),
        ("sqlite", false),
        (" MySQL ", false),
    ] {
        let result = reject_unsupported_database_type(&sb.env(&[("DB_TYPE", value)]));
        assert_eq!(result.is_ok(), ok, "{value:?}");
    }
    fs::write(sb.app_env(), "DB_TYPE=sqlite\n").unwrap();
    let err = Settings::load_with(sb.env(&[]), Vec::new()).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("DB_TYPE=sqlite"), "{message}");
    assert!(message.contains("docs/postgresql-setup.md"), "{message}");
    // 环境变量优先于 app.env。
    assert!(reject_unsupported_database_type(&sb.env(&[("DB_TYPE", "")])).is_ok());
}

#[test]
fn runtime_directories_are_created() {
    let sb = Sandbox::new();
    let s = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    for dir in [
        s.config_path(),
        s.temp_path(),
        s.log_path(),
        s.cookie_path(),
    ] {
        assert!(dir.is_dir(), "{}", dir.display());
    }
    assert!(!s.cache_path().exists());
}

#[test]
fn read_only_loading_leaves_the_directory_alone() {
    let sb = Sandbox::new();
    let env_file = sb.root.join("config/app.env");
    // 数字写错会被改成默认值并写回，普通加载改文件，只读加载不改。
    fs::write(&env_file, "PORT=abc\nSECRET_KEY=synthetic-secret-key\n").unwrap();
    let before = fs::read(&env_file).unwrap();
    let names = |dir: &std::path::Path| {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let read_only = Settings::load_read_only(sb.env(&[])).unwrap();
    assert_eq!(fs::read(&env_file).unwrap(), before);
    assert_eq!(names(&sb.root.join("config")), ["app.env"]);
    let normal = Settings::load_with(sb.env(&[]), Vec::new()).unwrap();
    assert_ne!(
        fs::read(&env_file).unwrap(),
        before,
        "普通加载应写回修正后的值"
    );
    assert!(names(&sb.root.join("config")).len() > 1);
    assert_eq!(read_only.get("PORT"), normal.get("PORT"));
    assert_eq!(read_only.get("SECRET_KEY"), normal.get("SECRET_KEY"));
}
