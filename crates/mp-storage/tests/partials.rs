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
