//! 复制残留的清理，不经文件系统代理子进程（经代理的见 `crates/moviepilot/tests/storage_local.rs`）。

#[path = "common/partials.rs"]
mod partials;

use std::path::PathBuf;
use std::sync::Arc;

use mp_fsworker::{FsProxy, FsProxySettings};
use mp_runtime::progress::ProgressStore;
use mp_storage::{LocalHooks, LocalSettings, LocalStorage, TransferStops};

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_copies_are_cleaned_up() {
    let make_fs = || {
        FsProxy::new(
            PathBuf::from("/nonexistent"),
            Vec::new(),
            Arc::new(|| FsProxySettings {
                enabled: false,
                ..FsProxySettings::default()
            }),
        )
    };
    let root = std::env::temp_dir().join(format!("mp-partials-{}", std::process::id()));
    partials::orphans_are_removed_and_running_copies_kept(&root, &make_fs).await;
}

/// 只有跨文件系统才降级为复制；挂载掉线、权限不足等其他错误直接失败，源文件留在原处、目标不出现。
#[tokio::test(flavor = "multi_thread")]
async fn moves_fall_back_to_copy_only_across_devices() {
    let root = std::env::temp_dir().join(format!("mp-move-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let library = root.join("library");
    std::fs::create_dir_all(&library).unwrap();
    // EXDEV、ESTALE、EIO、EACCES
    for (code, moved) in [(18, true), (116, false), (5, false), (13, false)] {
        let source = root.join(format!("{code}.mkv"));
        std::fs::write(&source, "movie").unwrap();
        let fs = FsProxy::new(
            PathBuf::from("/nonexistent"),
            Vec::new(),
            Arc::new(|| FsProxySettings {
                enabled: false,
                ..FsProxySettings::default()
            }),
        );
        let from = source.clone();
        let storage = LocalStorage::new(
            Arc::new(fs),
            Arc::new(LocalSettings::default),
            ProgressStore::new(),
            TransferStops::new(),
        )
        .with_hooks(LocalHooks {
            replace: Arc::new(move |src, dst| {
                if src == from {
                    return Err(std::io::Error::from_raw_os_error(code));
                }
                std::fs::rename(src, dst)
            }),
            ..LocalHooks::default()
        });
        let item = storage.get_item(&source).await.unwrap().unwrap();
        let name = source.file_name().unwrap();
        assert_eq!(storage.r#move(&item, &library, name).await, moved, "{code}");
        assert_eq!(source.exists(), !moved, "{code}");
        assert_eq!(library.join(name).exists(), moved, "{code}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

fn direct_storage(hooks: LocalHooks) -> LocalStorage {
    LocalStorage::new(
        Arc::new(FsProxy::new(
            PathBuf::from("/nonexistent"),
            Vec::new(),
            Arc::new(|| FsProxySettings {
                enabled: false,
                ..FsProxySettings::default()
            }),
        )),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    )
    .with_hooks(hooks)
}

/// 复制出来的大小与源文件不一致（读到一半就结束、源文件还在变化）时放弃，不把残缺文件放进媒体库。
#[tokio::test(flavor = "multi_thread")]
async fn incomplete_copies_are_rejected() {
    let root = std::env::temp_dir().join(format!("mp-short-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // procfs 文件报告的大小是 0，读出来却有内容。
    let source = PathBuf::from("/proc/version");
    let storage = direct_storage(LocalHooks::default());
    let item = storage.get_item(&source).await.unwrap().unwrap();
    assert!(!storage.copy(&item, &root, "a".as_ref(), None).await);
    assert!(!storage.r#move(&item, &root, "b".as_ref()).await);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    std::fs::remove_dir_all(&root).unwrap();
}

/// 目标写到磁盘失败时报错；文件系统不支持同步时放行。
#[tokio::test(flavor = "multi_thread")]
async fn sync_failures_are_reported() {
    // EIO、ENOSPC、EINVAL、ENOSYS、EOPNOTSUPP
    for (code, confirmed) in [(5, false), (28, false), (22, true), (38, true), (95, true)] {
        let storage = direct_storage(LocalHooks {
            sync: Arc::new(move |_| Err(std::io::Error::from_raw_os_error(code))),
            ..LocalHooks::default()
        });
        let result = storage.ensure_written("/tmp".as_ref()).await;
        assert_eq!(result.is_ok(), confirmed, "{code}");
    }
}

/// 目标位置中途出现了别的文件：不覆盖的复制与移动都失败，两边的文件都原样保留。
#[tokio::test(flavor = "multi_thread")]
async fn new_files_never_replace_existing_ones() {
    let root = std::env::temp_dir().join(format!("mp-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let library = root.join("library");
    std::fs::create_dir_all(&library).unwrap();
    let source = root.join("a.mkv");
    std::fs::write(&source, "new").unwrap();
    let storage = LocalStorage::new(
        Arc::new(FsProxy::new(
            PathBuf::from("/nonexistent"),
            Vec::new(),
            Arc::new(|| FsProxySettings {
                enabled: false,
                ..FsProxySettings::default()
            }),
        )),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    );
    let item = storage.get_item(&source).await.unwrap().unwrap();
    let (taken, free) = (library.join("taken.mkv"), library.join("free.mkv"));
    std::fs::write(&taken, "old").unwrap();
    assert!(
        !storage
            .copy_new(&item, &library, "taken.mkv".as_ref())
            .await
    );
    assert!(
        !storage
            .move_new(&item, &library, "taken.mkv".as_ref())
            .await
    );
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "old");
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "new");
    assert_eq!(
        std::fs::read_dir(&library).unwrap().count(),
        1,
        "不留临时文件"
    );
    assert!(storage.copy_new(&item, &library, "free.mkv".as_ref()).await);
    assert!(storage.r#move(&item, &library, "taken.mkv".as_ref()).await);
    assert_eq!(std::fs::read_to_string(&free).unwrap(), "new");
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "new");
    std::fs::remove_dir_all(&root).unwrap();
}

/// 同一个文件系统优先写时复制，文件名接近长度上限时也一样；不支持时退回普通复制。
#[tokio::test(flavor = "multi_thread")]
async fn copies_within_one_filesystem_try_to_clone_first() {
    let root = std::env::temp_dir().join(format!("mp-clone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let library = root.join("library");
    std::fs::create_dir_all(&library).unwrap();
    let source = root.join("source.mkv");
    std::fs::write(&source, "movie").unwrap();
    for supported in [true, false] {
        let clones = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&clones);
        let storage = direct_storage(LocalHooks {
            reflink: Arc::new(move |from, to| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if !supported {
                    return Err("不支持".to_owned());
                }
                let copied = std::fs::copy(from, to);
                copied.map(|_| ()).map_err(|e| e.to_string())
            }),
            ..LocalHooks::default()
        });
        let name = format!("{supported}-{}.mkv", "a".repeat(240));
        let item = storage.get_item(&source).await.unwrap().unwrap();
        assert!(storage.copy(&item, &library, name.as_ref(), None).await);
        assert_eq!(clones.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(library.join(&name)).unwrap(), b"movie");
    }
    assert_eq!(
        std::fs::read_dir(&library).unwrap().count(),
        2,
        "不留临时文件"
    );
    std::fs::remove_dir_all(&root).unwrap();
}
