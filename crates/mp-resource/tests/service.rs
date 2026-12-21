//! 用合成扩展（`tests/fixtures/fake_sites.py`）驱动真实辅助进程，验证站点资源服务：
//!
//! - 辅助进程就绪后按存储的认证参数做启动认证，认证等级缓存升到 2；
//! - 确认安装后先用暂存副本试运行，通过后替换资源目录、重启辅助进程，新进程重新认证，状态回到空闲；
//! - 新资源包自检失败（扩展无法加载）时不替换旧版，常驻辅助进程继续用旧资源。
//!
//! 需要 `python3`（3.11 以上；可用 `MP_SITEBRIDGE_TEST_PYTHON` 指定）。网络请求都由替身应答。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_resource::service::{AuthContext, SiteResourcesSettings};
use mp_resource::transport::{
    BoxFuture, ByteStream, FailureKind, FetchedResponse, ResourceRequest, ResourceTransport,
    TransportFailure,
};
use mp_resource::{
    ResourceConfig, ResourceFetcher, ResourcePlatform, SiteResources, UpdateManager,
};
use mp_sitebridge::{
    HostError, HostServices, HttpRequest, HttpResponse, SiteBridgeSettings, SiteOperReply,
};
use serde_json::{Map, Value, json};

static DIRS: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mprs-{}-{}",
            std::process::id(),
            DIRS.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn python() -> PathBuf {
    std::env::var_os("MP_SITEBRIDGE_TEST_PYTHON").map_or_else(|| "python3".into(), PathBuf::from)
}

struct Host;

impl HostServices for Host {
    fn config(&self, _name: &str) -> Option<Value> {
        None
    }
    fn site_oper<'a>(
        &'a self,
        _method: &'a str,
        _args: &'a [Value],
        _kwargs: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<SiteOperReply, HostError>> {
        Box::pin(async { Ok(SiteOperReply::Sites(Vec::new())) })
    }
    fn http(&self, _request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, HostError>> {
        Box::pin(async { Err(HostError::unsupported("http")) })
    }
}

struct Context;

impl AuthContext for Context {
    fn stored_params(&self) -> BoxFuture<'_, Value> {
        Box::pin(async { json!({"site": "alpha", "params": {"uid": "42"}}) })
    }
    fn auth_site(&self) -> String {
        String::new()
    }
    fn site_link(&self) -> String {
        String::new()
    }
}

/// 清单、目录 API 与下载都由内存里的文件应答。
struct Transport {
    files: Vec<(String, Vec<u8>, String)>,
}

const BASE: &str =
    "https://raw.githubusercontent.com/jxxghp/MoviePilot-Resources/main/resources.v3/";

struct Bytes(Option<Vec<u8>>);

impl ByteStream for Bytes {
    fn status(&self) -> u16 {
        200
    }
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportFailure>> {
        Box::pin(async { Ok(self.0.take()) })
    }
}

