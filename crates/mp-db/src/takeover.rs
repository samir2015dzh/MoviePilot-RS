//! 从 Python 版（Alembic）接管数据库结构版本：Python `prepare_database()` /
//! `verify_database_revision()` 的 Rust 版。
//!
//! 结构基线 `migrations/0001_baseline.sql` 即 Alembic revision [`baseline_revision`] 的结构。
//! 启动时在一个事务里（先取事务级 advisory lock，并发启动时串行）判断库的状态：
//!
//! | 状态 | 处理 |
//! |---|---|
//! | 空库（public 下没有表，或只有一张空的 `alembic_version`） | 全新安装：执行基线、写 `alembic_version` = 基线 revision、写入初始数据、登记 0001 |
//! | `alembic_version` = 基线 revision，0001 未登记 | 接管：只登记 0001，不执行 SQL |
//! | 0001 已登记 | 已接管：校验 `alembic_version` 仍为基线 revision |
//! | `alembic_version` 是其他 revision、多条记录，或有业务表却没有版本记录 | 拒绝启动，库不做任何改动 |
//!
//! 事务提交后再由 sqlx 执行 0001 之后的迁移：`0002_rust_additions.sql` 补上 Rust 版需要、官方版没有的表和列。
//! 查询用的索引（`sql/lookup_indexes.sql`）每次启动补建，不登记为迁移。最后确认 `alembic_version` 仍为基线 revision。
//! 库里有本程序不认识的迁移记录时照常启动：那是更新的版本留下的，换回旧镜像不应该因此起不来。
//! 这些迁移只增加、不改动已有结构：新增的列必须可空或有默认值，
//! 官方版不认识它们也能照常读写。`alembic_version` 表一直保留且不改动（全新安装时写入基线 revision），因此 Python
//! 版仍可在同一个库上启动（D5 可回退切换）；它不认识的 `_sqlx_migrations` 表不影响它。

use sqlx::migrate::{Migrate, Migration, Migrator};
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::{Connection, Executor};
use tracing::info;

use crate::{DbError, FRESH_INSTALL_SEED_SQL, LOOKUP_INDEXES_SQL, baseline_revision};

/// 内嵌的 sqlx 迁移（`crates/mp-db/migrations`）。
pub static MIGRATOR: Migrator = {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.ignore_missing = true;
    migrator
};

/// sqlx 记录迁移的表名（[`Migrator`] 默认值）。
pub const SQLX_MIGRATIONS_TABLE: &str = "_sqlx_migrations";

/// 结构基线在 sqlx 迁移中的版本号（`0001_baseline.sql`）。
pub const BASELINE_VERSION: i64 = 1;

/// 接管判断与写入期间持有的事务级 advisory lock 键（ASCII `MPRSDB25`）。
const TAKEOVER_LOCK_KEY: i64 = 0x4D50_5253_4442_3235;

/// [`prepare_database`] 对库做了什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takeover {
    /// 空库：执行了结构基线并写入 `alembic_version` 与初始数据。
    FreshInstall,
    /// Python 版的库（位于基线 revision）：只登记了基线，未执行 SQL。
    Adopted,
    /// 之前已接管，未做改动（之后的迁移照常执行）。
    AlreadyManaged,
}

/// 启动前看到的库状态。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DbState {
    /// `public.alembic_version` 的全部 revision；表不存在时为 `None`。
    alembic: Option<Vec<String>>,
    /// sqlx 已登记结构基线。
    baseline_recorded: bool,
    /// public 下除 `alembic_version`、`_sqlx_migrations` 外的表。
    tables: Vec<String>,
}

