//! 站点资源包的后台检查、下载、待安装状态与安装（Python `app/adapters/system/update.py` 的
//! `SiteResourceUpdateManager`）。
//!
//! 状态持久化在 `TEMP_PATH/site-resource-update/`（`state.json`、`prepared.json`、`install.json`、
//! `resources/`），与 Python 版同一位置、同一格式，切换后可以接着用。
//!
//! # 与 Python 版的差异
//!
//! - Python 写下安装意图后重启整个服务，由重启流程在服务拉起前替换资源目录。Rust 版不重启主进程：确认安装后在
//!   后台把资源包装进暂存副本，先用暂存副本拉起一个试运行的辅助进程自检（加载扩展、读版本与索引数），自检通过才
//!   整体切换资源目录并重启常驻辅助进程；自检失败不替换旧版，状态记为失败并保留下载包（[`Trial`]）。
//! - 平台（Python ABI 标签、系统、架构）取自辅助进程使用的解释器，而不是主进程自身。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use crate::fetch::{ResourceConfig, ResourceError, ResourceFetcher, ResourcePlatform};
use crate::transport::BoxFuture;
use crate::version;

/// 持久化的状态字段（顺序同 Python `SiteResourceUpdateItem`）。
const PERSISTED: [&str; 10] = [
    "state",
    "version",
    "auth_version",
    "indexer_version",
    "checked_at",
    "downloaded_bytes",
    "total_bytes",
    "error",
    "can_update",
    "can_install",
];
/// 下载中或等待确认安装：检查不得覆盖。
const PENDING: [&str; 3] = ["downloading", "ready", "installing"];
const NATIVE_SUFFIXES: [&str; 3] = ["so", "pyd", "dylib"];

/// 当前已加载的（认证, 索引）资源版本；资源不可用时为 `("0", "0")`。
pub type VersionSource = Arc<dyn Fn() -> (String, String) + Send + Sync>;
/// 请求时读取的配置。
pub type ConfigSource = Arc<dyn Fn() -> ResourceConfig + Send + Sync>;
/// 辅助进程的平台（只探测一次）。
pub type PlatformSource =
    Arc<dyn Fn() -> BoxFuture<'static, Result<ResourcePlatform, String>> + Send + Sync>;
