//! `database_operation` 与 Python 版 `mp-db.py` 对拍，并验证只读与凭据保护由数据库会话保证。
//!
//! 需要 `MOVIEPILOT_TEST_PG_URL`，只用自建自删的一次性库。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::path::Path;

use mp_mcp::database::{DatabaseCall, run, sql};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use support::TestDb;

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp/database.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// Python 拒绝访问凭据表的说明。
const PYTHON_REFUSAL: &str = "Error: statements referencing systemconfig require --show-secrets";

/// 拒绝说明里列出的凭据表。
fn secret_tables(message: &str) -> Vec<&str> {
    message
        .strip_prefix("Error: statements that may reach credential tables (")
        .and_then(|rest| rest.strip_suffix(") require show_secrets=true and confirmation"))
        .unwrap_or_else(|| panic!("不是凭据表的拒绝说明：{message}"))
        .split(", ")
        .collect()
}

/// 普通表：媒体、订阅、整理与统计，不带 `show_secrets` 也能直接读写。
///
/// 新增数据表时，这里与 `database/sql.rs` 的名单必须选一边。
const OPEN_TABLES: [&str; 23] = [
    "_sqlx_migrations",
    "alembic_version",
    "channelauthorization",
    "downloadfiles",
    "downloadhistory",
    "downloadpending",
    "downloadtask",
    "mediaserveritem",
    "musicartistalias",
    "pluginidentity",
    "plugininstallation",
    "searchsession",
    "siteicon",
    "sitestatistic",
    "siteuserdata",
    "subscribe",
    "subscribeactivity",
    "subscribehistory",
    "transferaiqueue",
    "transferexecutionstep",
    "transferhistory",
    "transferpending",
    "transfersettlementreceipt",
];

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{sql}"));
}

async fn seeded(label: &str) -> (TestDb, PgPool) {
    let db = TestDb::create(label).await;
    let pool = db.pool().await;
    for statement in contract()["seeds"].as_array().unwrap() {
        execute(&pool, text(statement)).await;
    }
    (db, pool)
}

async fn call(pool: &PgPool, action: &str, arguments: Value) -> Value {
    let parsed = DatabaseCall::parse(action, arguments.as_object().unwrap()).unwrap();
    run(&pool.connect_options(), parsed).await
}

async fn query(pool: &PgPool, sql: &str) -> Value {
    call(pool, "query", json!({"sql": sql})).await
}

/// Python 在 `mp-db.py` 之外不会执行到的写法，这里额外拒绝；其余判断逐条一致。
#[test]
fn lexical_checks_match_python() {
    for case in contract()["lexical"].as_array().unwrap() {
        let normalized = sql::normalize(text(&case["sql"]));
        assert_eq!(normalized, text(&case["normalized"]), "{case}");
        assert_eq!(
            sql::append_limit(&normalized, Some(100)),
            text(&case["limited"])
        );
        let mut supported = Vec::new();
        for write in [false, true] {
            for show_secrets in [false, true] {
                supported.push(sql::check(&normalized, write, show_secrets).is_ok());
            }
        }
        assert_eq!(json!(supported), case["supported"], "{case}");
    }
}

