//! 用真实的 `pg_dump`、`pg_restore` 与一次性库验证备份、还原和各种失败路径。
//!
//! 需要 `MOVIEPILOT_TEST_PG_URL` 与和它同主版本或更高的 PostgreSQL 客户端；只读写自建自删的库与临时目录。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_maintenance::backup::{
    BackupError, BackupPolicy, Connection, DatabaseBackupService, PostgresBackup, ServiceOptions,
    SystemTools, ToolCommand, ToolOutput, ToolRunner, server_major,
};
use mp_maintenance::{BoxFuture, StopSignal};
use sqlx::PgPool;
use support::{TestDb, admin_options, schema_fingerprint};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::{Layer, Registry};

/// 合成口令：测试库信任登录，不校验它，但任何输出里都不能出现。
const PASSWORD: &str = "synthetic-Pa55:w/rd";
/// 替身 `pg_dump`：向 `--file` 指定的文件写一段内容。
const WRITE: &str = "while [ \"$1\" != --file ]; do shift; done; printf 'PGDMP partial' > \"$2\"; ";
const OLD: &str = "moviepilot_v1.0.0_postgresql_20260101_030000.dump";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("mp94-backup-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn root(&self) -> PathBuf {
        self.0.join("backup")
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root())
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// 写一个替身工具。
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn connection(database: &str) -> Connection {
    let options = admin_options();
    let host = options.get_socket().map_or_else(
        || options.get_host().to_owned(),
        |socket| socket.display().to_string(),
    );
    Connection {
        host,
        port: options.get_port().to_string(),
        username: options.get_username().to_owned(),
        database: database.to_owned(),
        password: PASSWORD.to_owned(),
        ssl: Vec::new(),
    }
}

/// 把 `pg_dump` 换成脚本，其余照常。
#[derive(Clone)]
struct Replaced {
    system: SystemTools,
    pg_dump: PathBuf,
}

impl ToolRunner for Replaced {
    fn resolve(&self, tool: &str) -> Option<PathBuf> {
        if tool.ends_with("pg_dump") {
            return Some(self.pg_dump.clone());
        }
        self.system.resolve(tool)
    }

    fn run(&self, command: ToolCommand) -> BoxFuture<'_, Result<ToolOutput, BackupError>> {
        self.system.run(command)
    }
}

struct Setup {
    sandbox: Sandbox,
    pool: PgPool,
    db: TestDb,
    stop: StopSignal,
}

impl Setup {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        Self {
            sandbox: Sandbox::new(label),
            pool,
            db,
            stop: StopSignal::default(),
        }
    }

    fn tools(&self) -> SystemTools {
        SystemTools::new(self.stop.clone())
    }

    fn service_with(&self, database: &str, tools: Arc<dyn ToolRunner>) -> DatabaseBackupService {
        let root = self.sandbox.root();
        DatabaseBackupService::new(
            Arc::new(PostgresBackup::new(
                connection(database),
                server_major(self.pool.clone()),
                tools,
            )),
            Arc::new(move || BackupPolicy::new(root.clone(), 0, 0)),
            ServiceOptions {
                version: Some("1.0.0".into()),
                stop: self.stop.clone(),
                ..ServiceOptions::default()
            },
        )
    }

    fn service(&self) -> DatabaseBackupService {
        self.service_with(self.db.name(), Arc::new(self.tools()))
    }

    fn scripted(&self, body: &str) -> DatabaseBackupService {
        let pg_dump = self.sandbox.script("pg_dump", body);
        let tools = Replaced {
            system: self.tools(),
            pg_dump,
        };
        self.service_with(self.db.name(), Arc::new(tools))
    }
}

async fn contents(pool: &PgPool) -> Vec<String> {
    let mut out = Vec::new();
    for table in ["message", "subscribe", "outboxmessage"] {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT t::text FROM {table} t ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        out.push(format!("{table}: {rows:?}"));
    }
    out
}