/// 按状态决定怎么做；拒绝时返回错误。
fn classify(state: &DbState) -> Result<Takeover, DbError> {
    let baseline = baseline_revision();
    let revisions = state.alembic.as_deref().unwrap_or_default();
    if state.baseline_recorded {
        return if revisions == [baseline] {
            Ok(Takeover::AlreadyManaged)
        } else {
            Err(DbError::GuardMismatch {
                found: revisions.to_vec(),
                baseline,
            })
        };
    }
    match revisions {
        [] if state.tables.is_empty() => Ok(Takeover::FreshInstall),
        [] => Err(DbError::Unversioned {
            tables: state.tables.clone(),
            baseline,
        }),
        [revision] if revision == baseline => Ok(Takeover::Adopted),
        [revision] => Err(DbError::UnsupportedRevision {
            found: revision.clone(),
            baseline,
        }),
        _ => Err(DbError::MultipleRevisions {
            found: revisions.to_vec(),
            baseline,
        }),
    }
}

async fn alembic_revisions(conn: &mut PgConnection) -> Result<Option<Vec<String>>, DbError> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.alembic_version') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?;
    if !exists {
        return Ok(None);
    }
    let revisions =
        sqlx::query_scalar("SELECT version_num FROM public.alembic_version ORDER BY version_num")
            .fetch_all(&mut *conn)
            .await?;
    Ok(Some(revisions))
}

async fn inspect(conn: &mut PgConnection) -> Result<DbState, DbError> {
    let alembic = alembic_revisions(conn).await?;
    // 与 sqlx 一样按 search_path 解析不带 schema 的迁移表名。
    let has_sqlx_table: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?;
    let baseline_recorded = if has_sqlx_table {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1)")
            .bind(BASELINE_VERSION)
            .fetch_one(&mut *conn)
            .await?
    } else {
        false
    };
    // Python 版以默认 schema 下除 alembic_version 外是否还有表判断「已有库」。
    let tables = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') \
         AND c.relname NOT IN ('alembic_version', '_sqlx_migrations') \
         ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(DbState {
        alembic,
        baseline_recorded,
        tables,
    })
}

fn baseline_migration() -> &'static Migration {
    MIGRATOR
        .iter()
        .find(|m| m.version == BASELINE_VERSION)
        .expect("内嵌迁移缺少 0001_baseline")
}

/// 在一个事务内完成判断与登记，任何一步失败都整体回滚。
async fn take_over(conn: &mut PgConnection) -> Result<Takeover, DbError> {
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(TAKEOVER_LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    // 拿到锁之后再读状态：并发启动时后来者能看到先到者已提交的结果。
    let state = inspect(&mut tx).await?;
    let outcome = classify(&state)?;
    let table = &*MIGRATOR.table_name;
    match outcome {
        Takeover::FreshInstall => {
            if state.alembic.is_some() {
                // 只剩一张空的 alembic_version（Python 版也视为全新安装），基线会重建它。
                tx.execute("DROP TABLE public.alembic_version").await?;
            }
            tx.ensure_migrations_table(table).await?;
            tx.apply(table, baseline_migration()).await?;
            sqlx::query("INSERT INTO public.alembic_version (version_num) VALUES ($1)")
                .bind(baseline_revision())
                .execute(&mut *tx)
                .await?;
            tx.execute(sqlx::raw_sql(FRESH_INSTALL_SEED_SQL)).await?;
        }
        Takeover::Adopted => {
            tx.ensure_migrations_table(table).await?;
            tx.skip(table, baseline_migration()).await?;
        }
        Takeover::AlreadyManaged => {}
    }
    tx.commit().await?;
    Ok(outcome)
}

/// 确认 `alembic_version` 正好是基线 revision（Python `verify_database_revision` 的护栏）。
pub async fn verify_database_revision(conn: &mut PgConnection) -> Result<(), DbError> {
    let baseline = baseline_revision();
    let revisions = alembic_revisions(conn).await?.unwrap_or_default();
    if revisions == [baseline] {
        Ok(())
    } else {
        Err(DbError::GuardMismatch {
            found: revisions,
            baseline,
        })
    }
}

/// 只读地判断启动时会怎么处理这个库，判断规则与 [`prepare_database`] 完全相同，但不加锁、不改动任何东西
/// （工单 #109 切换前检查）。
///
/// # Errors
///
/// 启动会被拒绝的情形（版本不对、没有版本记录等），以及查询失败。
pub async fn inspect_takeover(conn: &mut PgConnection) -> Result<Takeover, DbError> {
    classify(&inspect(conn).await?)
}

/// 启动时是否会改动一个已有库的结构：第一次从官方版接管，或有还没执行的迁移。空库不算。
///
/// # Errors
///
/// 同 [`inspect_takeover`]。
pub async fn needs_migration(pool: &PgPool) -> Result<bool, DbError> {
    let mut conn = pool.acquire().await?;
    match inspect_takeover(&mut conn).await? {
        Takeover::FreshInstall => Ok(false),
        Takeover::Adopted => Ok(true),
        Takeover::AlreadyManaged => {
            let applied: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success")
                    .fetch_all(&mut *conn)
                    .await?;
            Ok(MIGRATOR
                .iter()
                .any(|migration| !applied.contains(&migration.version)))
        }
    }
}

/// 结构基线（官方版）定义的业务表名，按基线中的顺序；不含 `alembic_version` 和 0002 补建的表。
#[must_use]
pub fn baseline_tables() -> Vec<&'static str> {
    crate::BASELINE_SQL
        .lines()
        .filter_map(|line| line.strip_prefix("CREATE TABLE public."))
        .filter_map(|line| line.split_once(" ("))
        .map(|(name, _)| name.trim_matches('"'))
        .filter(|name| *name != "alembic_version")
        .collect()
}