#[tokio::test]
async fn results_match_python() {
    let (_db, pool) = seeded("mcp_db").await;
    for step in contract()["steps"].as_array().unwrap() {
        let (action, options) = step.as_object().unwrap().iter().next().unwrap();
        let options = match action.as_str() {
            "schema" => json!({"table_name": options["table"]}),
            _ => options.clone(),
        };
        let actual = call(&pool, action, options).await;
        let expected = &step["result"];
        if expected["success"] != false {
            assert_eq!(actual, *expected, "{step}");
            assert_eq!(actual.to_string(), expected.to_string(), "键的次序 {step}");
            continue;
        }
        assert_eq!(actual["error"], expected["error"], "{step}");
        let (actual, expected) = (text(&actual["message"]), text(&expected["message"]));
        // Python 版带有驱动的异常类名；读到内容之后的错误只给出错误码。
        let wanted = match expected.rsplit_once("(psycopg.") {
            _ if expected.starts_with("<调用栈>") => {
                "Error: table not found: missing".to_owned()
            }
            Some((_, error)) if error.contains("DivisionByZero") => {
                "Error: statement failed (SQLSTATE 22012)".to_owned()
            }
            Some((_, error)) if error.contains("UniqueViolation") => {
                "Error: statement failed (SQLSTATE 23505)".to_owned()
            }
            Some((_, error)) if error.contains("ActiveSqlTransaction") => {
                "Error: statement failed (SQLSTATE 25001)".to_owned()
            }
            Some((_, error)) => format!("Error: {}", error.split_once(") ").unwrap().1),
            // 有意差异：凭据表不止 `systemconfig`，说明里列出全部并写明要确认。
            None if expected == PYTHON_REFUSAL => {
                assert_eq!(secret_tables(actual)[0], "systemconfig");
                continue;
            }
            None => expected.to_owned(),
        };
        assert_eq!(actual, wanted, "{step}");
    }
}

