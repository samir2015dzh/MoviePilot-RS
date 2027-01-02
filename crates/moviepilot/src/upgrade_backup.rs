//! 升级数据库结构之前的自动备份（`DB_BACKUP_ON_UPGRADE`；Python `prepare_database` 的迁移前备份）。

use std::sync::{Arc, RwLock};

use mp_config::Settings;
use mp_db::DbError;
use mp_maintenance::StopSignal;
use mp_maintenance::backup::DatabaseBackupService;
use sqlx::PgPool;
use tracing::info;

/// 这次启动会改动已有库的结构、又开启了备份时，先建一份备份；备份失败就不升级。
pub async fn before_upgrade(settings: &Settings, db: &PgPool) -> Result<(), DbError> {
    let enabled = settings.db_backup_enable && settings.db_backup_on_upgrade;
    if !enabled || !mp_db::needs_migration(db).await? {
        return Ok(());
    }
    info!("数据库结构需要升级，正在创建升级前的备份");
    let service = DatabaseBackupService::from_settings(
        &Arc::new(RwLock::new(settings.clone())),
        db.clone(),
        mp_api::catalog::app_version(),
        StopSignal::default(),
    );
    let backup = service
        .create()
        .await
        .map_err(|error| DbError::Backup(error.to_string()))?;
    info!("升级前的备份已建好：{}", backup.name);
    Ok(())
}
