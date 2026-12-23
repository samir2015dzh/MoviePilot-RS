//! 复制残留的清理，不经文件系统代理子进程（经代理的见 `crates/moviepilot/tests/storage_local.rs`）。

#[path = "common/partials.rs"]
mod partials;

use std::path::PathBuf;
use std::sync::Arc;

use mp_fsworker::{FsProxy, FsProxySettings};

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