impl ResourceTransport for Transport {
    fn get(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<FetchedResponse, TransportFailure>> {
        Box::pin(async move {
            let body = if request.url.ends_with("package.v3.json") {
                let resources: Map<String, Value> = self
                    .files
                    .iter()
                    .map(|(name, _, version)| {
                        let kind = if name.contains(".bin") { "sites" } else { "auth" };
                        (
                            name.clone(),
                            json!({"type": kind, "version": version, "target": "app/application/site"}),
                        )
                    })
                    .collect();
                json!({"version": "9.9", "resources": resources})
            } else {
                Value::Array(
                    self.files
                        .iter()
                        .map(|(name, data, _)| {
                            json!({"name": name, "size": data.len(), "download_url": format!("{BASE}{name}")})
                        })
                        .collect(),
                )
            };
            Ok(FetchedResponse {
                status: 200,
                body: body.to_string().into_bytes(),
            })
        })
    }

    fn stream(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<Box<dyn ByteStream>, TransportFailure>> {
        Box::pin(async move {
            let name = request.url.trim_start_matches(BASE);
            let data = self
                .files
                .iter()
                .find(|(n, _, _)| n == name)
                .map(|(_, d, _)| d.clone())
                .ok_or_else(|| TransportFailure::new(FailureKind::Other, "InvalidURL", name))?;
            Ok(Box::new(Bytes(Some(data))) as Box<dyn ByteStream>)
        })
    }
}

struct Fixture {
    _tmp: TempDir,
    site_dir: PathBuf,
    resources: SiteResources,
}

fn fixture(platform: ResourcePlatform, native: Vec<u8>) -> Fixture {
    let tmp = TempDir::new();
    let site_dir = tmp.0.join("site");
    std::fs::create_dir_all(&site_dir).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_sites.py"),
        site_dir.join("sites.py"),
    )
    .unwrap();
    std::fs::write(site_dir.join("user.sites.v3.bin"), "1.0").unwrap();
    let mut bridge = SiteBridgeSettings::new(python(), tmp.0.join("helper"), site_dir.clone());
    bridge.socket_dir.clone_from(&tmp.0);
    bridge.allow_source_extension = true;
    bridge.start_timeout = Duration::from_secs(20);
    bridge.call_timeout = Duration::from_secs(10);
    bridge.restart_backoff = (Duration::from_millis(100), Duration::from_millis(400));
    let resources = SiteResources::start(
        SiteResourcesSettings {
            bridge,
            temp_path: tmp.0.join("temp"),
        },
        Arc::new(Host),
        Arc::new(Context),
    );
    let files = vec![
        (
            "user.sites.v3.bin".to_owned(),
            b"2.0".to_vec(),
            "2.0".to_owned(),
        ),
        (
            platform.needed_files("v3")[1].clone(),
            native,
            "1.0".to_owned(),
        ),
    ];
    let manager = UpdateManager::new(
        &tmp.0.join("temp"),
        site_dir.clone(),
        ResourceFetcher::new(
            Arc::new(Transport { files }),
            Arc::new(|_| Box::pin(async {})),
        ),
        Arc::new(|| ResourceConfig {
            auto_update: true,
            version_flag: "v3".into(),
            ..ResourceConfig::default()
        }),
        resources.versions_source(),
        Arc::new(move || {
            let platform = platform.clone();
            Box::pin(async move { Ok(platform) })
        }),
    );
    resources.set_update_manager(manager);
    Fixture {
        _tmp: tmp,
        site_dir,
        resources,
    }
}

async fn wait_for(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("等待超时：{what}");
}

fn not_loadable_platform() -> ResourcePlatform {
    // ABI 标签与测试解释器不同：资源包里的原生扩展不会被加载，辅助进程继续用 sites.py
    ResourcePlatform {
        python_tag: "cp399".into(),
        system: "linux".into(),
        machine: "x86_64".into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_auth_and_install_restart_helper() {
    let fx = fixture(not_loadable_platform(), b"native".to_vec());
    let resources = fx.resources.clone();
    wait_for("启动认证", async || resources.auth_level() == 2).await;
    assert_eq!(resources.versions(), ("1.0".into(), "1.0".into()));
    // 认证后才有索引定义
    let indexer = resources.indexer("alpha.test").await.unwrap();
    assert_eq!(indexer["id"], "alpha");

    let manager = resources.update_manager().unwrap();
    manager.start_download().await;
    manager.wait_download().await;
    assert_eq!(manager.get_status().await["state"], "ready");
    let (ok, message) = resources.install().await;
    assert!(ok, "{message}");
    let pid_before = match resources.bridge().state() {
        mp_sitebridge::BridgeState::Ready(check) => check.pid,
        other => panic!("{other:?}"),
    };
    let watched = resources.clone();
    let seen = Arc::new(Mutex::new(Value::Null));
    let last = Arc::clone(&seen);
    wait_for("安装后状态回到空闲", async || {
        let status = manager.get_status().await;
        *last.lock().unwrap() = status.clone();
        status["state"] == "idle" && watched.versions().1 == "2.0"
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(fx.site_dir.join("user.sites.v3.bin")).unwrap(),
        "2.0"
    );
    assert!(fx.site_dir.join("sites.py").is_file());
    match resources.bridge().state() {
        mp_sitebridge::BridgeState::Ready(check) => {
            assert_ne!(check.pid, pid_before);
            assert_eq!(check.indexer_version.as_deref(), Some("2.0"));
        }
        other => panic!("{other:?}"),
    }
    // 新进程里认证状态丢失，监视任务重新认证
    wait_for("重启后重新认证", async || watched.auth_level() == 2).await;
    resources.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_self_check_keeps_old_package() {
    let platform = ResourcePlatform::probe(&python())
        .await
        .expect("测试解释器");
    // 与解释器 ABI 一致的“扩展”是坏文件：暂存副本里的辅助进程会优先加载它并失败
    let fx = fixture(platform, b"not an extension".to_vec());
    let resources = fx.resources.clone();
    wait_for("启动认证", async || resources.auth_level() == 2).await;
    let manager = resources.update_manager().unwrap();
    manager.start_download().await;
    manager.wait_download().await;
    let (ok, message) = resources.install().await;
    assert!(ok, "{message}");
    wait_for("安装失败", async || {
        manager.get_status().await["state"] == "failed"
    })
    .await;
    let status = manager.get_status().await;
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .starts_with("站点资源包安装失败：站点资源包自检失败："),
        "{status}"
    );
    assert_eq!(
        std::fs::read_to_string(fx.site_dir.join("user.sites.v3.bin")).unwrap(),
        "1.0"
    );
    let names: Vec<String> = std::fs::read_dir(&fx.site_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    // 常驻辅助进程没被重启，仍是旧资源与已认证状态
    assert_eq!(resources.versions(), ("1.0".into(), "1.0".into()));
    assert_eq!(resources.refresh_level().await, 2);
    resources.shutdown().await;
}
