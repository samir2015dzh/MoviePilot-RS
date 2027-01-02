//! 数据库层：按 mp-config 建立 PostgreSQL 连接池，从 Python 版（Alembic）接管结构版本并执行 sqlx 迁移。
//!
//! - 连接参数与 Python 版的对应关系见 [`connect_options`]、[`pool_options`] 所在模块的说明。
//! - 接管规则见 [`prepare_database`]：`alembic_version` 等于结构基线 revision 时登记 sqlx 的
//!   `0001_baseline`，空库全新安装，其余情形拒绝启动。

mod connect;
mod error;
mod takeover;

pub use connect::{connect, connect_options, pool_options};
pub use error::DbError;
pub use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
pub use takeover::{
    BASELINE_VERSION, MIGRATOR, SQLX_MIGRATIONS_TABLE, Takeover, baseline_columns, baseline_tables,
    inspect_takeover, needs_migration, prepare_database, verify_database_revision,
};

/// Alembic head 的规范化结构（`contracts/schema/baseline.sql`），即 sqlx 的 `0001_baseline`。
pub const BASELINE_SQL: &str = include_str!("../../../contracts/schema/baseline.sql");

/// 结构基线对应的 Alembic revision（`contracts/schema/baseline.revision`）。
pub const BASELINE_REVISION: &str = include_str!("../../../contracts/schema/baseline.revision");

/// 全新安装时在结构基线之后写入的初始数据（Python 版全新安装时由数据迁移写入）。
pub const FRESH_INSTALL_SEED_SQL: &str = include_str!("../sql/fresh_install_seed.sql");

/// 查询用的索引，每次启动时补建，不登记为迁移。
pub const LOOKUP_INDEXES_SQL: &str = include_str!("../sql/lookup_indexes.sql");

/// sqlx 迁移目录中的结构基线，必须与契约逐字节一致（编译期校验）。
const BASELINE_MIGRATION_SQL: &str = include_str!("../migrations/0001_baseline.sql");

const fn same_bytes(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(
    same_bytes(BASELINE_SQL, BASELINE_MIGRATION_SQL),
    "crates/mp-db/migrations/0001_baseline.sql 必须与 contracts/schema/baseline.sql 逐字节一致"
);

/// 去掉首尾空白后的基线 revision。
#[must_use]
pub fn baseline_revision() -> &'static str {
    BASELINE_REVISION.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_revision_is_alembic_id() {
        let revision = baseline_revision();
        assert_eq!(revision.len(), 12);
        assert!(revision.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn baseline_sql_declares_alembic_version_table() {
        assert!(BASELINE_SQL.contains("CREATE TABLE public.alembic_version"));
        assert!(BASELINE_SQL.contains(baseline_revision()));
    }

    #[test]
    fn baseline_migration_matches_contract() {
        assert_eq!(BASELINE_MIGRATION_SQL, BASELINE_SQL);
        assert!(!same_bytes("a", "b"));
        assert!(!same_bytes("a", "ab"));
    }

    #[test]
    fn seed_only_touches_systemconfig() {
        let statements: Vec<&str> = FRESH_INSTALL_SEED_SQL
            .lines()
            .filter(|l| !l.starts_with("--") && !l.trim().is_empty())
            .collect();
        assert_eq!(statements.len(), 4);
        assert!(
            statements
                .iter()
                .all(|s| s.starts_with("INSERT INTO public.systemconfig (key, value) VALUES ("))
        );
    }
}