/// 安装前的自检：对装好资源包的暂存目录试运行辅助进程，失败返回原因。
pub type Trial<'a> = &'a (dyn Fn(PathBuf) -> BoxFuture<'static, Result<(), String>> + Send + Sync);

type State = Map<String, Value>;

fn now() -> String {
    mp_runtime::clock::utc_isoformat(jiff::Timestamp::now())
}

fn default_state() -> State {
    let Value::Object(map) = json!({"state": "idle", "downloaded_bytes": 0, "total_bytes": 0})
    else {
        unreachable!()
    };
    map
}

fn text(state: &State, key: &str) -> Option<String> {
    match state.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

fn int(state: &State, key: &str) -> i64 {
    match state.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn flag(state: &State, key: &str) -> bool {
    match state.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => matches!(s.as_str(), "true" | "True" | "1" | "yes" | "on"),
        _ => false,
    }
}

/// `_progress`：0 到 100 的整数进度。
fn progress(downloaded: i64, total: i64) -> i64 {
    let downloaded = downloaded.max(0);
    let total = total.max(0);
    if total == 0 {
        return 0;
    }
    i64::try_from((i128::from(downloaded) * 100 / i128::from(total)).min(100)).unwrap_or(100)
}

fn opt(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

/// 状态条目（Python `SiteResourceUpdateItem` 的字段与顺序）。
fn item(state: &State, versions: &(String, String)) -> Value {
    let downloaded = int(state, "downloaded_bytes");
    let total = int(state, "total_bytes");
    json!({
        "type": "resources",
        "state": text(state, "state").unwrap_or_else(|| "idle".into()),
        "current_auth_version": versions.0,
        "current_indexer_version": versions.1,
        "version": opt(text(state, "version")),
        "auth_version": opt(text(state, "auth_version")),
        "indexer_version": opt(text(state, "indexer_version")),
        "checked_at": opt(text(state, "checked_at")),
        "downloaded_bytes": downloaded,
        "total_bytes": total,
        "progress": progress(downloaded, total),
        "error": opt(text(state, "error")),
        "can_update": flag(state, "can_update"),
        "can_install": flag(state, "can_install"),
    })
}

fn persisted(state: &State, versions: &(String, String)) -> State {
    let Value::Object(full) = item(state, versions) else {
        unreachable!()
    };
    PERSISTED
        .iter()
        .map(|key| ((*key).to_owned(), full[*key].clone()))
        .collect()
}

fn sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}

/// `json.dumps(payload, ensure_ascii=False, indent=2)` 原子写入。
fn write_json(path: &Path, payload: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp.{}", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let text = serde_json::to_string_pretty(payload).map_err(std::io::Error::other)?;
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

fn read_json(path: &Path) -> Option<State> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn read_json_required(path: &Path) -> Result<State, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    match serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())? {
        Value::Object(map) => Ok(map),
        _ => Err("站点资源更新清单格式无效".into()),
    }
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `shutil.copytree(src, dst, symlinks=True)`。
fn copy_tree(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let to = target.join(entry.file_name());
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &to)?;
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

struct Inner {
    root: PathBuf,
    site_dir: PathBuf,
    fetcher: ResourceFetcher,
    config: ConfigSource,
    versions: VersionSource,
    platform: PlatformSource,
    probed: OnceCell<ResourcePlatform>,
    lock: Mutex<()>,
    download_active: AtomicBool,
    update_info: Mutex<Option<((String, String), Value)>>,
    download: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// 站点资源包更新状态管理。克隆共享同一份状态。
#[derive(Clone)]
pub struct UpdateManager {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for UpdateManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateManager")
            .field("root", &self.inner.root)
            .field("site_dir", &self.inner.site_dir)
            .finish_non_exhaustive()
    }
}

impl UpdateManager {
    /// `temp_path` 为 `TEMP_PATH`（状态放在其下的 `site-resource-update/`），`site_dir` 为站点资源目录。
    #[must_use]
    pub fn new(
        temp_path: &Path,
        site_dir: PathBuf,
        fetcher: ResourceFetcher,
        config: ConfigSource,
        versions: VersionSource,
        platform: PlatformSource,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                root: temp_path.join("site-resource-update"),
                site_dir,
                fetcher,
                config,
                versions,
                platform,
                probed: OnceCell::new(),
                lock: Mutex::new(()),
                download_active: AtomicBool::new(false),
                update_info: Mutex::new(None),
                download: Mutex::new(None),
            }),
        }
    }

    /// 站点资源目录。
    #[must_use]
    pub fn site_dir(&self) -> &Path {
        &self.inner.site_dir
    }

    fn state_file(&self) -> PathBuf {
        self.inner.root.join("state.json")
    }
    fn prepared_file(&self) -> PathBuf {
        self.inner.root.join("prepared.json")
    }
    fn install_file(&self) -> PathBuf {
        self.inner.root.join("install.json")
    }
    fn download_dir(&self) -> PathBuf {
        self.inner.root.join("resources")
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.inner
            .lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn versions(&self) -> (String, String) {
        (self.inner.versions)()
    }

    async fn platform(&self) -> Result<ResourcePlatform, String> {
        self.inner
            .probed
            .get_or_try_init(|| (self.inner.platform)())
            .await
            .cloned()
    }

    async fn needed(&self) -> Result<Vec<String>, String> {
        let config = (self.inner.config)();
        Ok(self.platform().await?.needed_files(&config.version_flag))
    }

    fn read_state(&self) -> State {
        let mut state = default_state();
        if let Some(loaded) = read_json(&self.state_file()) {
            for key in PERSISTED {
                if let Some(value) = loaded.get(key) {
                    state.insert(key.into(), value.clone());
                }
            }
        }
        state
    }

    fn persist_state(&self, state: &State) -> State {
        let validated = persisted(state, &self.versions());
        if let Err(error) = write_json(&self.state_file(), &Value::Object(validated.clone())) {
            tracing::error!("写入站点资源更新状态失败：{error}");
        }
        validated
    }

    fn write_state(&self, changes: &Value) -> State {
        let _guard = self.guard();
        self.write_state_locked(changes)
    }

    fn write_state_locked(&self, changes: &Value) -> State {
        let mut state = self.read_state();
        if let Value::Object(changes) = changes {
            for (key, value) in changes {
                state.insert(key.clone(), value.clone());
            }
        }
        self.persist_state(&state)
    }

    /// 对外状态快照（`to_status(get_status())`）：自动更新开关实时读取，条目只有站点资源一项。
    pub async fn status(&self) -> Value {
        let item = self.get_status().await;
        json!({"auto_update_resource": (self.inner.config)().auto_update, "updates": [item]})
    }

    /// `get_status`：收敛中断的下载与已生效的安装后返回条目。
    pub async fn get_status(&self) -> Value {
        let needed = self.needed().await.ok();
        let _guard = self.guard();
        self.get_status_locked(needed.as_deref())
    }

    fn get_status_locked(&self, needed: Option<&[String]>) -> Value {
        let versions = self.versions();
        let mut state = self.read_state();
        let mut changed = false;
        let current = text(&state, "state").unwrap_or_default();
        if current == "downloading" && !self.inner.download_active.load(Ordering::SeqCst) {
            for (key, value) in [
                ("state", json!("failed")),
                ("error", json!("站点资源包下载因服务重启而中断，请重试")),
                ("can_update", json!(true)),
                ("can_install", json!(false)),
            ] {
                state.insert(key.into(), value);
            }
            changed = true;
        } else if ["available", "ready", "installing", "failed"].contains(&current.as_str())
            && install_applied(&state, &versions)
        {
            if current != "installing" {
                self.discard_prepared();
            }
            state = default_state();
            changed = true;
        }
        if text(&state, "state").as_deref() == Some("available") {
            changed = self.restore_prepared(&mut state, needed) || changed;
        }
        if changed {
            self.persist_state(&state);
        }
        item(&state, &versions)
    }

    fn restore_prepared(&self, state: &mut State, needed: Option<&[String]>) -> bool {
        let prepared = read_json(&self.prepared_file()).unwrap_or_default();
        let Some(version) = text(state, "version").filter(|v| !v.is_empty()) else {
            return false;
        };
        if prepared.get("package_version").and_then(Value::as_str) != Some(version.as_str()) {
            return false;
        }
        if self.validate_manifest(&prepared, needed).is_err() {
            return false;
        }
        let mut size = 0i64;
        for file in prepared["files"].as_array().into_iter().flatten() {
            let path = file.get("path").and_then(Value::as_str).unwrap_or_default();
            match std::fs::metadata(path) {
                Ok(meta) => size += i64::try_from(meta.len()).unwrap_or(i64::MAX),
                Err(_) => return false,
            }
        }
        for (key, value) in [
            ("state", json!("ready")),
            ("downloaded_bytes", json!(size)),
            ("total_bytes", json!(size)),
            ("error", Value::Null),
            ("can_update", json!(false)),
            ("can_install", json!(true)),
        ] {
            state.insert(key.into(), value);
        }
        true
    }

    /// `check_scheduled`：按实时开关检查（定时任务 `system_update_check`）。
    pub async fn check_scheduled(&self) -> Value {
        if (self.inner.config)().auto_update {
            self.check(false).await;
        }
        self.get_status().await
    }

    /// `check`：检查最新资源包；下载中或待安装时跳过，手动检查（`refresh_ready`）可刷新已就绪的旧包。
    pub async fn check(&self, refresh_ready: bool) -> Value {
        let current = self.get_status().await;
        let state = current["state"].as_str().unwrap_or_default().to_owned();
        if PENDING.contains(&state.as_str()) && !(refresh_ready && state == "ready") {
            return current;
        }
        let ready_version = (state == "ready")
            .then(|| current["version"].as_str().map(str::to_owned))
            .flatten();
        if let Err(error) = self.check_inner(ready_version.as_deref()).await {
            tracing::warn!("检查站点资源更新失败：{error}");
            let needed = self.needed().await.ok();
            self.write_check_result(
                None,
                needed.as_deref(),
                &json!({
                    "state": "idle", "checked_at": now(),
                    "error": format!("检查站点资源更新失败：{error}"),
                    "can_update": false, "can_install": false,
                }),
            );
        }
        self.get_status().await
    }

    async fn check_inner(&self, ready_version: Option<&str>) -> Result<(), ResourceError> {
        let versions = self.versions();
        let config = (self.inner.config)();
        let platform = self.platform().await.map_err(ResourceError)?;
        let info = self
            .inner
            .fetcher
            .get_update_info(&config, &platform, (&versions.0, &versions.1))
            .await?;
        let needed = platform.needed_files(&config.version_flag);
        let empty = Value::Null;
        let resource = info.as_ref().unwrap_or(&empty);
        let field = |key: &str| match resource.get(key) {
            Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::Null,
        };
        let accepted = self.write_check_result(
            ready_version,
            Some(&needed),
            &json!({
                "state": if info.is_some() { "available" } else { "idle" },
                "version": field("package_version"),
                "auth_version": resource.get("auth_version").cloned().unwrap_or(Value::Null),
                "indexer_version": resource.get("indexer_version").cloned().unwrap_or(Value::Null),
                "checked_at": now(),
                "downloaded_bytes": 0, "total_bytes": 0, "error": Value::Null,
                "can_update": info.is_some(), "can_install": false,
            }),
        );
        if accepted {
            *self
                .inner
                .update_info
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = info.map(|info| (versions, info));
        }
        Ok(())
    }

    /// `_write_check_result`：只允许更新的检查结果替换开始时的待安装资源包。
    fn write_check_result(
        &self,
        ready_version: Option<&str>,
        needed: Option<&[String]>,
        changes: &Value,
    ) -> bool {
        let _guard = self.guard();
        let current = self.get_status_locked(needed);
        let state = current["state"].as_str().unwrap_or_default();
        if PENDING.contains(&state) {
            let accept = state == "ready"
                && ready_version.is_some_and(|ready| !ready.is_empty())
                && current["version"].as_str() == ready_version
                && changes["state"] == "available"
                && version::newer(
                    changes["version"].as_str().unwrap_or_default(),
                    ready_version.unwrap_or_default(),
                );
            if !accept {
                return false;
            }
            self.discard_prepared();
        }
        self.write_state_locked(changes);
        true
    }

    /// `start_download`：刷新一次清单后在后台下载，立即返回当前状态。
    pub async fn start_download(&self) -> Value {
        let status = self.get_status().await;
        if self.inner.download_active.load(Ordering::SeqCst) || status["state"] == "installing" {
            return status;
        }
        let status = self.check(false).await;
        if status["state"] != "available" {
            return status;
        }
        if self.inner.download_active.swap(true, Ordering::SeqCst) {
            return self.get_status().await;
        }
        self.discard_prepared();
        self.write_state(&json!({
            "state": "downloading", "downloaded_bytes": 0, "total_bytes": 0, "error": Value::Null,
            "can_update": false, "can_install": false,
        }));
        let this = self.clone();
        let handle = tokio::spawn(async move {
            if let Err(error) = this.download_files().await {
                tracing::error!("下载站点资源更新包失败：{error}");
                this.write_state(&json!({
                    "state": "failed", "error": format!("下载站点资源更新包失败：{error}"),
                    "can_update": true, "can_install": false,
                }));
            }
            this.inner.download_active.store(false, Ordering::SeqCst);
        });
        *self
            .inner
            .download
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(handle);
        self.get_status().await
    }

    /// 等待后台下载结束（测试与停机用）。
    pub async fn wait_download(&self) {
        let handle = self
            .inner
            .download
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    async fn download_files(&self) -> Result<(), ResourceError> {
        let versions = self.versions();
        let config = (self.inner.config)();
        let platform = self.platform().await.map_err(ResourceError)?;
        let target = {
            let _guard = self.guard();
            self.read_state()
        };
        let cached = self
            .inner
            .update_info
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let matches = |info: &Value| {
            [
                ("package_version", "version"),
                ("auth_version", "auth_version"),
                ("indexer_version", "indexer_version"),
            ]
            .iter()
            .all(|(info_key, state_key)| {
                info.get(*info_key).unwrap_or(&Value::Null)
                    == target.get(*state_key).unwrap_or(&Value::Null)
            })
        };
        let info = match cached {
            Some((cached_versions, info)) if cached_versions == versions && matches(&info) => {
                Some(info)
            }
            _ => {
                self.inner
                    .fetcher
                    .get_update_info(&config, &platform, (&versions.0, &versions.1))
                    .await?
            }
        };
        let Some(info) = info else {
            return Err(ResourceError("站点资源已是最新版本".into()));
        };
        let files = self
            .inner
            .fetcher
            .get_download_files(&config, &info)
            .await?;
        let total: i64 = files
            .iter()
            .map(|f| f.get("size").and_then(Value::as_i64).unwrap_or(0))
            .sum();
        self.write_state(&json!({"total_bytes": total}));
        let downloaded = Mutex::new(0i64);
        let on_progress = |delta: i64, _file_total: i64| {
            let mut value = downloaded.lock().unwrap_or_else(PoisonError::into_inner);
            *value += delta;
            self.write_state(&json!({"downloaded_bytes": *value, "total_bytes": total}));
        };
        let prepared = self
            .inner
            .fetcher
            .download_files(&config, &files, &self.download_dir(), &on_progress)
            .await?;
        write_json(
            &self.prepared_file(),
            &json!({
                "package_version": info.get("package_version").cloned().unwrap_or(Value::Null),
                "files": prepared, "prepared_at": now(),
            }),
        )
        .map_err(|e| ResourceError(format!("写入资源包清单失败：{e}")))?;
        let downloaded = *downloaded.lock().unwrap_or_else(PoisonError::into_inner);
        let version = match info.get("package_version") {
            Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::Null,
        };
        self.write_state(&json!({
            "state": "ready", "version": version,
            "auth_version": info.get("auth_version").cloned().unwrap_or(Value::Null),
            "indexer_version": info.get("indexer_version").cloned().unwrap_or(Value::Null),
            "downloaded_bytes": downloaded, "total_bytes": total.max(downloaded), "error": Value::Null,
            "can_update": false, "can_install": true,
        }));
        tracing::info!("站点资源包已下载完成，等待用户确认安装");
        Ok(())
    }

    /// `request_install`：校验资源包后原子写入安装意图，状态记为安装中。
    pub async fn request_install(&self) -> (bool, String) {
        let needed = self.needed().await.ok();
        let _guard = self.guard();
        if self.inner.download_active.load(Ordering::SeqCst) {
            return (false, "站点资源包仍在下载，请等待下载完成".into());
        }
        let status = self.get_status_locked(needed.as_deref());
        if status["state"] != "ready" {
            return (false, "站点资源包尚未下载完成".into());
        }
        let result = read_json_required(&self.prepared_file()).and_then(|prepared| {
            self.validate_manifest(&prepared, needed.as_deref())?;
            let mut temporary = self.install_file().into_os_string();
            temporary.push(format!(".tmp.{}", std::process::id()));
            let temporary = PathBuf::from(temporary);
            let text = serde_json::to_string_pretty(&Value::Object(prepared))
                .map_err(|e| e.to_string())?;
            std::fs::write(&temporary, text).map_err(|e| e.to_string())?;
            self.write_state_locked(
                &json!({"state": "installing", "can_install": false, "error": Value::Null}),
            );
            std::fs::rename(&temporary, self.install_file()).map_err(|e| {
                let _ = std::fs::remove_file(&temporary);
                e.to_string()
            })
        });
        match result {
            Ok(()) => (true, "站点资源包已就绪，正在重启安装".into()),
            Err(error) => {
                self.write_state_locked(&json!({
                    "state": "failed", "error": error, "can_update": true, "can_install": false,
                }));
                (false, error)
            }
        }
    }

    /// `cancel_install`：撤销安装意图，状态回到可安装。
    pub fn cancel_install(&self, reason: &str) {
        let _guard = self.guard();
        let _ = std::fs::remove_file(self.install_file());
        if text(&self.read_state(), "state").as_deref() == Some("installing") {
            self.write_state_locked(&json!({
                "state": "ready", "error": reason, "can_update": false, "can_install": true,
            }));
        }
    }

    /// `has_pending_install`：是否有待消费的安装意图。
    #[must_use]
    pub fn has_pending_install(&self) -> bool {
        self.install_file().is_file()
    }

    /// `apply_prepared_update`：把已确认的资源包替换进站点资源目录；`trial` 先对暂存副本自检，失败不替换旧版。
    pub async fn apply_prepared_update(&self, trial: Trial<'_>) -> (bool, String) {
        let needed = self.needed().await.ok();
        let staged = {
            let _guard = self.guard();
            read_json_required(&self.install_file()).and_then(|prepared| {
                self.validate_manifest(&prepared, needed.as_deref())?;
                self.stage(&prepared).map_err(|e| e.to_string())
            })
        };
        let result = match staged {
            Ok(stage) => {
                let checked = trial(stage.site.clone()).await;
                let _guard = self.guard();
                match checked {
                    Ok(()) => self.swap(&stage).map_err(|e| e.to_string()),
                    Err(reason) => Err(format!("站点资源包自检失败：{reason}")),
                }
                .inspect_err(|_| {
                    let _ = remove_path(&stage.dir);
                })
            }
            Err(error) => Err(error),
        };
        let _guard = self.guard();
        if let Err(error) = result {
            let message = format!("站点资源包安装失败：{error}");
            tracing::error!("{message}");
            if let Err(e) = std::fs::remove_file(self.install_file())
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("清理站点资源安装清单失败：{e}");
            }
            self.write_state_locked(&json!({
                "state": "failed", "error": message, "can_update": true, "can_install": false,
            }));
            return (false, message);
        }
        self.discard_prepared();
        if let Err(e) = std::fs::remove_file(self.install_file())
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("站点资源已安装，但清理下载清单失败：{e}");
        }
        (true, "站点资源包已安装".into())
    }

    /// 记录安装后辅助进程未能用新资源启动（Rust 版独有：资源目录已替换）。
    pub fn mark_install_failed(&self, message: &str) {
        self.write_state(&json!({
            "state": "failed", "error": message, "can_update": true, "can_install": false,
        }));
    }

    /// 在站点资源目录旁建暂存副本：去掉旧的原生扩展，放入资源包文件。
    fn stage(&self, prepared: &State) -> std::io::Result<Stage> {
        let site_dir = &self.inner.site_dir;
        let parent = site_dir.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let dir = parent.join(format!(
            ".moviepilot-resource-update-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        remove_path(&dir)?;
        let stage = dir.join("site");
        if site_dir.is_dir() {
            copy_tree(site_dir, &stage)
        } else {
            std::fs::create_dir_all(&stage)
        }
        .inspect_err(|_| {
            let _ = remove_path(&dir);
        })?;
        let result = (|| {
            for entry in std::fs::read_dir(&stage)? {
                let path = entry?.path();
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                let native = path
                    .extension()
                    .is_some_and(|ext| NATIVE_SUFFIXES.iter().any(|s| ext == *s));
                if path.is_file() && native && name.is_some_and(|n| n.starts_with("sites.")) {
                    std::fs::remove_file(&path)?;
                }
            }
            for file in prepared["files"].as_array().into_iter().flatten() {
                let name = file.get("name").and_then(Value::as_str).unwrap_or_default();
                if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                    return Err(std::io::Error::other("站点资源文件名不安全"));
                }
                let source = file.get("path").and_then(Value::as_str).unwrap_or_default();
                std::fs::copy(source, stage.join(name))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = remove_path(&dir);
            return Err(error);
        }
        Ok(Stage { dir, site: stage })
    }

    /// 整体切换站点资源目录，失败时恢复旧目录。
    fn swap(&self, stage: &Stage) -> std::io::Result<()> {
        let site_dir = &self.inner.site_dir;
        let backup = site_dir.with_file_name(format!(
            "{}.__prepared_previous__",
            site_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        remove_path(&backup)?;
        if std::fs::symlink_metadata(site_dir).is_ok() {
            copy_tree(site_dir, &backup)?;
        }
        let swapped = remove_path(site_dir).and_then(|()| std::fs::rename(&stage.site, site_dir));
        if let Err(error) = swapped {
            if backup.exists() {
                let _ = remove_path(site_dir);
                let _ = std::fs::rename(&backup, site_dir);
            }
            let _ = remove_path(&stage.dir);
            return Err(error);
        }
        let _ = remove_path(&backup);
        let _ = remove_path(&stage.dir);
        Ok(())
    }

    fn discard_prepared(&self) {
        let _ = std::fs::remove_file(self.prepared_file());
        if let Ok(entries) = std::fs::read_dir(self.download_dir()) {
            for entry in entries.flatten() {
                if entry.path().is_file() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    /// `_validate_manifest`：当前平台的完整文件集合，文件只来自暂存目录且摘要一致。
    fn validate_manifest(&self, prepared: &State, needed: Option<&[String]>) -> Result<(), String> {
        let Some(Value::Array(files)) = prepared.get("files") else {
            return Err("站点资源更新清单为空".into());
        };
        if files.is_empty() {
            return Err("站点资源更新清单为空".into());
        }
        if !files.iter().all(Value::is_object) {
            return Err("站点资源更新清单格式无效".into());
        }
        let mut expected: Vec<&str> = needed
            .unwrap_or_default()
            .iter()
            .map(String::as_str)
            .collect();
        expected.sort_unstable();
        expected.dedup();
        let mut actual: Vec<&str> = files
            .iter()
            .map(|f| f.get("name").and_then(Value::as_str).unwrap_or_default())
            .collect();
        actual.sort_unstable();
        actual.dedup();
        if needed.is_none() || files.len() != expected.len() || actual != expected {
            return Err("站点资源更新清单不是当前平台的完整资源包".into());
        }
        let root =
            std::fs::canonicalize(&self.inner.root).unwrap_or_else(|_| self.inner.root.clone());
        for file in files {
            let path = PathBuf::from(file.get("path").and_then(Value::as_str).unwrap_or_default());
            let resolved = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !resolved.starts_with(&root) {
                return Err("站点资源文件路径不安全".into());
            }
            let name = file.get("name").and_then(Value::as_str).unwrap_or_default();
            if !path.is_file()
                || sha256(&path).ok().as_deref() != file.get("sha256").and_then(Value::as_str)
            {
                return Err(format!("站点资源文件校验失败：{name}"));
            }
        }
        Ok(())
    }
}

struct Stage {
    /// 暂存根目录（安装后删除）
    dir: PathBuf,
    /// 装好资源包的站点资源目录副本
    site: PathBuf,
}

/// `_is_install_applied`：已加载版本是否达到安装目标。
fn install_applied(state: &State, versions: &(String, String)) -> bool {
    let mut checks = Vec::new();
    if let Some(target) = text(state, "auth_version").filter(|v| !v.is_empty()) {
        checks.push(version::at_least(&versions.0, &target));
    }
    if let Some(target) = text(state, "indexer_version").filter(|v| !v.is_empty()) {
        checks.push(version::at_least(&versions.1, &target));
    }
    !checks.is_empty() && checks.iter().all(|ok| *ok)
}
