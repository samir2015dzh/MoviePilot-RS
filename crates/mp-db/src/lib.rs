//! 数据库层。目前只提供 P0 导出的结构基线，sqlx 接管在工单 #25 实现。

/// Alembic head 的规范化结构（`contracts/schema/baseline.sql`），将作为 sqlx 的 `0001_baseline`。
pub const BASELINE_SQL: &str = include_str!("../../../contracts/schema/baseline.sql");

/// 结构基线对应的 Alembic revision（`contracts/schema/baseline.revision`）。
pub const BASELINE_REVISION: &str = include_str!("../../../contracts/schema/baseline.revision");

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
    }
}
