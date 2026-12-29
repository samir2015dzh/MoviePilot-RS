//! 数据库接管的各情形，在临时库上验证（需要 `MOVIEPILOT_TEST_PG_URL`，见 `support`）。

mod support;

use std::sync::atomic::{AtomicU64, Ordering};

use mp_config::{Environment, Settings};
use mp_db::{
    BASELINE_SQL, DbError, LOOKUP_INDEXES_SQL, MIGRATOR, Takeover, baseline_revision,
    prepare_database,
};
use sqlx::{AssertSqlSafe, ConnectOptions, Executor, PgConnection};
use support::{TestDb, schema_fingerprint};

/// Python 版迁移链上较早的 revision（一次性实例上的老库模板就停在这里）。
const OLD_REVISION: &str = "c3e8b5a1d942";

async fn exec(conn: &mut PgConnection, sql: &str) {
    conn.execute(AssertSqlSafe(sql.to_owned()))
        .await
        .unwrap_or_else(|e| panic!("执行失败：{e}\n{sql}"));
}

/// 回放基线之后的迁移，得到 Rust 版期望的完整结构。
async fn replay_additions(db: &TestDb) {
    let mut conn = db.connect().await;
    for migration in MIGRATOR.iter().skip(1) {
        conn.execute(AssertSqlSafe(migration.sql.as_str().to_owned()))
            .await
            .unwrap();
    }
    exec(&mut conn, LOOKUP_INDEXES_SQL).await;
}

/// 直接回放结构基线（相当于 Python 版建好的库，但 `alembic_version` 为空）。
async fn replay_baseline(db: &TestDb) {
    let mut conn = db.connect().await;
    conn.execute(sqlx::raw_sql(BASELINE_SQL)).await.unwrap();
}

/// 模拟 Python 版位于某个 revision 的库：基线结构加一条 `alembic_version` 和一条业务数据。
async fn python_database(label: &str, revision: &str) -> TestDb {
    let db = TestDb::create(label).await;
    replay_baseline(&db).await;
    let mut conn = db.connect().await;
    exec(
        &mut conn,
        &format!("INSERT INTO public.alembic_version VALUES ('{revision}')"),
    )
    .await;
    exec(
        &mut conn,
        r#"INSERT INTO public.systemconfig (key, value) VALUES ('UserSetting', '{"a": 1}')"#,
    )
    .await;
    db
}

async fn reference_fingerprint() -> Vec<String> {
    let reference = TestDb::create("reference").await;
    replay_baseline(&reference).await;
    replay_additions(&reference).await;
    schema_fingerprint(&mut reference.connect().await).await
}

async fn alembic(conn: &mut PgConnection) -> Vec<String> {
    sqlx::query_scalar("SELECT version_num FROM public.alembic_version ORDER BY 1")
        .fetch_all(conn)
        .await
        .unwrap()
}

async fn column_exists(conn: &mut PgConnection, table: &str, column: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2)",
    )
    .bind(table)
    .bind(column)
    .fetch_one(conn)
    .await
    .unwrap()
}

async fn table_exists(conn: &mut PgConnection, name: &str) -> bool {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(name)
        .fetch_one(conn)
        .await
        .unwrap()
}

