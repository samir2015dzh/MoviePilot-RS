//! 数据库能否连接、版本与结构是否符合 Rust 版的要求。
//!
//! 只对版本号不够：官方版与我方精简版的结构不同，版本号也可能被手工改过。所以再逐张表、逐列对照结构基线。

use std::collections::{BTreeMap, BTreeSet};

use mp_config::Settings;
use mp_db::{
    DbError, Takeover, baseline_columns, baseline_revision, baseline_tables, inspect_takeover,
};
use sqlx::PgConnection;

use crate::reader::{Reader, describe};
use crate::report::Item;

pub const ITEM: (&str, &str) = ("database", "数据库");

/// Rust 版测试时用过的 PostgreSQL 主版本。
const TESTED_MAJORS: [i32; 2] = [16, 18];

async fn missing_tables(conn: &mut PgConnection) -> Result<Vec<&'static str>, sqlx::Error> {
    let present: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')",
    )
    .fetch_all(conn)
    .await?;
    Ok(baseline_tables()
        .into_iter()
        .filter(|table| !present.iter().any(|name| name == table))
        .collect())
}

/// 官方版没有、接管时由 `0002_rust_additions.sql` 补上的表和列。
const ADDED_TABLE: &str = "transferaiqueue";
const ADDED_COLUMN: (&str, &str) = ("mcpapikey", "operations");

/// 库里的一列：表名、列名、类型、是否 `NOT NULL`、插入时能否省略。
type Column = (String, String, String, bool, bool);

async fn present_columns(conn: &mut PgConnection) -> Result<Vec<Column>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.relname::text, a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), \
         a.attnotnull, a.atthasdef OR a.attidentity <> '' OR NOT a.attnotnull \
         FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY 1, a.attnum",
    )
    .fetch_all(conn)
    .await
}

/// 逐列对照结构基线；`missing` 是已经报过的缺少的表。
fn compare_columns(item: &mut Item, present: &[Column], missing: &[&str]) {
    let baseline = baseline_columns();
    let tables: BTreeSet<&str> = baseline.iter().map(|column| column.table).collect();
    let mut rest: BTreeMap<(&str, &str), &Column> = present
        .iter()
        .filter(|column| tables.contains(column.0.as_str()))
        .map(|column| ((column.0.as_str(), column.1.as_str()), column))
        .collect();
    let null = |not_null| if not_null { "不可空" } else { "可空" };
    let mut problems: Vec<String> = Vec::new();
    for column in baseline.iter().filter(|c| !missing.contains(&c.table)) {
        let name = format!("{}.{}", column.table, column.name);
        match rest.remove(&(column.table, column.name)) {
            None => problems.push(format!("缺少 {name}")),
            Some((_, _, kind, _, _)) if kind != column.kind => {
                problems.push(format!("{name} 的类型是 {kind}，应为 {}", column.kind));
            }
            Some((_, _, _, not_null, _)) if *not_null != column.not_null => problems.push(format!(
                "{name} 是{}，应为{}",
                null(*not_null),
                null(column.not_null)
            )),
            Some(_) => {}
        }
    }
    let has_added = rest.remove(&ADDED_COLUMN).is_some();
    // 多出来的列只要插入时能省略，就不妨碍 Rust 版写入。
    let (extra, blocking): (Vec<&Column>, Vec<&Column>) =
        rest.into_values().partition(|column| column.4);
    problems.extend(
        blocking
            .iter()
            .map(|(table, name, ..)| format!("{table}.{name} 是多出来的，不可空又没有默认值")),
    );
    if problems.is_empty() {
        item.info(format!(
            "{} 张业务表的 {} 列都在，类型和可空性都对",
            tables.len() - missing.len(),
            baseline.len()
        ));
    } else {
        item.action(
            format!(
                "有 {} 列和 Rust 版要求的结构不同：{}",
                problems.len(),
                problems.join("；")
            ),
            "先不要切换，把这几行交给 Rust 版的维护者，对齐结构后再检查",
        );
    }
    if !extra.is_empty() {
        let names: Vec<_> = extra
            .iter()
            .map(|(table, name, ..)| format!("{table}.{name}"))
            .collect();
        item.info(format!(
            "多出来的列，Rust 版不使用，原样保留：{}",
            names.join("、")
        ));
    }
    let mut added = Vec::new();
    if !present.iter().any(|column| column.0 == ADDED_TABLE) {
        added.push(format!("表 {ADDED_TABLE}"));
    }
    if !has_added && !missing.contains(&ADDED_COLUMN.0) {
        added.push(format!("列 {}.{}", ADDED_COLUMN.0, ADDED_COLUMN.1));
    }
    if !added.is_empty() {
        item.info(format!(
            "官方版没有{}，Rust 版第一次启动时会自动补上；只增加，不改动已有的表和数据",
            added.join("、")
        ));
    }
}

async fn inspect(conn: &mut PgConnection, item: &mut Item) -> Result<(), DbError> {
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut *conn)
        .await?;
    let major = version / 10_000;
    item.info(format!("PostgreSQL 主版本：{major}"));
    if !TESTED_MAJORS.contains(&major) {
        item.review(
            format!("Rust 版只在 PostgreSQL 16 和 18 上测试过，没有在 {major} 上测试过"),
            "先在生产库的副本上试运行 Rust 版，或升级到测试过的版本",
        );
    }
    let mut supported = true;
    match inspect_takeover(conn).await {
        Ok(Takeover::Adopted) => {}
        Ok(Takeover::AlreadyManaged) => {
            item.info("这个库之前已经由 Rust 版启动过，版本仍然符合要求");
        }
        Ok(Takeover::FreshInstall) => {
            item.action(
                "这是一个空库，没有任何 MoviePilot 的数据，多半是连错了库",
                "核对 app.env 里的数据库地址和库名。直接启动 Rust 版会把它当成全新安装",
            );
            return Ok(());
        }
        Err(DbError::Sql(error)) => return Err(DbError::Sql(error)),
        Err(error) => {
            supported = false;
            item.action(
                error.to_string(),
                format!(
                    "数据库版本要正好是 {}；按上面的提示处理后重新检查",
                    baseline_revision()
                ),
            );
        }
    }
    let missing = missing_tables(conn).await?;
    if missing.is_empty() {
        item.info(format!("{} 张业务表都在", baseline_tables().len()));
    } else {
        item.action(
            format!("缺少 {} 张表：{}", missing.len(), missing.join("、")),
            "库可能没有恢复完整；重新制作副本，或用备份恢复后再检查",
        );
    }
    // 版本不对时结构必然不同，逐列列出来没有意义。
    if supported {
        compare_columns(item, &present_columns(conn).await?, &missing);
    }
    Ok(())
}

pub async fn check(reader: &mut Reader, settings: &Settings) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    item.summary = format!(
        "连接目标：{}，库名 {}",
        settings.db_postgresql_target(),
        settings.db_postgresql_database
    );
    match reader.begin().await {
        Err(reason) => item.unknown(
            reason,
            "确认数据库在运行，并核对 app.env 里 DB_POSTGRESQL_ 开头的几项",
        ),
        Ok(mut tx) => {
            if let Err(error) = inspect(&mut tx, &mut item).await {
                let reason = match &error {
                    DbError::Sql(error) => describe(error),
                    _ => "数据库操作失败".to_owned(),
                };
                item.unknown(
                    format!("没能查完数据库版本和表：{reason}"),
                    "用能读取全部表的用户连接后再检查",
                );
            }
            let _ = tx.rollback().await;
        }
    }
    item
}