/// 词法检查放行的写法，也由只读事务挡住。
#[tokio::test]
async fn queries_cannot_write() {
    let (_db, pool) = seeded("mcp_db_ro").await;
    execute(
        &pool,
        "CREATE FUNCTION change() RETURNS integer LANGUAGE sql AS 'DELETE FROM sample; SELECT 1'",
    )
    .await;
    for sql in [
        "SELECT * INTO stolen FROM sample",
        "SELECT change()",
        "SELECT nextval('sample_id_seq')",
        "SELECT setval('sample_id_seq', 99)",
        // 17 起可以写在 WITH 里，由只读事务挡住；更早的版本是语法错误。
        "WITH a AS (MERGE INTO sample s USING sample t ON false WHEN NOT MATCHED THEN INSERT (name) VALUES ('x') RETURNING 1) SELECT 1",
        "WITH a AS (MERGE INTO sample s USING sample t ON s.id = t.id WHEN MATCHED THEN UPDATE SET name = 'x' RETURNING 1) SELECT 1",
        "WITH a AS (MERGE INTO sample s USING sample t ON s.id = t.id WHEN MATCHED THEN DELETE RETURNING 1) SELECT 1",
        "SELECT set_config('transaction_read_only', 'off', false), change()",
        "SELECT set_config('default_transaction_read_only', 'off', false), change()",
        "SELECT lo_creat(-1)",
        "SELECT id FROM sample FOR UPDATE",
        "EXPLAIN ANALYZE SELECT change()",
    ] {
        let result = query(&pool, sql).await;
        assert_eq!(result["success"], false, "{sql} {result}");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sample")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
    let tables = call(&pool, "tables", json!({})).await;
    assert_eq!(tables, json!({"tables": ["sample", "systemconfig"]}));
}

/// 读服务器文件、控制服务器与执行文本语句的函数一律拒绝，换大小写或带引号也一样。
#[tokio::test]
async fn queries_cannot_reach_outside_the_database() {
    let (_db, pool) = seeded("mcp_db_deny").await;
    for sql in [
        "SELECT pg_read_file('/etc/hostname')",
        "SELECT PG_READ_BINARY_FILE('/etc/hostname')",
        "SELECT \"pg_read_file\"('/etc/hostname')",
        "SELECT U&\"pg_r\\0065ad_file\"('/etc/hostname')",
        "SELECT pg_ls_dir('/')",
        "SELECT lo_import('/etc/hostname')",
        "SELECT pg_terminate_backend(1)",
        "SELECT pg_reload_conf()",
        "SELECT query_to_xml('SELECT 1', true, false, '')",
        "SELECT * FROM ts_stat('SELECT 1')",
        "SELECT * FROM dblink('x', 'y') AS t(a int)",
    ] {
        let result = query(&pool, sql).await;
        let message = text(&result["message"]);
        assert!(
            message.contains("not allowed"),
            "应当在连接数据库之前拒绝：{sql} {result}"
        );
    }
}

/// 绕开语句文本访问凭据表：视图、转义的标识符、统计信息、附属存储、函数。
#[tokio::test]
async fn secrets_need_an_explicit_flag() {
    let (_db, pool) = seeded("mcp_db_secret").await;
    for statement in [
        "CREATE VIEW config_view AS SELECT * FROM systemconfig",
        "CREATE FUNCTION config_values() RETURNS SETOF text LANGUAGE sql STABLE AS 'SELECT value FROM systemconfig'",
        "INSERT INTO systemconfig (key, value) SELECT 'k' || n, 'secret-marker' FROM generate_series(1, 200) n",
        "INSERT INTO systemconfig (key, value) SELECT 'big', string_agg(md5(n::text), 'secret-marker') FROM generate_series(1, 2000) n",
        "ANALYZE",
    ] {
        execute(&pool, statement).await;
    }
    let toast: String = sqlx::query_scalar(
        "SELECT reltoastrelid::regclass::text FROM pg_class WHERE relname = 'systemconfig'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let hidden = [
        "SELECT * FROM config_view".to_owned(),
        "SELECT * FROM config_values()".to_owned(),
        "SELECT value::integer FROM config_view".to_owned(),
        "SELECT config_values()::integer".to_owned(),
        "SELECT * FROM pg_stats WHERE attname = 'value'".to_owned(),
        "SELECT * FROM pg_statistic".to_owned(),
        format!("SELECT * FROM {toast}"),
        "SELECT * FROM U&\"syst\\0065mconfig\"".to_owned(),
        "EXPLAIN ANALYZE SELECT * FROM config_view".to_owned(),
    ];
    for sql in &hidden {
        let result = query(&pool, sql).await;
        assert_eq!(result["success"], false, "{sql} {result}");
        assert!(!result.to_string().contains("secret-marker"), "{result}");
    }
    // 写入模式同样检查：过程代码不能确认，直接拒绝；经视图写入在提交前撤销。
    for sql in [
        "INSERT INTO sample (note) SELECT value FROM config_view",
        "UPDATE config_view SET value = 'x'",
        "INSERT INTO sample (note) SELECT value FROM U&\"syst\\0065mconfig\"",
        "DO $$ BEGIN EXECUTE 'DELETE FROM system' || 'config'; END $$",
        "CREATE FUNCTION f() RETURNS text LANGUAGE sql AS $$ SELECT value FROM systemconfig LIMIT 1 $$",
        "CREATE TABLE copied AS SELECT * FROM config_view",
    ] {
        let result = call(&pool, "write", json!({"sql": sql})).await;
        assert_eq!(result["success"], false, "{sql} {result}");
    }
    let changed: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM sample) + (SELECT count(*) FROM systemconfig WHERE value = 'x')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(changed, 2);
    // 普通查询不会被统计信息误伤；显式允许后可以读取。
    let result = query(&pool, "SELECT count(*) FROM sample WHERE name = '甲'").await;
    assert_eq!(result["rows"], json!([{"count": 1}]));
    let arguments = json!({"sql": "SELECT count(*) AS n FROM config_view", "show_secrets": true});
    let result = call(&pool, "query", arguments).await;
    assert_eq!(result["rows"], json!([{"n": 203}]));
}