/// 备份 → 改坏数据库 → 还原：结构、数据与自增序列都回到备份时；另外还原到一个空库，结果相同。
#[tokio::test(flavor = "multi_thread")]
async fn restore_brings_back_schema_data_and_sequences() {
    let setup = Setup::new("restore").await;
    let pool = &setup.pool;
    for sql in [
        "INSERT INTO message (title, reg_time) VALUES ('甲', '2026-01-01'), ('乙 ''引号''', NULL)",
        "INSERT INTO subscribe (name, state, note) VALUES ('剧', 'R', '[1, 2]')",
        "INSERT INTO outboxmessage (event_key, topic, payload_version, payload, status, attempt, next_retry_at, \
         created_at) VALUES ('e', 't', 1, '{\"a\": \"乙\"}', 'pending', 0, 'x', 'x')",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let service = setup.service();
    let artifact = service.create().await.unwrap();
    let path = setup.sandbox.root().join(&artifact.name);
    assert_eq!(artifact.path, path);
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(
        setup
            .sandbox
            .root()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(path.metadata().unwrap().len(), artifact.size);
    let check = service.verify(&artifact.name).await.unwrap();
    assert!(check.valid && check.detail.is_none());

    let mut conn = setup.db.connect().await;
    let (schema, data) = (schema_fingerprint(&mut conn).await, contents(pool).await);
    for sql in [
        "DELETE FROM message",
        "UPDATE subscribe SET name = '改过', state = 'S'",
        "INSERT INTO outboxmessage (event_key, topic, payload_version, payload, status, attempt, next_retry_at, \
         created_at) VALUES ('late', 't', 1, '{}', 'pending', 0, 'x', 'x')",
        "ALTER TABLE message DROP COLUMN title",
        "DROP TABLE siteuserdata",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let restored = service.restore(&artifact.name).await.unwrap();
    assert_eq!(
        (&restored.name, restored.size),
        (&artifact.name, artifact.size)
    );
    // 表结构变了，旧连接上缓存的语句作废。
    let fresh = setup.db.pool().await;
    assert_eq!(schema_fingerprint(&mut conn).await, schema);
    assert_eq!(contents(&fresh).await, data);
    let id: i32 = sqlx::query_scalar("INSERT INTO message (title) VALUES ('丙') RETURNING id")
        .fetch_one(&fresh)
        .await
        .unwrap();
    assert_eq!(id, 3, "序列一并还原");
    mp_db::prepare_database(&fresh)
        .await
        .expect("还原后可以正常启动");

    let empty = TestDb::create("restoreto").await;
    let service = setup.service_with(empty.name(), Arc::new(setup.tools()));
    service.restore(&artifact.name).await.unwrap();
    let mut conn = empty.connect().await;
    assert_eq!(schema_fingerprint(&mut conn).await, schema);
    assert_eq!(contents(&empty.pool().await).await, data);
}

/// 还原失败时数据库不变：归档损坏在执行前就被校验拦下，执行中出错则整个事务回滚。
#[tokio::test(flavor = "multi_thread")]
async fn failed_restore_changes_nothing() {
    let setup = Setup::new("restorebad").await;
    sqlx::query(
        "INSERT INTO message (title) SELECT md5(n::text) || md5((-n)::text) \
         FROM generate_series(1, 5000) n",
    )
    .execute(&setup.pool)
    .await
    .unwrap();
    let service = setup.service();
    let artifact = service.create().await.unwrap();
    sqlx::query("UPDATE message SET title = '现在' WHERE id < 10")
        .execute(&setup.pool)
        .await
        .unwrap();
    let before = contents(&setup.pool).await;

    let root = setup.sandbox.root();
    std::fs::write(root.join(OLD), "不是归档").unwrap();
    let error = service.restore(OLD).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "数据库备份校验失败（pg_restore --list）：pg_restore 退出码 1"
    );
    assert_eq!(contents(&setup.pool).await, before);

    // 目录完整、数据被截断：能列出，还原到一半失败。
    let bytes = std::fs::read(root.join(&artifact.name)).unwrap();
    std::fs::write(root.join(OLD), &bytes[..bytes.len() / 4 * 3]).unwrap();
    assert!(service.verify(OLD).await.unwrap().valid);
    let error = service.restore(OLD).await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("pg_restore 执行失败，退出码 "),
        "{error}"
    );
    assert_eq!(contents(&setup.pool).await, before);
}

/// 名称合法的符号链接、目录与管道都不当作备份；其他文件不受列出、清理与删除影响。
#[tokio::test(flavor = "multi_thread")]
async fn links_and_foreign_files_are_never_followed_or_removed() {
    let setup = Setup::new("links").await;
    let root = setup.sandbox.root();
    std::fs::create_dir(&root).unwrap();
    let outside = setup.sandbox.0.join("outside.dump");
    std::fs::write(&outside, "outside").unwrap();
    symlink(&outside, root.join(OLD)).unwrap();
    let directory = "postgresql_20250101_000000.dump";
    std::fs::create_dir(root.join(directory)).unwrap();
    let foreign = [
        "app.env",
        ".database-abcd1234.dump.partial",
        ".database-rs-0123456789abcdef.dump.partial.bak",
        "notes",
    ];
    for name in foreign {
        std::fs::write(root.join(name), "keep").unwrap();
    }
    let stale = ".database-rs-0123456789abcdef.dump.partial";
    std::fs::write(root.join(stale), "half").unwrap();
    let old = "moviepilot_v1.0.0_postgresql_20260102_030000.dump";
    std::fs::write(root.join(old), "old").unwrap();

    let policy_root = root.clone();
    let service = DatabaseBackupService::new(
        Arc::new(PostgresBackup::new(
            connection(setup.db.name()),
            server_major(setup.pool.clone()),
            Arc::new(setup.tools()),
        )),
        Arc::new(move || BackupPolicy::new(policy_root.clone(), 1, 1)),
        ServiceOptions::default(),
    );
    for name in [OLD, directory] {
        for result in [
            service.verify(name).await.map(|_| ()),
            service.delete(name).await,
            service.restore(name).await.map(|_| ()),
        ] {
            assert_eq!(result, Err(BackupError::NotFound(name.into())));
        }
    }
    for name in [
        "../outside.dump",
        "/etc/passwd",
        "..",
        "",
        "app.env",
        stale,
        "a\0b",
    ] {
        assert!(
            matches!(service.delete(name).await, Err(BackupError::Invalid(_))),
            "{name}"
        );
    }
    assert_eq!(service.list().await.unwrap().len(), 1, "只有普通文件");

    let created = service.create().await.unwrap();
    let names = setup.sandbox.names();
    let mut expected: Vec<&str> = foreign.to_vec();
    expected.extend([OLD, directory, &created.name]);
    expected.sort_unstable();
    assert_eq!(names, expected, "只清理过期备份与自己中断的临时文件");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
}

fn count_running(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| {
        text.split_whitespace()
            .filter(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                    !stat
                        .rsplit(") ")
                        .next()
                        .unwrap_or_default()
                        .starts_with('Z')
                })
            })
            .count()
    })
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..600 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("等待超时：{what}");
}

