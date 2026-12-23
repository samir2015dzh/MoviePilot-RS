//! 数据库能否连接、版本与结构是否符合 Rust 版的要求。

use mp_config::Settings;
use mp_db::{DbError, Takeover, baseline_revision, baseline_tables, inspect_takeover};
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
        Err(error) => item.action(
            error.to_string(),
            format!(
                "数据库版本要正好是 {}；按上面的提示处理后重新检查",
                baseline_revision()
            ),
        ),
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