/// 真实表结构，凭据表里带有可辨认的内容。
async fn real_schema(label: &str) -> (TestDb, PgPool) {
    let db = TestDb::create(label).await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    for statement in [
        "INSERT INTO site (name, domain, url, cookie, rss) SELECT 'n' || n, 'd' || n, 'u', 'secret-marker', 'secret-marker' \
         FROM generate_series(1, 200) n",
        "INSERT INTO \"user\" (name, hashed_password, otp_secret, notification_identity) \
         VALUES ('甲', 'secret-marker', 'secret-marker', 'i')",
        "INSERT INTO mcpapikey (key_id, user_id, owner, name, key_prefix, secret_digest, read_only, created_at) \
         SELECT 'k', id, 'i', 'n', 'secret-marker', 'secret-marker', true, 0 FROM \"user\"",
        "INSERT INTO outboxmessage (event_key, topic, payload_version, payload, status, attempt, next_retry_at, created_at) \
         VALUES ('k', 'download.added', 1, '{\"a\": \"secret-marker\"}', 'pending', 0, 'x', 'x')",
        "INSERT INTO plugindata (plugin_id, key, value) VALUES ('p', 'k', '\"secret-marker\"')",
        "INSERT INTO message (title, note) VALUES ('t', '\"secret-marker\"')",
        "INSERT INTO subscribe (name, state) VALUES ('甲', 'R')",
        "ANALYZE",
    ] {
        execute(&pool, statement).await;
    }
    (db, pool)
}

fn refused(result: &Value, context: &str) {
    assert_eq!(result["success"], false, "{context} {result}");
    assert!(!result.to_string().contains("secret-marker"), "{context}");
}