/// 结构基线里的一列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BaselineColumn {
    /// 表名。
    pub table: &'static str,
    /// 列名。
    pub name: &'static str,
    /// 类型，写法同 PostgreSQL 的 `format_type`。
    pub kind: &'static str,
    /// 是否 `NOT NULL`。
    pub not_null: bool,
}

/// 结构基线定义的全部业务列，按基线中的顺序；不含 `alembic_version` 和 0002 补上的列。
#[must_use]
pub fn baseline_columns() -> Vec<BaselineColumn> {
    let mut table = None;
    let mut columns = Vec::new();
    for line in crate::BASELINE_SQL.lines() {
        if let Some(rest) = line.strip_prefix("CREATE TABLE public.") {
            table = rest.strip_suffix(" (").map(|name| name.trim_matches('"'));
            continue;
        }
        let Some(name) = table.filter(|_| !line.starts_with(')')) else {
            table = None;
            continue;
        };
        let line = line.trim().trim_end_matches(',');
        let Some((column, rest)) = line.split_once(' ') else {
            continue;
        };
        if column == "CONSTRAINT" || name == "alembic_version" {
            continue;
        }
        let end = [" DEFAULT ", " NOT NULL", " GENERATED "]
            .iter()
            .filter_map(|mark| rest.find(mark))
            .min()
            .unwrap_or(rest.len());
        columns.push(BaselineColumn {
            table: name,
            name: column.trim_matches('"'),
            kind: &rest[..end],
            not_null: rest.contains(" NOT NULL"),
        });
    }
    columns
}

