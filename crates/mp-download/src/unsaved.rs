//! 没能写进数据库的待确认记录（Python `_FALLBACK_PENDING_RECORDS`）。
//!
//! 下载器已经收下任务、数据库却恰好写不进去时，丢掉这条记录会让同一部作品再下载一份。写失败的先留在内存里，
//! 之后每次读待确认记录之前补写；重启后仍会丢失。

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use mp_history::download_pending::{self as repo, DownloadPendingWrite};
use sqlx::{PgConnection, PgPool};
use tracing::{error, info};

static UNSAVED: Mutex<BTreeMap<String, DownloadPendingWrite>> = Mutex::new(BTreeMap::new());

fn unsaved() -> MutexGuard<'static, BTreeMap<String, DownloadPendingWrite>> {
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 写入一条待确认记录；写不进去时留在内存里等 [`flush`] 补写。
pub async fn save(pool: &PgPool, write: DownloadPendingWrite) {
    let stored = match pool.acquire().await {
        Ok(mut conn) => repo::upsert(&mut conn, &write)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match stored {
        Ok(()) => {
            unsaved().remove(&write.pending_key);
        }
        Err(error) => {
            error!("保存待确认下载状态失败，先留在内存里：{error}");
            unsaved().insert(write.pending_key.clone(), write);
        }
    }
}

/// 补写留在内存里的记录；仍写不进去的继续留着。
pub async fn flush(conn: &mut PgConnection) {
    let waiting: Vec<DownloadPendingWrite> = unsaved().values().cloned().collect();
    for write in waiting {
        match repo::upsert(&mut *conn, &write).await {
            Ok(()) => {
                info!("已补写待确认下载：{}", write.title.as_deref().unwrap_or(""));
                // 补写期间可能又来了同一个键的新内容，只移除写进去的那一份。
                let mut unsaved = unsaved();
                if unsaved.get(&write.pending_key) == Some(&write) {
                    unsaved.remove(&write.pending_key);
                }
            }
            Err(error) => error!("补写待确认下载状态失败：{error}"),
        }
    }
}

/// 不再保护某个目标：丢掉它留在内存里的记录。
pub fn forget(target_key: &str) {
    unsaved().retain(|_, write| write.target_key != target_key);
}