/// 全部数据表都归入一边：凭据表读写都要显式允许，其余可以直接查询；查看结构不受限制，也不带出内容。
#[tokio::test]
async fn every_table_is_open_or_gated() {
    let (_db, pool) = real_schema("mcp_db_tables").await;
    let result = query(&pool, "SELECT * FROM site").await;
    let secret = secret_tables(text(&result["message"]));
    let listed = call(&pool, "tables", json!({})).await;
    let listed: BTreeSet<&str> = listed["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .collect();
    let known: BTreeSet<&str> = secret.iter().chain(&OPEN_TABLES).copied().collect();
    assert_eq!(
        known.len(),
        secret.len() + OPEN_TABLES.len(),
        "有表两边都在"
    );
    assert_eq!(listed, known);
    for table in &secret {
        for (action, sql) in [
            ("query", format!("SELECT * FROM \"{table}\"")),
            ("query", format!("SELECT count(*) FROM public.\"{table}\"")),
            ("write", format!("DELETE FROM \"{table}\"")),
            ("write", format!("DROP TABLE \"{table}\" CASCADE")),
        ] {
            let result = call(&pool, action, json!({"sql": sql})).await;
            refused(&result, &sql);
            assert_eq!(secret_tables(text(&result["message"])), secret, "{sql}");
        }
        let sql = format!("SELECT count(*) AS n FROM \"{table}\"");
        let result = call(&pool, "query", json!({"sql": sql, "show_secrets": true})).await;
        assert!(result["rows"][0]["n"].is_i64(), "{result}");
    }
    for table in &OPEN_TABLES {
        let sql = format!("SELECT * FROM \"{table}\"");
        let result = query(&pool, &sql).await;
        assert!(result["rows"].is_array(), "{table} {result}");
        let sql = format!("DELETE FROM \"{table}\"");
        let result = call(&pool, "write", json!({"sql": sql})).await;
        assert!(result["row_count"].is_i64(), "{table} {result}");
    }
    for table in &known {
        let result = call(&pool, "schema", json!({"table_name": table})).await;
        assert!(result["columns"].is_array(), "{table}");
        assert!(!result.to_string().contains("secret-marker"), "{table}");
    }
    // Skill 与接入说明里的名单与实际一致。
    let names: Vec<String> = secret.iter().map(|table| format!("`{table}`")).collect();
    let skill = include_str!("../resources/skills/database-operation/SKILL.md").replace('\n', " ");
    assert!(skill.contains(&names.join(", ")));
    assert!(include_str!("../resources/docs/mcp-api.md").contains(&names.join("、")));
}

/// `site`、`user`、`message` 也是列名、别名或关键字，只出现这个词不算查询凭据表。
#[tokio::test]
async fn common_words_are_not_mistaken_for_tables() {
    let (_db, pool) = real_schema("mcp_db_words").await;
    for sql in [
        "SELECT user IS NOT NULL AS message",
        "SELECT count(*) AS site FROM subscribe",
        "SELECT torrent_site AS site FROM downloadhistory AS message",
        "SELECT name FROM subscribe WHERE 'site' IS DISTINCT FROM user",
    ] {
        let result = query(&pool, sql).await;
        assert!(result["rows"].is_array(), "{sql} {result}");
    }
}

/// 换一种写法或经过别的对象访问：以事务实际锁过的表为准。
#[tokio::test]
async fn gated_tables_cannot_be_reached_indirectly() {
    let (_db, pool) = real_schema("mcp_db_indirect").await;
    for statement in [
        "CREATE VIEW site_view AS SELECT name, cookie FROM site",
        "CREATE VIEW nested_view AS SELECT cookie FROM site_view",
        "CREATE MATERIALIZED VIEW site_copy AS SELECT cookie FROM nested_view",
        "CREATE FUNCTION first_cookie() RETURNS text LANGUAGE sql STABLE AS 'SELECT cookie FROM site LIMIT 1'",
        "CREATE SEQUENCE probe",
    ] {
        execute(&pool, statement).await;
    }
    for sql in [
        "SELECT cookie FROM SITE",
        "SELECT cookie FROM public . \"site\"",
        "SELECT cookie FROM U&\"\\0073ite\"",
        "WITH a AS (SELECT * FROM site) SELECT cookie FROM a",
        "SELECT name FROM subscribe WHERE EXISTS (SELECT 1 FROM site WHERE cookie LIKE 's%')",
        "SELECT * FROM site_view",
        "SELECT * FROM nested_view",
        "SELECT * FROM site_copy",
        "SELECT first_cookie()",
        "SELECT first_cookie()::integer",
        "SELECT most_common_vals FROM pg_stats WHERE tablename = 'site'",
        "EXPLAIN ANALYZE SELECT * FROM nested_view",
    ] {
        refused(&query(&pool, sql).await, sql);
    }
    for sql in [
        "INSERT INTO subscribe (name, state) SELECT cookie, 'R' FROM site",
        "UPDATE site_view SET cookie = 'x'",
        "ALTER TABLE site RENAME TO renamed",
        "CREATE TABLE copied AS SELECT * FROM site_copy",
        "CREATE VIEW another AS SELECT * FROM \"user\"",
        "SELECT cookie FROM site FOR KEY SHARE",
        // 序列不随事务撤销，要在执行之前拒绝。
        "SELECT setval('probe', (SELECT ascii(cookie) FROM site LIMIT 1))",
    ] {
        refused(&call(&pool, "write", json!({"sql": sql})).await, sql);
    }
    let unchanged: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT last_value FROM probe), (SELECT count(*) FROM subscribe), \
         (SELECT count(*) FROM site WHERE cookie = 'secret-marker')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(unchanged, (1, 1, 200));
}

/// `COPY` 读写的是数据库服务器上的文件，事务撤销不了，执行之前就拒绝。
#[test]
fn server_side_copy_is_never_allowed() {
    for sql in [
        "COPY site TO '/tmp/x'",
        "copy (SELECT 1) TO PROGRAM 'true'",
        "/* 注 */ COPY sample FROM '/tmp/x'",
    ] {
        for show_secrets in [false, true] {
            let refused = sql::check(sql, true, show_secrets).unwrap_err();
            assert_eq!(refused, "COPY is not allowed", "{sql}");
        }
    }
    assert!(sql::check("UPDATE sample SET copy = 1", true, false).is_ok());
}

