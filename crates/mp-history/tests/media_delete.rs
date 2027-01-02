//! 删除整理记录与媒体文件时不误删媒体库里的其他文件（工单 #121）。
//!
//! 第二个测试需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mp_fsworker::{FsProxy, FsProxySettings};
use mp_history::clock::HistoryClock;
use mp_history::media_delete::MediaFileDeleter;
use mp_history::mutation::{StepStatus, TransferHistoryMutation};
use mp_history::recovery::TransferRecovery;
use mp_history::retry::{FailedRetryCache, RetryPolicy};
use mp_history::transfer_history::{self, TransferHistoryWrite};
use mp_naming::category::CategoryResolver;
use mp_naming::directory::{DeviceTopology, DirectoryConf, DirectoryHelper};
use mp_runtime::progress::ProgressStore;
use mp_storage::{LocalSettings, LocalStorage, TransferStops};
use serde_json::{Value, json};
use support::TestDb;

/// 每个测试自己的目录，离开作用域时删除。
struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mp-media-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn write(&self, path: &str) -> PathBuf {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "media").unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 第 `fail_at` 次（从 1 起）磁盘操作失败的本地存储，0 为不失败；同时返回操作计数。
fn storage(fail_at: usize) -> (LocalStorage, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let fs = FsProxy::new(
        PathBuf::from("/nonexistent"),
        Vec::new(),
        // 启用代理而程序不存在时，这一次操作报错；关闭时直接访问磁盘。
        Arc::new(move || FsProxySettings {
            enabled: counter.fetch_add(1, Ordering::SeqCst) + 1 == fail_at,
            ..FsProxySettings::default()
        }),
    );
    let storage = LocalStorage::new(
        Arc::new(fs),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    );
    (storage, calls)
}

fn library(path: Option<&Path>) -> DirectoryHelper {
    let dirs = path.map(|path| DirectoryConf {
        name: Some("媒体库".into()),
        storage: Some("local".into()),
        download_path: Some("/nonexistent/downloads".into()),
        library_storage: Some("local".into()),
        library_path: Some(path.to_string_lossy().into_owned()),
        ..DirectoryConf::default()
    });
    DirectoryHelper::new(
        dirs.into_iter().collect(),
        Vec::new(),
        CategoryResolver::new(None),
        Arc::new(DeviceTopology),
    )
}

fn media_exts() -> Vec<String> {
    vec![".mkv".to_owned()]
}

/// 删一集时，任何一次磁盘操作失败（超时、读写错误），都不能连带删掉其他季，也不能删掉未登记目录里的其他文件。
#[tokio::test]
async fn failed_reads_never_remove_directories_with_media() {
    for configured in [true, false] {
        // 先不注入故障跑一遍，数出操作次数，再让其中每一次各失败一回。
        let mut total = 0;
        let mut fail_at = 0;
        while fail_at <= total {
            let dir = Dir::new("faults");
            let episode = dir.write("tv/Show (2020)/Season 1/S01E01.mkv");
            let others: Vec<PathBuf> = ["S02E01", "S02E02", "S02E03"]
                .iter()
                .map(|name| dir.write(&format!("tv/Show (2020)/Season 2/{name}.mkv")))
                .collect();
            let root = dir.0.join("tv");
            let helper = library(configured.then_some(root.as_path()));
            let exts = media_exts();
            let item = storage(0).0.get_item(&episode).await.unwrap().unwrap();
            let (storage, calls) = storage(fail_at);
            let deleter = MediaFileDeleter::new(&storage, &[], &helper, &exts);
            let result = deleter.delete_media_file(&item).await;
            for other in &others {
                assert!(
                    other.exists(),
                    "第 {fail_at} 次操作失败时误删了 {}（已登记目录：{configured}，结果 {result:?}）",
                    other.display()
                );
            }
            if fail_at == 0 {
                total = calls.load(Ordering::SeqCst);
                // 没有失败时照常删除文件并清理空的季目录。
                assert_eq!(result, Ok(true));
                assert!(!episode.parent().unwrap().exists());
            }
            fail_at += 1;
        }
        // 已登记目录要逐级遍历两季；未登记目录看到还有内容就停。
        assert!(
            total > if configured { 8 } else { 3 },
            "只有 {total} 次操作"
        );
    }
}

async fn add_record(pool: &sqlx::PgPool, write: &TransferHistoryWrite, date: &str) -> i32 {
    let mut conn = pool.acquire().await.unwrap();
    transfer_history::replace_by_src(&mut conn, write, date)
        .await
        .unwrap();
    sqlx::query_scalar("SELECT max(id) FROM transferhistory")
        .fetch_one(&mut *conn)
        .await
        .unwrap()
}

async fn delete_record(
    dir: &Dir,
    db: &TestDb,
    write: &TransferHistoryWrite,
) -> (StepStatus, String) {
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let id = add_record(&pool, write, "2026-12-10 16:00:00").await;
    delete_by_id(dir, &pool, id).await
}

async fn delete_by_id(dir: &Dir, pool: &sqlx::PgPool, id: i32) -> (StepStatus, String) {
    let (storage, _) = storage(0);
    let helper = library(Some(&dir.0.join("movie")));
    let exts = media_exts();
    let files = MediaFileDeleter::new(&storage, &[], &helper, &exts);
    let recovery = TransferRecovery::new(pool.clone(), HistoryClock::system());
    let cache = FailedRetryCache::new();
    let policy = RetryPolicy::new(&cache, 3);
    let result = TransferHistoryMutation::new(pool, &recovery, &[], &files, &policy)
        .delete(i64::from(id), false, true)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM transferhistory WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "{}", result.message);
    (result.destination.status, result.message)
}

