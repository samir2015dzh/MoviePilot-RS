//! `contracts/storage/local.json` 直接模式回放（不经文件系统代理子进程；代理模式见
//! `crates/moviepilot/tests/storage_local.rs`）。

#[path = "common/local_replay.rs"]
mod local_replay;

use std::path::PathBuf;
use std::sync::Arc;

use mp_fsworker::{FsProxy, FsProxySettings};

#[tokio::test(flavor = "multi_thread")]
async fn local_storage_direct_mode() {
    let contract: serde_json::Value =
        serde_json::from_str(include_str!("../../../contracts/storage/local.json")).unwrap();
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
    local_replay::replay(
        &contract,
        "direct",
        &PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
        &make_fs,
    )
    .await;
}