/// 按范围分区之后，直接查询分区与分区的附属存储同样要显式允许。
#[tokio::test]
async fn partitions_of_gated_tables_are_gated() {
    let db = TestDb::create("mcp_db_parts").await;
    let pool = db.pool().await;
    for statement in [
        "CREATE TABLE message (id integer, text text) PARTITION BY RANGE (id)",
        "CREATE TABLE recent PARTITION OF message FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (id)",
        "CREATE TABLE today PARTITION OF recent FOR VALUES FROM (0) TO (10)",
        "INSERT INTO message SELECT 1, string_agg(md5(n::text), 'secret-marker') FROM generate_series(1, 2000) n",
        "CREATE TABLE sample (id integer)",
    ] {
        execute(&pool, statement).await;
    }
    let toast: String = sqlx::query_scalar(
        "SELECT reltoastrelid::regclass::text FROM pg_class WHERE relname = 'today'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for table in ["message", "recent", "today", &toast] {
        let sql = format!("SELECT * FROM {table}");
        refused(&query(&pool, &sql).await, &sql);
    }
    let result = query(&pool, "SELECT * FROM sample").await;
    assert_eq!(result["rows"], json!([]));
}

/// 写入时外键检查会锁住被引用的表。现有的外键没有从普通表指向凭据表的，写普通表不受影响（`every_table_is_open_or_gated`
/// 逐张写过）；以后若有普通表引用凭据表，写入会被拒绝并撤销，带上 `show_secrets` 才能执行，不会放宽判断。
#[tokio::test]
async fn foreign_keys_count_as_access() {
    let (_db, pool) = real_schema("mcp_db_fk").await;
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT conrelid::regclass || ' → ' || confrelid::regclass FROM pg_constraint WHERE contype = 'f' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected = [
        "downloadtask → downloadhistory",
        "mcpapikey → \"user\"",
        "passkey → \"user\"",
        "transferexecutionstep → transferpending",
        "userconfig → \"user\"",
        "webpushsubscription → \"user\"",
        "widgetregistration → \"user\"",
    ];
    assert_eq!(keys, expected);
    execute(
        &pool,
        "ALTER TABLE subscribe ADD CONSTRAINT owner FOREIGN KEY (username) REFERENCES \"user\" (name)",
    )
    .await;
    // 外键列没有变化时不检查。
    let sql = "UPDATE subscribe SET state = 'S'";
    let result = call(&pool, "write", json!({"sql": sql})).await;
    assert_eq!(result["row_count"], 1);
    let sql = "UPDATE subscribe SET username = '甲'";
    refused(&call(&pool, "write", json!({"sql": sql})).await, sql);
    let owner = "SELECT username AS name FROM subscribe";
    assert_eq!(query(&pool, owner).await["rows"], json!([{"name": null}]));
    let arguments = json!({"sql": sql, "show_secrets": true});
    let result = call(&pool, "write", arguments).await;
    assert_eq!(result["row_count"], 1);
}

#[tokio::test]
async fn results_and_files_are_bounded() {
    let (_db, pool) = seeded("mcp_db_limit").await;
    let result = query(
        &pool,
        "WITH a AS (SELECT repeat('x', 100000) AS t FROM generate_series(1, 100)) SELECT t FROM a",
    )
    .await;
    assert_eq!(result["message"], "Error: result is too large");
    let file = std::env::temp_dir().join(format!("mp95-{}.sql", std::process::id()));
    std::fs::write(&file, "SELECT 1 AS a;\n").unwrap();
    let path = file.display().to_string();
    let result = call(&pool, "query", json!({"file": path})).await;
    std::fs::remove_file(&file).unwrap();
    assert_eq!(result["rows"], json!([{"a": 1}]));
    for path in [path.as_str(), "/dev/zero", "/"] {
        let result = call(&pool, "query", json!({"file": path})).await;
        assert_eq!(result["message"], "Error: cannot read SQL file", "{path}");
    }
}