fn fileitem(path: &Path) -> Value {
    json!({
        "storage": "local", "type": "file", "path": path.to_string_lossy(),
        "name": path.file_name().unwrap().to_string_lossy(),
        "basename": path.file_stem().unwrap().to_string_lossy(), "extension": "mkv",
    })
}

/// 因同名文件拒绝覆盖的失败记录，目标是媒体库里原有的文件：删记录时保留；成功记录的目标照常删除。
#[tokio::test]
async fn refused_targets_survive_record_deletion() {
    let dir = Dir::new("refused");
    let db = TestDb::create("media_delete").await;
    let film = dir.write("movie/Film (2020)/Film.mkv");
    let poster = dir.write("movie/Film (2020)/poster.jpg");
    let mut write = TransferHistoryWrite::new("/downloads/Film.mkv");
    write.dest = Some(film.to_string_lossy().into_owned());
    write.dest_storage = Some("local".into());
    write.dest_fileitem = Some(fileitem(&film));
    write.status = false;
    // 新记录有失败阶段；旧记录只有原因文本。
    for (stage, reason) in [
        (Some("overwrite"), "任意说明"),
        (None, "媒体库存在同名文件，且质量更好"),
    ] {
        write.failure_stage = stage.map(str::to_owned);
        write.errmsg = Some(reason.to_owned());
        let (status, message) = delete_record(&dir, &db, &write).await;
        assert_eq!(status, StepStatus::AlreadyMissing, "{reason}");
        assert_eq!(message, "已删除整理记录，目标位置原有的文件已保留");
        assert!(film.exists() && poster.exists(), "{reason}");
    }
    write.status = true;
    write.failure_stage = None;
    write.errmsg = None;
    let (status, message) = delete_record(&dir, &db, &write).await;
    assert_eq!(status, StepStatus::Deleted);
    assert_eq!(message, "已删除整理记录");
    assert!(!film.parent().unwrap().exists());
}

/// 洗版前后两条记录指向同一路径：删旧记录、删失败记录都保留新文件，删最新的成功记录才删文件。
#[tokio::test]
async fn overwritten_records_keep_the_newer_file() {
    let dir = Dir::new("superseded");
    let db = TestDb::create("media_delete_superseded").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let film = dir.write("movie/Film (2020)/Film.mkv");
    let record = |src: &str, storage: Option<&str>, status: bool| {
        let mut write = TransferHistoryWrite::new(src);
        write.dest = Some(film.to_string_lossy().into_owned());
        write.dest_storage = storage.map(str::to_owned);
        write.dest_fileitem = Some(fileitem(&film));
        write.status = status;
        write
    };
    // 旧记录没有目标存储，按本地存储看待。
    let old = add_record(
        &pool,
        &record("/downloads/old.mkv", None, true),
        "2026-12-10 16:00:00",
    )
    .await;
    let new = add_record(
        &pool,
        &record("/downloads/new.mkv", Some("local"), true),
        "2026-12-11 16:00:00",
    )
    .await;
    let mut write = record("/downloads/failed.mkv", Some("local"), false);
    write.errmsg = Some("目标存储写入超时".into());
    let failed = add_record(&pool, &write, "2026-12-12 16:00:00").await;
    for id in [old, failed] {
        let (status, message) = delete_by_id(&dir, &pool, id).await;
        assert_eq!(status, StepStatus::AlreadyMissing, "{message}");
        assert_eq!(
            message,
            "已删除整理记录，目标位置的文件属于其他整理记录，已保留"
        );
        assert!(film.exists());
    }
    // 另一个存储里的同名路径不算。
    add_record(
        &pool,
        &record("/downloads/nas.mkv", Some("nas"), true),
        "2026-12-13 16:00:00",
    )
    .await;
    let (status, _) = delete_by_id(&dir, &pool, new).await;
    assert_eq!(status, StepStatus::Deleted);
    assert!(!film.exists());
}

/// 移动一集之后清理源目录：还没下完的文件、没整理走的字幕和整理中间文件都不能随空目录一起删掉。
#[tokio::test]
async fn source_cleanup_keeps_unfinished_files() {
    let (subtitles, temporary) = ([".ass".to_owned()], [".!QB".to_owned(), ".td".to_owned()]);
    for (left, removed) in [
        ("Season 1/S01E02.mkv.!qB", false),
        ("Season 1/S01E02.mkv.part", false),
        ("Season 1/S01E02.mkv.td", false),
        ("Season 1/S01E01.ass", false),
        ("Season 1/.S01E02.mkv.0123.mp-partial", false),
        ("Season 1/.mp-backup-0123", false),
        ("Season 1/info.nfo", true),
    ] {
        let dir = Dir::new("unfinished");
        let moved = dir.write("downloads/Show/Season 1/S01E01.mkv");
        let left = dir.write(&format!("downloads/Show/{left}"));
        let root = dir.0.join("downloads");
        let helper = library(Some(&root));
        let exts = media_exts();
        let (storage, _) = storage(0);
        let item = storage.get_item(&moved).await.unwrap().unwrap();
        std::fs::remove_file(&moved).unwrap();
        let deleter = MediaFileDeleter::new(&storage, &[], &helper, &exts)
            .keeping(&temporary)
            .keeping(&subtitles);
        assert_eq!(deleter.delete_media_file_with(&item, false).await, Ok(true));
        assert_eq!(!left.exists(), removed, "{}", left.display());
        assert!(root.exists());
    }
}
