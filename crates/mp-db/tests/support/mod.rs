//! 测试用 PostgreSQL 临时库（做法同 Python 仓 `app/testing/database.py`）。
//!
//! 管理连接串取环境变量 `MOVIEPILOT_TEST_PG_URL`（可建库的账号，只连一次性实例）。未设置时
//! 测试直接失败，不静默跳过。库名由前缀、进程号、标签和随机后缀组成，前缀取
//! `MOVIEPILOT_TEST_PG_PREFIX`（默认 `mprstest`），测试结束时强制断开并删除。

#![allow(dead_code)]

use std::hash::{BuildHasher, RandomState};
use std::str::FromStr;

use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection};

const URL_ENV: &str = "MOVIEPILOT_TEST_PG_URL";
const PREFIX_ENV: &str = "MOVIEPILOT_TEST_PG_PREFIX";
const DEFAULT_PREFIX: &str = "mprstest";
/// PostgreSQL 标识符上限 63 字节，前缀过长会被截断成另一个库名。
const MAX_PREFIX_LEN: usize = 24;

pub fn admin_options() -> PgConnectOptions {
    let raw = std::env::var(URL_ENV).unwrap_or_default();
    let raw = raw.trim();
    assert!(
        !raw.is_empty(),
        "数据库测试需要 PostgreSQL：请设置环境变量 {URL_ENV}，\
         例如 postgresql://postgres@127.0.0.1:5432/postgres（账号需有 CREATEDB 权限，只连一次性实例）"
    );
    PgConnectOptions::from_str(raw).unwrap_or_else(|e| panic!("{URL_ENV} 无法解析：{e}"))
}

fn prefix() -> String {
    let prefix = std::env::var(PREFIX_ENV)
        .ok()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| DEFAULT_PREFIX.to_owned());
    let valid = prefix.len() <= MAX_PREFIX_LEN
        && prefix.starts_with(|c: char| c.is_ascii_lowercase())
        && prefix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    assert!(
        valid,
        "{PREFIX_ENV} 只能包含小写字母、数字和下划线，以字母开头且不超过 {MAX_PREFIX_LEN} 个字符"
    );
    prefix
}

async fn admin_execute(sql: String) {
    let mut conn = PgConnection::connect_with(&admin_options())
        .await
        .unwrap_or_else(|e| panic!("无法连接测试 PostgreSQL（{URL_ENV}）：{e}"));
    conn.execute(AssertSqlSafe(sql))
        .await
        .unwrap_or_else(|e| panic!("测试 PostgreSQL 管理操作失败：{e}"));
    let _ = conn.close().await;
}

/// 一个临时库，离开作用域时删除。
pub struct TestDb {
    name: String,
}

impl TestDb {
    /// 新建空库。
    pub async fn create(label: &str) -> Self {
        Self::create_from(label, None).await
    }

    /// 以已有库为模板新建（模板只读复制，不修改）。
    pub async fn from_template(label: &str, template: &str) -> Self {
        Self::create_from(label, Some(template)).await
    }

