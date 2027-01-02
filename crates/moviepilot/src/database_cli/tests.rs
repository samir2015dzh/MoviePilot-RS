//! 命令行在一次性库上的端到端验证：备份、列举、校验、还原。

use std::path::PathBuf;

use mp_config::{Environment, SettingValues};

use super::*;
use crate::test_db::{TestDb, admin_options};

/// 合成口令：测试库信任登录，不校验它，但任何输出里都不能出现。
const PASSWORD: &str = "synthetic-Pa55:w/rd";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("mp94-cli-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn settings(&self, database: &str) -> Settings {
        self.settings_with(database, true)
    }

    fn settings_with(&self, database: &str, backup_on_upgrade: bool) -> Settings {
        let env = Environment::new([(
            "CONFIG_DIR".to_owned(),
            self.0.join("config").display().to_string(),
        )]);
        let options = admin_options();
        let mut values = SettingValues::defaults(&env);
        values.db_postgresql_host = options.get_socket().map_or_else(
            || options.get_host().to_owned(),
            |socket| socket.display().to_string(),
        );
        values.db_postgresql_port = options.get_port().to_string();
        options
            .get_username()
            .clone_into(&mut values.db_postgresql_username);
        database.clone_into(&mut values.db_postgresql_database);
        PASSWORD.clone_into(&mut values.db_postgresql_password);
        values.config_dir = Some(self.0.join("config").display().to_string());
        values.db_backup_enable = true;
        values.db_backup_on_upgrade = backup_on_upgrade;
        values.db_backup_path = Some(self.0.join("backup").display().to_string());
        Settings::from_values(env, values)
    }

    async fn run(&self, database: &str, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let command = parse(&args).expect("参数有效");
        let result = run(command, self.settings(database), StopSignal::default()).await;
        let (Ok(text) | Err(text)) = &result;
        assert!(!text.contains(PASSWORD), "{text}");
        result
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn arguments_follow_the_python_command_group() {
    let parse = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        parse(&args)
    };
    let restore = |confirm| {
        Some(Command::Restore {
            name: "a.dump".to_owned(),
            confirm,
        })
    };
    assert_eq!(parse("backup"), Some(Command::Backup));
    assert_eq!(parse("list"), Some(Command::List));
    assert_eq!(
        parse("verify a.dump"),
        Some(Command::Verify("a.dump".to_owned()))
    );
    assert_eq!(parse("restore a.dump"), restore(false));
    assert_eq!(parse("restore a.dump --confirm"), restore(true));
    assert_eq!(parse("restore --confirm a.dump"), restore(true));
    assert_eq!(parse("restore --help"), Some(Command::Help));
    for line in [
        "",
        "drop",
        "verify",
        "verify a b",
        "backup now",
        "restore",
        "restore --confirm",
        "restore --yes",
        "restore a.dump --force",
        "restore a.dump b.dump --confirm",
    ] {
        assert_eq!(parse(line), None, "{line}");
    }
}

/// 没有 `--confirm` 时不还原；确认后数据回到备份时的样子。
#[tokio::test(flavor = "multi_thread")]
async fn backup_verify_and_confirmed_restore() {
    let sandbox = Sandbox::new("restore");
    let db = TestDb::create("dbcli").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let write = |value: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO systemconfig (key, value) VALUES ('Probe94', to_json($1::text)) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let read = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT value #>> '{}' FROM systemconfig WHERE key = 'Probe94'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    write("before").await;

    let listed = sandbox.run(db.name(), &["list"]).await;
    assert_eq!(listed.unwrap(), "暂无数据库备份");
    let output = sandbox.run(db.name(), &["backup"]).await.unwrap();
    let (header, line) = output.split_once('\n').unwrap();
    assert_eq!(header, HEADER);
    let cells: Vec<&str> = line.split('\t').collect();
    let [name, db_type, created_at, size, path] = cells[..] else {
        panic!("{line}");
    };
    assert_eq!(db_type, "postgresql");
    assert_eq!(&created_at[10..11], "T");
    let file = sandbox.0.join("backup").join(name);
    assert_eq!(path, file.display().to_string());
    assert_eq!(size, std::fs::metadata(&file).unwrap().len().to_string());
    let listed = sandbox.run(db.name(), &["list"]).await.unwrap();
    assert_eq!(listed.lines().count(), 2);
    assert!(listed.lines().nth(1).unwrap().starts_with(name));
    assert_eq!(
        sandbox.run(db.name(), &["verify", name]).await.unwrap(),
        format!("数据库备份校验通过：name={name} method=pg_restore --list")
    );

    write("after").await;
    assert_eq!(
        sandbox
            .run(db.name(), &["restore", name])
            .await
            .unwrap_err(),
        "离线还原必须使用 --confirm 明确确认"
    );
    assert_eq!(read().await, "after");
    assert_eq!(
        sandbox
            .run(db.name(), &["restore", name, "--confirm"])
            .await
            .unwrap(),
        format!("数据库还原完成：{name}")
    );
    assert_eq!(read().await, "before");
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_name_the_operation() {
    let sandbox = Sandbox::new("errors");
    let missing = format!("{}_missing", std::process::id());
    let broken = "moviepilot_v1.0.0_postgresql_20260101_030000.dump";
    std::fs::create_dir_all(sandbox.0.join("backup")).unwrap();
    std::fs::write(sandbox.0.join("backup").join(broken), "old").unwrap();
    for (args, expected) in [
        (vec!["backup"], "数据库备份失败："),
        (vec!["verify", "../a.dump"], "数据库备份校验失败："),
        (
            vec!["verify", broken],
            "数据库备份校验未通过（pg_restore --list）",
        ),
        (
            vec!["restore", broken, "--confirm"],
            "数据库还原失败：数据库备份校验失败",
        ),
    ] {
        let error = sandbox.run(&missing, &args).await.unwrap_err();
        assert!(error.starts_with(expected), "{args:?}: {error}");
    }
    assert_eq!(
        std::fs::read_dir(sandbox.0.join("backup")).unwrap().count(),
        1
    );
}

/// 只有会改动已有库的结构时才备份；关掉选项就不备份；备份建不成时不能继续升级。
#[tokio::test(flavor = "multi_thread")]
async fn upgrades_are_backed_up_first() {
    let sandbox = Sandbox::new("upgrade");
    let db = TestDb::create("upgrade").await;
    let pool = db.pool().await;
    let settings = sandbox.settings(db.name());
    let backups = || std::fs::read_dir(sandbox.0.join("backup")).map_or(0, Iterator::count);
    let before_upgrade = crate::upgrade_backup::before_upgrade;

    before_upgrade(&settings, &pool).await.unwrap();
    mp_db::prepare_database(&pool).await.unwrap();
    before_upgrade(&settings, &pool).await.unwrap();
    assert_eq!(backups(), 0);

    sqlx::query(
        "DELETE FROM _sqlx_migrations WHERE version = (SELECT max(version) FROM _sqlx_migrations)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let disabled = sandbox.settings_with(db.name(), false);
    before_upgrade(&disabled, &pool).await.unwrap();
    assert_eq!(backups(), 0);
    before_upgrade(&settings, &pool).await.unwrap();
    assert!(backups() > 0);

    std::fs::remove_dir_all(sandbox.0.join("backup")).unwrap();
    std::fs::write(sandbox.0.join("backup"), "不是目录").unwrap();
    let error = before_upgrade(&settings, &pool).await.unwrap_err();
    assert!(
        error.to_string().contains("DB_BACKUP_ON_UPGRADE"),
        "{error}"
    );
}