/// `_sqlx_migrations` 的版本、描述、成功标记、校验和与耗时。
async fn sqlx_migrations(conn: &mut PgConnection) -> Vec<(i64, String, bool, Vec<u8>, i64)> {
    sqlx::query_as(
        "SELECT version, description, success, checksum, execution_time \
         FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(conn)
    .await
    .unwrap()
}

async fn systemconfig(conn: &mut PgConnection) -> Vec<(i32, String, String)> {
    sqlx::query_as("SELECT id, key, value::text FROM public.systemconfig ORDER BY id")
        .fetch_all(conn)
        .await
        .unwrap()
}

/// 版本、描述与是否由 sqlx 真正执行（只登记的耗时为 -1）。
fn versions(applied: &[(i64, String, bool, Vec<u8>, i64)]) -> Vec<(i64, &str, bool)> {
    applied
        .iter()
        .map(|(version, name, success, _, time)| {
            assert!(*success);
            (*version, name.as_str(), *time >= 0)
        })
        .collect()
}

fn baseline_checksum() -> Vec<u8> {
    MIGRATOR.iter().next().unwrap().checksum.to_vec()
}

#[tokio::test]
async fn fresh_install_applies_baseline_and_marks_alembic_head() {
    let expected = reference_fingerprint().await;
    let db = TestDb::create("fresh").await;
    let pool = db.pool().await;

    assert_eq!(
        prepare_database(&pool).await.unwrap(),
        Takeover::FreshInstall
    );

    let mut conn = db.connect().await;
    assert_eq!(schema_fingerprint(&mut conn).await, expected);
    assert_eq!(alembic(&mut conn).await, [baseline_revision()]);
    let applied = sqlx_migrations(&mut conn).await;
    assert_eq!(
        versions(&applied),
        [(1, "baseline", true), (2, "rust additions", true)]
    );
    assert_eq!(applied[0].3, baseline_checksum());

    // 初始数据：4 行 systemconfig，id 1–4，序列停在 4。
    let rows = systemconfig(&mut conn).await;
    let keys: Vec<(i32, &str)> = rows
        .iter()
        .map(|(id, key, _)| (*id, key.as_str()))
        .collect();
    assert_eq!(
        keys,
        [
            (1, "Storages"),
            (2, "NotificationSwitchs"),
            (3, "TorrentsPriority"),
            (4, "NotificationTemplates")
        ]
    );
    assert_eq!(
        rows[0].2,
        r#"[{"type": "local", "name": "\u672c\u5730", "config": {}}]"#
    );
    let next: i32 = sqlx::query_scalar("SELECT nextval('public.systemconfig_id_seq')::int")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(next, 5);

    // 再次启动不做改动。
    assert_eq!(
        prepare_database(&pool).await.unwrap(),
        Takeover::AlreadyManaged
    );
    assert_eq!(sqlx_migrations(&mut conn).await, applied);
    assert_eq!(systemconfig(&mut conn).await, rows);
    pool.close().await;
}

#[tokio::test]
async fn fresh_install_accepts_lone_empty_alembic_table() {
    let db = TestDb::create("emptyalembic").await;
    exec(
        &mut db.connect().await,
        "CREATE TABLE public.alembic_version (version_num character varying(32) NOT NULL)",
    )
    .await;
    let pool = db.pool().await;
    assert_eq!(
        prepare_database(&pool).await.unwrap(),
        Takeover::FreshInstall
    );
    let mut conn = db.connect().await;
    assert_eq!(alembic(&mut conn).await, [baseline_revision()]);
    assert_eq!(
        schema_fingerprint(&mut conn).await,
        reference_fingerprint().await
    );
    pool.close().await;
}

#[tokio::test]
async fn python_database_at_baseline_is_adopted_with_additions_only() {
    let expected = reference_fingerprint().await;
    let db = python_database("adopt", baseline_revision()).await;
    let mut conn = db.connect().await;
    let official = schema_fingerprint(&mut conn).await;
    let rows_before = systemconfig(&mut conn).await;
    let pool = db.pool().await;

    assert_eq!(prepare_database(&pool).await.unwrap(), Takeover::Adopted);

    assert_eq!(schema_fingerprint(&mut conn).await, expected);
    // 官方版的结构一项不少、一项不改，退回去仍能使用。
    assert!(official.iter().all(|entry| expected.contains(entry)));
    for (table, column) in [
        ("transferaiqueue", "history_id"),
        ("mcpapikey", "operations"),
    ] {
        assert!(
            column_exists(&mut conn, table, column).await,
            "{table}.{column}"
        );
    }
    // alembic_version 保留为基线 revision，Python 版仍认为库在 head；业务数据不动，不写初始数据。
    assert_eq!(alembic(&mut conn).await, [baseline_revision()]);
    assert_eq!(systemconfig(&mut conn).await, rows_before);
    let applied = sqlx_migrations(&mut conn).await;
    assert_eq!(
        versions(&applied),
        [(1, "baseline", false), (2, "rust additions", true)]
    );
    assert_eq!(applied[0].3, baseline_checksum());

    assert_eq!(
        prepare_database(&pool).await.unwrap(),
        Takeover::AlreadyManaged
    );
    assert_eq!(sqlx_migrations(&mut conn).await, applied);
    pool.close().await;
}

/// 换回旧镜像：更新的版本留下的迁移记录不能让程序起不来，记录原样保留；索引被删掉时补建。
#[tokio::test]
async fn newer_migrations_do_not_block_startup() {
    let db = TestDb::create("newer").await;
    let pool = db.pool().await;
    prepare_database(&pool).await.unwrap();
    let mut conn = db.connect().await;
    let expected = schema_fingerprint(&mut conn).await;
    exec(
        &mut conn,
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (9999, 'from a newer version', true, '\\x00', 1); \
         DROP INDEX ix_mprs_transferhistory_dest, ix_mprs_message_source",
    )
    .await;
    let applied = sqlx_migrations(&mut conn).await;

    assert_eq!(
        prepare_database(&pool).await.unwrap(),
        Takeover::AlreadyManaged
    );
    assert_eq!(sqlx_migrations(&mut conn).await, applied);
    assert_eq!(schema_fingerprint(&mut conn).await, expected);
    pool.close().await;
}

/// 我方精简版 Python 的库已有这张表和这一列：0002 不能因此失败。
#[tokio::test]
async fn additions_tolerate_existing_objects() {
    let db = python_database("additions", baseline_revision()).await;
    replay_additions(&db).await;
    let mut conn = db.connect().await;
    exec(&mut conn, "INSERT INTO public.transferaiqueue (history_id, status, origin, attempts, created_at, updated_at) VALUES (7, 'pending', 'auto', 0, '', '')").await;
    let pool = db.pool().await;
    assert_eq!(prepare_database(&pool).await.unwrap(), Takeover::Adopted);
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM public.transferaiqueue")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(kept, 1);
    pool.close().await;
}

/// 拒绝启动时库保持原样：没有 `_sqlx_migrations`，`alembic_version` 不变。
async fn assert_refused_untouched(db: &TestDb, alembic_before: &[String]) {
    let mut conn = db.connect().await;
    assert!(!table_exists(&mut conn, "_sqlx_migrations").await);
    if alembic_before.is_empty() {
        assert!(!table_exists(&mut conn, "public.alembic_version").await);
    } else {
        assert_eq!(alembic(&mut conn).await, alembic_before);
    }
}

#[tokio::test]
async fn older_revision_is_refused() {
    let db = python_database("old", OLD_REVISION).await;
    let pool = db.pool().await;
    let err = prepare_database(&pool).await.unwrap_err();
    match &err {
        DbError::UnsupportedRevision { found, baseline } => {
            assert_eq!(found, OLD_REVISION);
            assert_eq!(*baseline, baseline_revision());
        }
        other => panic!("意外的错误：{other}"),
    }
    let message = err.to_string();
    assert!(message.contains("Python 版"), "{message}");
    assert!(
        message.contains(&format!("升级到 revision {}", baseline_revision())),
        "{message}"
    );
    pool.close().await;
    assert_refused_untouched(&db, &[OLD_REVISION.to_owned()]).await;
}

#[tokio::test]
async fn newer_revision_is_refused() {
    let db = python_database("newer", "ffffffffffff").await;
    let pool = db.pool().await;
    assert!(matches!(
        prepare_database(&pool).await,
        Err(DbError::UnsupportedRevision { .. })
    ));
    pool.close().await;
    assert_refused_untouched(&db, &["ffffffffffff".to_owned()]).await;
}

#[tokio::test]
async fn multiple_revisions_are_refused() {
    let db = python_database("multi", baseline_revision()).await;
    exec(
        &mut db.connect().await,
        &format!("INSERT INTO public.alembic_version VALUES ('{OLD_REVISION}')"),
    )
    .await;
    let pool = db.pool().await;
    assert!(matches!(
        prepare_database(&pool).await,
        Err(DbError::MultipleRevisions { .. })
    ));
    pool.close().await;
    let mut expected = vec![baseline_revision().to_owned(), OLD_REVISION.to_owned()];
    expected.sort();
    assert_refused_untouched(&db, &expected).await;
}

#[tokio::test]
async fn tables_without_alembic_version_are_refused() {
    let db = TestDb::create("unversioned").await;
    exec(
        &mut db.connect().await,
        "CREATE TABLE public.legacy (id integer)",
    )
    .await;
    let pool = db.pool().await;
    match prepare_database(&pool).await {
        Err(DbError::Unversioned { tables, .. }) => assert_eq!(tables, ["legacy"]),
        other => panic!("意外的结果：{other:?}"),
    }
    pool.close().await;
    assert_refused_untouched(&db, &[]).await;

    // 回放了基线但没有版本记录，同样拒绝。
    let db = TestDb::create("noversion").await;
    replay_baseline(&db).await;
    let pool = db.pool().await;
    assert!(matches!(
        prepare_database(&pool).await,
        Err(DbError::Unversioned { .. })
    ));
    pool.close().await;
    let mut conn = db.connect().await;
    assert!(!table_exists(&mut conn, "_sqlx_migrations").await);
    assert!(alembic(&mut conn).await.is_empty());
}

#[tokio::test]
async fn managed_database_requires_baseline_alembic_revision() {
    let db = TestDb::create("guard").await;
    let pool = db.pool().await;
    prepare_database(&pool).await.unwrap();

    let mut conn = db.connect().await;
    exec(
        &mut conn,
        &format!("UPDATE public.alembic_version SET version_num = '{OLD_REVISION}'"),
    )
    .await;
    match prepare_database(&pool).await {
        Err(DbError::GuardMismatch { found, .. }) => assert_eq!(found, [OLD_REVISION]),
        other => panic!("意外的结果：{other:?}"),
    }

    exec(&mut conn, "DELETE FROM public.alembic_version").await;
    match prepare_database(&pool).await {
        Err(DbError::GuardMismatch { found, .. }) => assert!(found.is_empty()),
        other => panic!("意外的结果：{other:?}"),
    }
    pool.close().await;
}

#[tokio::test]
async fn failed_fresh_install_rolls_back_completely() {
    let db = TestDb::create("rollback").await;
    // 视图不算业务表，所以按全新安装处理；基线建到 systemconfig 时撞名失败。
    exec(
        &mut db.connect().await,
        "CREATE VIEW public.systemconfig AS SELECT 1 AS x",
    )
    .await;
    let pool = db.pool().await;
    assert!(matches!(
        prepare_database(&pool).await,
        Err(DbError::Sql(_) | DbError::Migrate(_))
    ));
    pool.close().await;

    let mut conn = db.connect().await;
    let relations: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class WHERE relnamespace = 'public'::regnamespace ORDER BY 1",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(relations, ["systemconfig"]);
    assert!(!table_exists(&mut conn, "_sqlx_migrations").await);
}

#[tokio::test]
async fn concurrent_startups_install_once() {
    let db = TestDb::create("concurrent").await;
    let mut pools = Vec::new();
    for _ in 0..4 {
        pools.push(db.pool().await);
    }
    let tasks: Vec<_> = pools
        .iter()
        .cloned()
        .map(|pool| tokio::spawn(async move { prepare_database(&pool).await }))
        .collect();
    let mut outcomes = Vec::new();
    for task in tasks {
        outcomes.push(task.await.unwrap().unwrap());
    }
    let fresh = outcomes
        .iter()
        .filter(|o| **o == Takeover::FreshInstall)
        .count();
    assert_eq!(fresh, 1, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .all(|o| matches!(o, Takeover::FreshInstall | Takeover::AlreadyManaged))
    );

    let mut conn = db.connect().await;
    assert_eq!(sqlx_migrations(&mut conn).await.len(), 2);
    assert_eq!(alembic(&mut conn).await, [baseline_revision()]);
    assert_eq!(systemconfig(&mut conn).await.len(), 4);
    for pool in pools {
        pool.close().await;
    }
}

/// 用部署配置（`DB_POSTGRESQL_*`）连接测试库并接管，走与二进制相同的路径。
#[tokio::test]
async fn connect_from_settings_and_prepare() {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let db = TestDb::create("settings").await;
    let options = db.options();
    let url = options.to_url_lossy();
    let password = url.password().map(percent_decode).unwrap_or_default();
    let config_dir = std::env::temp_dir().join(format!(
        "mp-db-takeover-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let host = options.get_socket().map_or_else(
        || options.get_host().to_owned(),
        |s| s.display().to_string(),
    );
    let vars = vec![
        ("CONFIG_DIR".to_owned(), config_dir.display().to_string()),
        ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ("DB_POSTGRESQL_HOST".to_owned(), host),
        (
            "DB_POSTGRESQL_PORT".to_owned(),
            options.get_port().to_string(),
        ),
        ("DB_POSTGRESQL_DATABASE".to_owned(), db.name().to_owned()),
        (
            "DB_POSTGRESQL_USERNAME".to_owned(),
            options.get_username().to_owned(),
        ),
        ("DB_POSTGRESQL_PASSWORD".to_owned(), password),
    ];
    let settings = Settings::load_with(Environment::new(vars), Vec::new()).unwrap();
    let pool = mp_db::connect(&settings).await.unwrap();
    assert_eq!(
        prepare_database(&pool).await.unwrap(),
        Takeover::FreshInstall
    );
    pool.close().await;
    let _ = std::fs::remove_dir_all(config_dir);
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// 真实的老库：以 `MOVIEPILOT_TEST_PG_LEGACY_TEMPLATE` 指定的模板库（停在旧 revision 的
/// Python 版库）复制出临时库，确认拒绝启动且不改动。需要现成的模板，默认不跑：
/// `cargo test -p mp-db -- --ignored`。
#[tokio::test]
#[ignore = "需要 MOVIEPILOT_TEST_PG_LEGACY_TEMPLATE 指定的老库模板"]
async fn legacy_template_database_is_refused() {
    let template = std::env::var("MOVIEPILOT_TEST_PG_LEGACY_TEMPLATE")
        .expect("请设置 MOVIEPILOT_TEST_PG_LEGACY_TEMPLATE（停在旧 revision 的 Python 版库）");
    let db = TestDb::from_template("legacy", &template).await;
    let before = alembic(&mut db.connect().await).await;
    let fingerprint_before = schema_fingerprint(&mut db.connect().await).await;
    let pool = db.pool().await;
    let err = prepare_database(&pool).await.unwrap_err();
    assert!(
        matches!(&err, DbError::UnsupportedRevision { found, .. } if before == [found.clone()]),
        "{err}"
    );
    eprintln!("老库拒绝启动：{err}");
    pool.close().await;
    assert_refused_untouched(&db, &before).await;
    assert_eq!(
        schema_fingerprint(&mut db.connect().await).await,
        fingerprint_before
    );
}