    async fn create_from(label: &str, template: Option<&str>) -> Self {
        let tag: String = label
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .take(10)
            .collect();
        let suffix = RandomState::new().hash_one(label) & 0xffff_ffff;
        let name = format!("{}_{}_{tag}_{suffix:08x}", prefix(), std::process::id());
        let template = template
            .map(|t| format!(r#" TEMPLATE "{}""#, t.replace('"', "\"\"")))
            .unwrap_or_default();
        admin_execute(format!(r#"CREATE DATABASE "{name}"{template}"#)).await;
        Self { name }
    }

    /// 库名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 指向本库的连接选项。
    pub fn options(&self) -> PgConnectOptions {
        admin_options().database(&self.name)
    }

    /// 指向本库的小连接池。
    pub async fn pool(&self) -> PgPool {
        PgPoolOptions::new()
            .max_connections(2)
            .connect_with(self.options())
            .await
            .expect("连接测试库失败")
    }

    /// 指向本库的单条连接。
    pub async fn connect(&self) -> PgConnection {
        PgConnection::connect_with(&self.options())
            .await
            .expect("连接测试库失败")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // Drop 里不能等异步操作：在新线程的独立运行时里删库，测试失败时同样执行。
        let sql = format!(r#"DROP DATABASE IF EXISTS "{}" WITH (FORCE)"#, self.name);
        let result = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("创建删库运行时失败")
                .block_on(admin_execute(sql));
        })
        .join();
        assert!(
            result.is_ok() || std::thread::panicking(),
            "删除测试库 {} 失败",
            self.name
        );
    }
}

/// public schema 的结构指纹：列、约束、索引、序列、其他对象，按文本排序。
///
/// 不含 sqlx 的 `_sqlx_migrations` 表及其主键。用于比较两个库的结构是否一致。
pub async fn schema_fingerprint(conn: &mut PgConnection) -> Vec<String> {
    const QUERIES: &[&str] = &[
        // 列：位置、类型、非空、默认值、IDENTITY、生成列
        "SELECT format('column %s.%s #%s %s notnull=%s default=%s identity=%s generated=%s', \
             c.relname, a.attname, a.attnum, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
             pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated) \
         FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm') \
           AND a.attnum > 0 AND NOT a.attisdropped AND c.relname <> '_sqlx_migrations'",
        // 约束
        "SELECT format('constraint %s %s %s', conrelid::regclass, conname, pg_get_constraintdef(oid)) \
         FROM pg_constraint WHERE connamespace = 'public'::regnamespace \
           AND conrelid <> COALESCE(to_regclass('public._sqlx_migrations'), 0)",
        // 索引
        "SELECT format('index %s', indexdef) FROM pg_indexes \
         WHERE schemaname = 'public' AND tablename <> '_sqlx_migrations'",
        // 序列参数（IDENTITY 序列同样在内）
        "SELECT format('sequence %s %s start=%s min=%s max=%s inc=%s cycle=%s cache=%s', \
             sequencename, data_type, start_value, min_value, max_value, increment_by, cycle, cache_size) \
         FROM pg_sequences WHERE schemaname = 'public'",
        // 全部关系对象的名称与种类
        "SELECT format('relation %s %s', relname, relkind) FROM pg_class \
         WHERE relnamespace = 'public'::regnamespace AND relname NOT LIKE '\\_sqlx\\_migrations%'",
        // 函数、触发器、自定义类型
        "SELECT format('function %s', p.oid::regprocedure) FROM pg_proc p \
         WHERE p.pronamespace = 'public'::regnamespace",
        "SELECT format('trigger %s', pg_get_triggerdef(t.oid)) FROM pg_trigger t \
         JOIN pg_class c ON c.oid = t.tgrelid WHERE c.relnamespace = 'public'::regnamespace \
           AND NOT t.tgisinternal",
        "SELECT format('type %s %s', typname, typtype) FROM pg_type \
         WHERE typnamespace = 'public'::regnamespace AND typrelid = 0 AND typelem = 0",
    ];
    let mut out = Vec::new();
    for query in QUERIES {
        let rows: Vec<String> = sqlx::query_scalar(*query)
            .fetch_all(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("读取结构失败：{e}\n{query}"));
        out.extend(rows);
    }
    out.sort();
    out
}

/// 表的列名，次序与契约导出时相同。
///
/// 契约由精简版（Alembic `29ece6065139`）导出；基线换成官方版结构后（工单 #120），这些表多了列、次序也不同。
/// 官方版独有的列不在契约里，由各自的测试核对。
pub async fn contract_columns(pool: &PgPool, table: &str) -> Vec<String> {
    let listed: serde_json::Value =
        serde_json::from_str(include_str!("contract_columns.json")).unwrap();
    if let Some(columns) = listed.get(table) {
        return serde_json::from_value(columns.clone()).unwrap();
    }
    sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap()
}
