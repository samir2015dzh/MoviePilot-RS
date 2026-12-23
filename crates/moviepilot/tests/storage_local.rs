//! `contracts/storage/local.json` 代理模式回放：文件状态、删除、改名与复制经 `moviepilot fsworker`
//! 子进程执行（直接模式见 `crates/mp-storage/tests/contract_local.rs`）。

#[path = "../../mp-storage/tests/common/local_replay.rs"]
mod local_replay;
#[path = "../../mp-storage/tests/common/partials.rs"]
mod partials;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use mp_fsworker::{FsProxy, FsProxySettings};

fn make_fs() -> FsProxy {
    FsProxy::new(
        PathBuf::from(env!("CARGO_BIN_EXE_moviepilot")),
        vec![OsString::from("fsworker")],
        Arc::new(|| FsProxySettings {
            enabled: true,
            timeout: 10.0,
            stall_timeout: 30.0,
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_copies_are_cleaned_up_through_the_worker() {
    let root = std::env::temp_dir().join(format!("mp-partials-proxy-{}", std::process::id()));
    partials::orphans_are_removed_and_running_copies_kept(&root, &make_fs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_storage_proxy_mode() {
    let contract: serde_json::Value =
        serde_json::from_str(include_str!("../../../contracts/storage/local.json")).unwrap();
    local_replay::replay(
        &contract,
        "proxy",
        &PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
        &make_fs,
    )
    .await;
}