/// 同一时间只有一个备份（含另一个进程持有目录锁）；停机结束子进程、清掉临时文件，之后不再开始新的备份。
#[tokio::test(flavor = "multi_thread")]
async fn one_backup_at_a_time_and_stop_cleans_up() {
    let setup = Setup::new("stopping").await;
    let pids = setup.sandbox.0.join("pids");
    let body = format!("{WRITE}sleep 300 & echo $$ $! > {}; wait", pids.display());
    let service = Arc::new(setup.scripted(&body));
    let running = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.create().await }
    });
    eventually("替身启动", || count_running(&pids) == 2).await;
    assert_eq!(service.create().await, Err(BackupError::InProgress));
    // 命令行与服务是两个进程，靠目录锁互斥。
    assert_eq!(setup.service().create().await, Err(BackupError::InProgress));
    let names = setup.sandbox.names();
    assert!(
        names.len() == 1 && names[0].starts_with(".database-rs-"),
        "{names:?}"
    );
    let partial = setup.sandbox.root().join(&names[0]);
    assert_eq!(
        partial.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(service.list().await.unwrap().is_empty(), "临时文件不可见");
    assert_eq!(service.last_attempt(), None);

    setup.stop.stop();
    assert_eq!(running.await.unwrap(), Err(BackupError::Stopped));
    eventually("子进程结束", || count_running(&pids) == 0).await;
    assert_eq!(setup.sandbox.names(), Vec::<String>::new());
    assert_eq!(
        service.last_attempt().unwrap().result,
        Err(BackupError::Stopped)
    );
    assert_eq!(service.create().await, Err(BackupError::Stopped));
    assert_eq!(service.latest_valid().await, Ok(None));
}

/// 等待方中途被取消（请求断开、任务中止）时同样清理，锁也释放。
#[tokio::test(flavor = "multi_thread")]
async fn aborted_backup_releases_everything() {
    let setup = Setup::new("aborted").await;
    let pids = setup.sandbox.0.join("pids");
    let body = format!("{WRITE}sleep 300 & echo $$ $! > {}; wait", pids.display());
    let service = Arc::new(setup.scripted(&body));
    let running = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.create().await }
    });
    eventually("替身启动", || count_running(&pids) == 2).await;
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    eventually("子进程结束", || count_running(&pids) == 0).await;
    eventually("临时文件清理", || setup.sandbox.names().is_empty()).await;
    setup.service().create().await.expect("锁已释放");
}

