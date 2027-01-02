//! 数据库层错误。

use sqlx::migrate::MigrateError;

/// 列出表名时最多展示的个数。
const LISTED_TABLES: usize = 5;

/// 连接或接管数据库失败。
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// 连接配置无法转换为 PostgreSQL 连接选项。
    #[error("数据库连接配置无效：{0}")]
    Config(String),

    /// 无法连接 PostgreSQL。
    #[error("连接 PostgreSQL {target} 失败：{source}")]
    Connect {
        /// 适合日志展示的连接目标（不含密码）
        target: String,
        /// 底层错误
        #[source]
        source: sqlx::Error,
    },

    /// 执行 SQL 失败。
    #[error("数据库操作失败：{0}")]
    Sql(#[from] sqlx::Error),

    /// sqlx 迁移失败（含已执行迁移的校验和不符、上次迁移未完成等）。
    #[error("数据库迁移失败：{0}")]
    Migrate(#[from] MigrateError),

    /// 升级结构前的自动备份没有做成，不继续升级。
    #[error(
        "升级数据库结构前的备份失败，没有改动数据库：{0}。排除原因后再启动；\
         不需要备份时把 DB_BACKUP_ON_UPGRADE 设为 false"
    )]
    Backup(String),

    /// Alembic revision 不是结构基线（更旧或更新）。
    #[error(
        "数据库的 Alembic revision 为 {found}，不是 Rust 版的结构基线 {baseline}，拒绝启动。\
         比它旧时，先用迁移链 head 为 {baseline} 的 Python 版 MoviePilot（官方 v3.3.7 到 v3.3.9）启动一次，\
         把数据库升级到 revision {baseline}，再启动 Rust 版；已被更新的 Python 版升级到 {baseline} 之后的库不能接管，\
         要换用按新版本对齐过的 Rust 版"
    )]
    UnsupportedRevision {
        /// 库中的 revision
        found: String,
        /// 结构基线 revision
        baseline: &'static str,
    },

    /// `alembic_version` 有多条记录。
    #[error(
        "数据库 alembic_version 有多条记录（{}），无法确定版本，拒绝启动。\
         请先用 Python 版 MoviePilot 修复并把数据库升级到 revision {baseline}",
        found.join(", ")
    )]
    MultipleRevisions {
        /// 库中的全部 revision
        found: Vec<String>,
        /// 结构基线 revision
        baseline: &'static str,
    },

    /// 有业务表却没有 Alembic 版本记录。
    #[error(
        "数据库已有业务表（{}）但没有 Alembic 版本记录，拒绝启动。\
         请先用 Python 版 MoviePilot 启动一次，把数据库升级到 revision {baseline}，或改用空库全新安装",
        list_tables(tables)
    )]
    Unversioned {
        /// public 下的业务表
        tables: Vec<String>,
        /// 结构基线 revision
        baseline: &'static str,
    },

    /// 已由 sqlx 管理，但 `alembic_version` 不再是基线 revision。
    #[error(
        "数据库已由 Rust 版接管，但 alembic_version 为 [{}]，不是结构基线 {baseline}，拒绝启动。\
         可能是接管后又用更新的 Python 版升级了数据库；Rust 版只能运行在 revision {baseline} 的结构上",
        found.join(", ")
    )]
    GuardMismatch {
        /// 库中的 revision（可能为空）
        found: Vec<String>,
        /// 结构基线 revision
        baseline: &'static str,
    },
}

fn list_tables(tables: &[String]) -> String {
    let shown = tables
        .iter()
        .take(LISTED_TABLES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if tables.len() > LISTED_TABLES {
        format!("{shown} 等 {} 张", tables.len())
    } else {
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unversioned_lists_at_most_five_tables() {
        let tables: Vec<String> = (1..=7).map(|i| format!("t{i}")).collect();
        let message = DbError::Unversioned {
            tables,
            baseline: "f3a7c1d9e2b4",
        }
        .to_string();
        assert!(message.contains("t1, t2, t3, t4, t5 等 7 张"), "{message}");
        assert!(message.contains("f3a7c1d9e2b4"));
    }

    #[test]
    fn unsupported_revision_names_both_revisions() {
        let message = DbError::UnsupportedRevision {
            found: "c3e8b5a1d942".to_owned(),
            baseline: "f3a7c1d9e2b4",
        }
        .to_string();
        assert!(message.contains("c3e8b5a1d942"));
        assert!(message.contains("官方 v3.3.7 到 v3.3.9"));
        assert!(message.contains("升级到 revision f3a7c1d9e2b4"));
    }
}
