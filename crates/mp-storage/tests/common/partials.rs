//! 复制残留的清理：正在写的不动，被打断留下的在下一次复制前清掉。直接复制与经文件系统代理子进程各跑一遍。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mp_fsworker::FsProxy;
use mp_runtime::progress::ProgressStore;
use mp_storage::{LocalHooks, LocalSettings, LocalStorage, TransferStops};
use rustix::fs::{CWD, FileType, Mode, mknodat};

const PATIENCE: Duration = Duration::from_secs(60);

fn storage(fs: FsProxy, ahead: f64) -> LocalStorage {
    LocalStorage::new(
        Arc::new(fs),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    )
    .with_hooks(LocalHooks {
        clock: Arc::new(move || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs_f64()
                + ahead
        }),
        ..LocalHooks::default()
    })
}

fn partials(directory: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".mp-partial"))
        .collect();
    found.sort();
    found
}

/// `make_fs` 给出每次用的文件系统代理。
pub async fn orphans_are_removed_and_running_copies_kept(
    root: &Path,
    make_fs: &dyn Fn() -> FsProxy,
) {
    let _ = std::fs::remove_dir_all(root);
    let library = root.join("library");
    std::fs::create_dir_all(&library).unwrap();
    // 命名管道当源文件：不关写的一端，复制就一直停在途中
    let source = root.join("source.mkv");
    mknodat(CWD, &source, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
    let running = storage(make_fs(), 0.0);
    let (from, to) = (source.clone(), library.join("正在复制.mkv"));
    let copy = tokio::spawn(async move { running.write_atomically(&from, &to, Some(false)).await });
    let opened = source.clone();
    let mut feed = tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(opened)
            .unwrap()
    })
    .await
    .unwrap();
    feed.write_all(b"half").unwrap();
    let until = Instant::now() + PATIENCE;
    while partials(&library).is_empty() {
        assert!(Instant::now() < until, "没有开始复制");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let busy = partials(&library);
    let orphan = library.join(".上次断电.mkv.0123456789abcdef0123456789abcdef.mp-partial");
    std::fs::write(&orphan, b"half").unwrap();

    // 刚写过的不动：可能刚建好、还没有来得及加锁
    storage(make_fs(), 0.0)
        .cleanup_stale_partials(&library)
        .await;
    assert_eq!(partials(&library).len(), 2);

    // 一小时以后：没有进程占着的清掉，正在写的还在
    let small = root.join("small.mkv");
    std::fs::write(&small, b"whole").unwrap();
    let later = storage(make_fs(), 3600.0);
    assert!(
        later
            .write_atomically(&small, &library.join("另一个.mkv"), Some(false))
            .await
    );
    assert_eq!(partials(&library), busy);

    feed.write_all(b" and rest").unwrap();
    drop(feed);
    assert!(copy.await.unwrap());
    assert_eq!(
        std::fs::read(library.join("正在复制.mkv")).unwrap(),
        b"half and rest"
    );
    assert_eq!(partials(&library), Vec::<PathBuf>::new());
    std::fs::remove_dir_all(root).unwrap();
}