/// 补建查询用的索引；与接管共用一把锁，同时启动的多个进程依次执行。
async fn ensure_lookup_indexes(conn: &mut PgConnection) -> Result<(), DbError> {
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(TAKEOVER_LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    tx.execute(LOOKUP_INDEXES_SQL).await?;
    tx.commit().await?;
    Ok(())
}

/// 接管数据库并执行迁移，完成后库位于最新 sqlx 迁移、`alembic_version` 为基线 revision。
///
/// 使用从连接池取出的独立连接，结束后关闭，不把会话级状态（sqlx 迁移锁等）留给连接池。
pub async fn prepare_database(pool: &PgPool) -> Result<Takeover, DbError> {
    let mut conn = pool.acquire().await?.detach();
    // sqlx 每次启动都会 `CREATE TABLE IF NOT EXISTS` 迁移表，屏蔽「已存在，跳过」之类的 NOTICE。
    conn.execute("SET client_min_messages TO warning").await?;
    let outcome = take_over(&mut conn).await?;
    match outcome {
        Takeover::FreshInstall => info!("空库，已按结构基线 {} 完成全新安装", baseline_revision()),
        Takeover::Adopted => info!("已从 Alembic revision {} 接管数据库", baseline_revision()),
        Takeover::AlreadyManaged => {}
    }
    MIGRATOR.run_direct(None, &mut conn, false).await?;
    ensure_lookup_indexes(&mut conn).await?;
    verify_database_revision(&mut conn).await?;
    conn.close().await?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(alembic: Option<&[&str]>, recorded: bool, tables: &[&str]) -> DbState {
        DbState {
            alembic: alembic.map(|r| r.iter().map(|s| (*s).to_owned()).collect()),
            baseline_recorded: recorded,
            tables: tables.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn migrator_layout() {
        assert_eq!(MIGRATOR.table_name, SQLX_MIGRATIONS_TABLE);
        let baseline = baseline_migration();
        assert_eq!(baseline.description, "baseline");
        assert!(!baseline.no_tx);
        assert_eq!(baseline.sql.as_str(), crate::BASELINE_SQL);
    }

    #[test]
    fn baseline_tables_are_listed() {
        let tables = baseline_tables();
        assert_eq!(tables.len(), 44);
        assert!(tables.contains(&"user") && tables.contains(&"outboxmessage"));
        assert!(!tables.contains(&"transferaiqueue"));
        assert!(!tables.contains(&"alembic_version"));
        let created = crate::BASELINE_SQL.matches("CREATE TABLE ").count();
        assert_eq!(created, tables.len() + 1);
    }

    #[test]
    fn baseline_columns_are_parsed() {
        let columns = baseline_columns();
        let tables: std::collections::BTreeSet<_> = columns.iter().map(|c| c.table).collect();
        assert_eq!(tables, baseline_tables().into_iter().collect());
        let find = |table, name| {
            let found = columns.iter().find(|c| c.table == table && c.name == name);
            found.map(|c| (c.kind, c.not_null))
        };
        assert_eq!(
            find("channelauthorization", "aliases"),
            Some(("json", true))
        );
        assert_eq!(
            find("subscribe", "owner_identity").map(|c| c.1),
            Some(false)
        );
        assert_eq!(find("mcpapikey", "read_only"), Some(("boolean", true)));
        assert_eq!(find("mcpapikey", "operations"), None);
    }

    #[test]
    fn classify_covers_takeover_rules() {
        let base = baseline_revision();
        assert_eq!(
            classify(&state(None, false, &[])).unwrap(),
            Takeover::FreshInstall
        );
        assert_eq!(
            classify(&state(Some(&[]), false, &[])).unwrap(),
            Takeover::FreshInstall
        );
        assert_eq!(
            classify(&state(Some(&[base]), false, &["user"])).unwrap(),
            Takeover::Adopted
        );
        assert_eq!(
            classify(&state(Some(&[base]), true, &["user"])).unwrap(),
            Takeover::AlreadyManaged
        );
        assert!(matches!(
            classify(&state(None, false, &["user"])),
            Err(DbError::Unversioned { .. })
        ));
        assert!(matches!(
            classify(&state(Some(&["c3e8b5a1d942"]), false, &["user"])),
            Err(DbError::UnsupportedRevision { .. })
        ));
        assert!(matches!(
            classify(&state(Some(&[base, "c3e8b5a1d942"]), false, &["user"])),
            Err(DbError::MultipleRevisions { .. })
        ));
        assert!(matches!(
            classify(&state(Some(&["ffffffffffff"]), true, &["user"])),
            Err(DbError::GuardMismatch { .. })
        ));
        assert!(matches!(
            classify(&state(None, true, &["user"])),
            Err(DbError::GuardMismatch { .. })
        ));
    }
}