/// 失败的备份不留文件，已有备份不动，也不因此触发保留清理。
#[tokio::test(flavor = "multi_thread")]
async fn failed_backups_leave_existing_files_alone() {
    let setup = Setup::new("failing").await;
    setup.service().create().await.unwrap();
    let before = setup.sandbox.names();
    for (body, expected) in [
        ("{WRITE}exit 3", "pg_dump 执行失败，退出码 3"),
        ("exit 0", "pg_dump 未生成有效的备份文件"),
        (
            "{WRITE}exit 0",
            "数据库备份校验失败（pg_restore --list）：pg_restore 退出码 1",
        ),
    ] {
        let service = setup.scripted(&body.replace("{WRITE}", WRITE));
        let error = service.create().await.unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_eq!(setup.sandbox.names(), before, "{body}");
        assert_eq!(service.last_attempt().unwrap().result, Err(error));
    }
    let service = setup.service_with("mp94_no_such_database", Arc::new(setup.tools()));
    let error = service.create().await.unwrap_err();
    assert_eq!(error.to_string(), "pg_dump 执行失败，退出码 1");
    assert_eq!(setup.sandbox.names(), before);
    let (checked, mismatched) = service.check_all().await.unwrap();
    assert!(checked.len() == 1 && checked[0].check.valid && mismatched.is_empty());
}

/// 自检用的汇总：逐个校验，最近一次可用的备份跳过损坏的新文件与其他类型。
#[tokio::test(flavor = "multi_thread")]
async fn latest_valid_skips_broken_backups() {
    let setup = Setup::new("latest").await;
    let service = setup.service();
    assert_eq!(service.latest_valid().await, Ok(None));
    let good = service.create().await.unwrap();
    let root = setup.sandbox.root();
    let broken = "moviepilot_v1.0.0_postgresql_29990101_000000.dump";
    std::fs::write(root.join(broken), "broken").unwrap();
    std::fs::write(root.join("sqlite_20240101_000000.db"), "x").unwrap();
    let latest = service.latest_valid().await.unwrap().unwrap();
    assert_eq!(latest.artifact.name, good.name);
    let (checked, mismatched) = service.check_all().await.unwrap();
    let summary: Vec<_> = checked
        .iter()
        .map(|item| (item.artifact.name.as_str(), item.check.valid))
        .collect();
    assert_eq!(summary, [(broken, false), (good.name.as_str(), true)]);
    assert_eq!(mismatched, ["sqlite_20240101_000000.db"]);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

impl<S: tracing::Subscriber> Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        struct Text<'a>(&'a mut String);
        impl Visit for Text<'_> {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = writeln!(self.0, "{}={value:?}", field.name());
            }
        }
        event.record(&mut Text(&mut self.0.lock().unwrap()));
    }
}

/// 口令只在子进程的 `PGPASSWORD` 里：命令行、日志、错误与调试输出都没有；继承来的连接变量不影响目标。
#[tokio::test(flavor = "multi_thread")]
async fn password_only_travels_through_the_environment() {
    let captured = Captured::default();
    let _ = tracing::subscriber::set_global_default(Registry::default().with(captured.clone()));
    let setup = Setup::new("password").await;
    let seen = setup.sandbox.0.join("seen");
    // 工具把口令写进错误输出，也不能原样进日志。
    let service = setup.scripted(&format!(
        "{{ tr '\\0' ' ' < /proc/$$/cmdline; echo; env | grep ^PG | sort; }} > {}; \
         echo \"FATAL: bad password $PGPASSWORD\" >&2; exit 1",
        seen.display()
    ));
    let error = service.create().await.unwrap_err();
    let seen = std::fs::read_to_string(&seen).unwrap();
    let (command, environment) = seen.split_once('\n').unwrap();
    assert!(command.contains("--no-password") && command.contains("--username"));
    assert!(!command.contains(PASSWORD), "{command}");
    assert!(environment.contains(&format!("PGPASSWORD={PASSWORD}")));
    let logs = captured.0.lock().unwrap().clone();
    assert!(logs.contains("FATAL: bad password ******"), "{logs}");
    for text in [
        logs,
        error.to_string(),
        format!("{error:?} {:?}", service.last_attempt()),
        format!("{:?}", connection("x")),
    ] {
        assert!(!text.contains(PASSWORD), "{text}");
    }
}
