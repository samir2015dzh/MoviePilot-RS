//! 与 Python 版对拍（`contracts/site_resource/`，由 `scripts/export_site_resource_contract.py` 导出）：
//!
//! - `units.json`：`compare_version`、认证参数规范化、资源文件名、镜像前缀与代理；
//! - `fetch.json`：清单检查、目录 API、下载在替身传输上的结果、请求、退避与进度；
//! - `update.json`：更新状态机的操作序列（状态快照、动作返回值、状态文件、暂存目录与站点资源目录的文件清单）；
//! - `auth.json`：定时任务 `user_auth` 与启动认证在替身 `SitesHelper` 上的序列。
//!
//! 状态文件、清单文件里有时间戳与临时路径，文件清单只比这些文件是否存在，资源文件比摘要。

#![allow(
    clippy::too_many_lines,
    clippy::case_sensitive_file_extension_comparisons
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_resource::auth::{normalize_site_auth_config, normalize_site_auth_params};
use mp_resource::service::{AuthJobState, AuthMessage, SitesApi, startup_user_auth, user_auth_job};
use mp_resource::transport::{
    BoxFuture, ByteStream, FailureKind, FetchedResponse, ResourceRequest, ResourceTransport,
    TransportFailure,
};
use mp_resource::update::UpdateManager;
use mp_resource::version::compare_version;
use mp_resource::{ResourceConfig, ResourceFetcher, ResourcePlatform};
use mp_sitebridge::BridgeError;
use serde_json::{Map, Value, json};
use sha2::Digest;

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/site_resource")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("契约文件")).expect("契约 JSON")
}

static DIRS: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mpres-{}-{}",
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

fn platform() -> ResourcePlatform {
    ResourcePlatform {
        python_tag: "cp314".into(),
        system: "linux".into(),
        machine: "x86_64".into(),
    }
}

fn proxy_url(value: &Value) -> Option<String> {
    value
        .get("https")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn config(settings: &Value) -> ResourceConfig {
    ResourceConfig {
        auto_update: settings["AUTO_UPDATE_RESOURCE"] == true,
        github_proxy: settings["GITHUB_PROXY"].as_str().map(str::to_owned),
        proxy: proxy_url(&settings["PROXY"]),
        github_headers: settings["GITHUB_HEADERS"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect()
            })
            .unwrap_or_default(),
        version_flag: "v3".into(),
    }
}

// ---------------------------------------------------------------------------
// 替身传输
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeTransport {
    routes: Mutex<BTreeMap<String, Vec<Value>>>,
    requests: Mutex<Vec<Value>>,
}

impl FakeTransport {
    fn new(routes: &Value) -> Arc<Self> {
        let this = Arc::new(Self::default());
        this.set_routes(routes);
        this
    }

    fn set_routes(&self, routes: &Value) {
        *self.routes.lock().unwrap() = routes
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_array().unwrap().clone()))
                    .collect()
            })
            .unwrap_or_default();
    }

    fn take(&self, request: &ResourceRequest, stream: bool) -> Result<Value, TransportFailure> {
        self.requests.lock().unwrap().push(json!({
            "url": request.url, "stream": stream, "timeout": request.timeout.as_secs(),
            "proxy": request.proxy,
            "headers": request.headers.iter().map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect::<Map<_, _>>(),
        }));
        let spec = {
            let mut routes = self.routes.lock().unwrap();
            let queue = routes.entry(request.url.clone()).or_default();
            if queue.is_empty() {
                json!({"status": 599, "body": "no route"})
            } else {
                queue.remove(0)
            }
        };
        if let Some(name) = spec.get("raise").and_then(Value::as_str) {
            let kind = match name {
                "ConnectionError" => FailureKind::Connection,
                "ReadTimeout" => FailureKind::Timeout,
                "ChunkedEncodingError" => FailureKind::Stream,
                _ => FailureKind::Other,
            };
            return Err(TransportFailure::new(
                kind,
                name,
                spec["message"].as_str().unwrap(),
            ));
        }
        Ok(spec)
    }
}

struct FakeStream {
    status: u16,
    chunks: Vec<Vec<u8>>,
    fail_after: Option<usize>,
    index: usize,
}

impl ByteStream for FakeStream {
    fn status(&self) -> u16 {
        self.status
    }

    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportFailure>> {
        Box::pin(async move {
            if self.index >= self.chunks.len() {
                return Ok(None);
            }
            if self.fail_after.is_some_and(|n| self.index >= n) {
                return Err(TransportFailure::stream("连接中断"));
            }
            self.index += 1;
            Ok(Some(self.chunks[self.index - 1].clone()))
        })
    }
}

impl ResourceTransport for FakeTransport {
    fn get(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<FetchedResponse, TransportFailure>> {
        Box::pin(async move {
            let spec = self.take(&request, false)?;
            Ok(FetchedResponse {
                status: u16::try_from(spec["status"].as_u64().unwrap()).unwrap(),
                body: spec["body"]
                    .as_str()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec(),
            })
        })
    }

    fn stream(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<Box<dyn ByteStream>, TransportFailure>> {
        Box::pin(async move {
            let spec = self.take(&request, true)?;
            let mut chunks: Vec<Vec<u8>> = spec
                .get("chunks")
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter()
                        .map(|h| hex::decode(h.as_str().unwrap()).unwrap())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(cut) = spec.get("truncate").and_then(Value::as_u64) {
                let last = chunks.last_mut().unwrap();
                last.truncate(last.len() - usize::try_from(cut).unwrap());
            }
            Ok(Box::new(FakeStream {
                status: u16::try_from(spec["status"].as_u64().unwrap()).unwrap(),
                chunks,
                fail_after: spec
                    .get("fail_after")
                    .and_then(Value::as_u64)
                    .map(|n| usize::try_from(n).unwrap()),
                index: 0,
            }) as Box<dyn ByteStream>)
        })
    }
}

type Sleeps = Arc<Mutex<Vec<u64>>>;

fn fetcher(transport: Arc<FakeTransport>) -> (ResourceFetcher, Sleeps) {
    let sleeps: Sleeps = Arc::default();
    let record = Arc::clone(&sleeps);
    let sleeper = Arc::new(move |d: Duration| {
        record.lock().unwrap().push(d.as_secs());
        Box::pin(async {}) as BoxFuture<'static, ()>
    });
    (ResourceFetcher::new(transport, sleeper), sleeps)
}

/// Python 记录的请求：`proxies` 为字典，换成代理地址比。
fn python_requests(requests: &Value) -> Vec<Value> {
    requests
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let mut headers = r["headers"].clone();
            // 原版把 GitHub 令牌也发给镜像站，本仓只发给 GitHub。
            if r["url"].as_str().is_some_and(|url| url.contains("ghproxy"))
                && let Some(headers) = headers.as_object_mut()
            {
                headers.shift_remove("Authorization");
            }
            json!({
                "url": r["url"], "stream": r["stream"], "timeout": r["timeout"],
                "proxy": proxy_url(&r["proxies"]), "headers": headers,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// units
// ---------------------------------------------------------------------------

#[test]
fn units_match_python() {
    let units = load("units.json");
    for case in units["compare_version"].as_array().unwrap() {
        let got = compare_version(
            case["source"].as_str().unwrap(),
            case["op"].as_str().unwrap(),
            case["target"].as_str().unwrap(),
        );
        assert_eq!(
            got.map_or(Value::Null, Value::Bool),
            case["result"],
            "{case}"
        );
    }
    for case in units["normalize_params"].as_array().unwrap() {
        let got = normalize_site_auth_params(
            case["site"].as_str(),
            case["params"].as_object(),
            &case["auth_sites"],
        );
        assert_eq!(Value::Object(got), case["result"], "{case}");
    }
    for case in units["normalize_config"].as_array().unwrap() {
        let got = normalize_site_auth_config(&case["config"], &case["auth_sites"]);
        assert_eq!(
            got.map_or(Value::Null, Value::Object),
            case["result"],
            "{case}"
        );
    }
    for case in units["needed_files"].as_array().unwrap() {
        let free = case["gil_disabled"].as_i64().is_some_and(|v| v != 0);
        let platform = ResourcePlatform {
            python_tag: format!(
                "cp{}{}{}",
                case["major"],
                case["minor"],
                if free { "t" } else { "" }
            ),
            system: case["system"].as_str().unwrap().to_lowercase(),
            machine: case["machine"].as_str().unwrap().into(),
        };
        let files: Vec<Value> = platform
            .needed_files("v3")
            .into_iter()
            .map(Value::from)
            .collect();
        assert_eq!(Value::Array(files), case["files"], "{case}");
    }
    for case in units["proxied"].as_array().unwrap() {
        let config = ResourceConfig {
            github_proxy: case["github_proxy"].as_str().map(str::to_owned),
            proxy: proxy_url(&units["proxy"]),
            version_flag: "v3".into(),
            ..ResourceConfig::default()
        };
        assert_eq!(
            config.proxied(&config.manifest_url()),
            case["url"],
            "{case}"
        );
        assert_eq!(config.mirror_proxy(), proxy_url(&case["proxies"]), "{case}");
    }
}

// ---------------------------------------------------------------------------
// fetch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fetch_matches_python() {
    let doc = load("fetch.json");
    for scenario in doc["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let transport = FakeTransport::new(&scenario["routes"]);
        let (fetcher, sleeps) = fetcher(Arc::clone(&transport));
        let config = config(&scenario["settings"]);
        let versions: Vec<String> = scenario["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_owned())
            .collect();
        let progress = Mutex::new(Vec::<Value>::new());
        let on_progress =
            |delta: i64, total: i64| progress.lock().unwrap().push(json!([delta, total]));
        let tmp = TempDir::new();
        let root = tmp.0.to_string_lossy().into_owned();
        let outcome = match scenario["op"].as_str().unwrap() {
            "info" => fetcher
                .get_update_info(&config, &platform(), (&versions[0], &versions[1]))
                .await
                .map(|info| info.unwrap_or(Value::Null)),
            "files" => fetcher
                .get_download_files(&config, &scenario["info"])
                .await
                .map(Value::Array),
            _ => fetcher
                .download_files(
                    &config,
                    scenario["files"].as_array().unwrap(),
                    &tmp.0.join("dl"),
                    &on_progress,
                )
                .await
                .map(|items| {
                    Value::Array(
                        items
                            .into_iter()
                            .map(|mut item| {
                                let path = item["path"].as_str().unwrap().replace(&root, "<root>");
                                item["path"] = Value::String(path);
                                item
                            })
                            .collect(),
                    )
                }),
        };
        match outcome {
            // 有意差异：配置了 GitHub 代理时，目录里必须有校验值。
            Err(error) if name == "files_github_proxy_ignored" => {
                assert!(error.0.contains("缺少校验值"), "{error:?}");
            }
            Ok(value) => assert_eq!(value, scenario["result"], "{name}"),
            Err(error) => assert_eq!(
                error.0,
                scenario["exception"]["message"].as_str().unwrap(),
                "{name}"
            ),
        }
        if scenario["op"] == "download" {
            let mut listed: Vec<Value> = std::fs::read_dir(tmp.0.join("dl"))
                .map(|entries| {
                    entries
                        .map(|e| {
                            Value::String(e.unwrap().file_name().to_string_lossy().into_owned())
                        })
                        .collect()
                })
                .unwrap_or_default();
            listed.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            assert_eq!(
                Value::Array(listed),
                scenario.get("listed").cloned().unwrap_or_else(|| json!([])),
                "{name}"
            );
        }
        assert_eq!(
            transport.requests.lock().unwrap().clone(),
            python_requests(&scenario["requests"]),
            "{name}"
        );
        let expected_sleeps: Vec<u64> = scenario["sleeps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_u64().unwrap())
            .collect();
        assert_eq!(*sleeps.lock().unwrap(), expected_sleeps, "{name}");
        assert_eq!(
            Value::Array(progress.into_inner().unwrap()),
            scenario["progress"],
            "{name}"
        );
    }
}

/// 下载的内容按 GitHub 目录给出的摘要核对；用镜像站而目录没有摘要时不下载。
#[tokio::test]
async fn downloads_are_checked_against_the_repository() {
    let doc = load("fetch.json");
    let named = |op: &str| {
        let mut all = doc["scenarios"].as_array().unwrap().iter();
        all.find(|s| s["op"] == op && s["exception"].is_null())
            .unwrap()
    };
    let scenario = named("download");
    let config = config(&scenario["settings"]);
    // 校验不符会重试，每次都返回同样的内容。
    let mut routes = scenario["routes"].clone();
    for (_, replies) in routes.as_object_mut().unwrap() {
        *replies = vec![replies[0].clone(); 5].into();
    }
    let download = async |sha: &str| {
        let transport = FakeTransport::new(&routes);
        let (fetcher, sleeps) = fetcher(transport);
        let mut files = scenario["files"].as_array().unwrap().clone();
        files.truncate(1);
        files[0]["sha"] = json!(sha);
        let tmp = TempDir::new();
        let dir = tmp.0.join("dl");
        let result = fetcher
            .download_files(&config, &files, &dir, &|_, _| {})
            .await;
        let left = std::fs::read_dir(&dir).unwrap().count();
        let tries = sleeps.lock().unwrap().len();
        (
            result.map(|_| std::fs::read(dir.join(files[0]["name"].as_str().unwrap())).unwrap()),
            left,
            tries,
        )
    };
    let (content, _, _) = download("").await;
    let content = content.unwrap();
    let mut digest = sha1::Sha1::new();
    digest.update(format!("blob {}\0", content.len()));
    digest.update(&content);
    let right = hex::encode(digest.finalize());
    assert_eq!(download(&right).await.0.unwrap(), content);
    let (result, left, tries) = download(&"0".repeat(40)).await;
    let error = result.unwrap_err().0;
    assert!(error.contains("校验值不符"), "{error}");
    assert_eq!(left, 0);
    assert!(tries > 0);

    let scenario = named("files");
    let mut config = self::config(&scenario["settings"]);
    config.github_proxy = Some("https://ghproxy.example.org".into());
    let (fetcher, _) = fetcher(FakeTransport::new(&scenario["routes"]));
    let result = fetcher.get_download_files(&config, &scenario["info"]).await;
    assert!(result.unwrap_err().0.contains("缺少校验值"));
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

fn mask(value: &Value, root: &str) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let masked = if (k == "checked_at" || k == "prepared_at") && !v.is_null() {
                        Value::String("<now>".into())
                    } else {
                        mask(v, root)
                    };
                    (k.clone(), masked)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| mask(v, root)).collect()),
        Value::String(s) => Value::String(s.replace(root, "<root>")),
        other => other.clone(),
    }
}

/// 目录下文件的相对路径与摘要前 16 位；时间戳与路径随运行变化的清单文件只记存在。
fn listing(path: &Path, volatile: bool) -> Map<String, Value> {
    fn walk(base: &Path, dir: &Path, out: &mut Map<String, Value>, volatile: bool) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out, volatile);
            } else {
                let name = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let digest = if volatile && name.ends_with(".json") {
                    "<volatile>".to_owned()
                } else {
                    hex::encode(sha2::Sha256::digest(std::fs::read(&path).unwrap()))[..16]
                        .to_owned()
                };
                out.insert(name, Value::String(digest));
            }
        }
    }
    let mut out = Map::new();
    walk(path, path, &mut out, volatile);
    out
}

fn volatile(listing: &Value) -> Value {
    Value::Object(
        listing
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                let v = if k.ends_with(".json") {
                    Value::String("<volatile>".into())
                } else {
                    v.clone()
                };
                (k.clone(), v)
            })
            .collect(),
    )
}

struct Harness {
    temp_path: PathBuf,
    site_dir: PathBuf,
    transport: Arc<FakeTransport>,
    sleeps: Sleeps,
    config: Arc<Mutex<ResourceConfig>>,
    versions: Arc<Mutex<(String, String)>>,
}

impl Harness {
    fn manager(&self) -> UpdateManager {
        let config = Arc::clone(&self.config);
        let versions = Arc::clone(&self.versions);
        let record = Arc::clone(&self.sleeps);
        let sleeper = Arc::new(move |d: Duration| {
            record.lock().unwrap().push(d.as_secs());
            Box::pin(async {}) as BoxFuture<'static, ()>
        });
        UpdateManager::new(
            &self.temp_path,
            self.site_dir.clone(),
            ResourceFetcher::new(
                Arc::clone(&self.transport) as Arc<dyn ResourceTransport>,
                sleeper,
            ),
            Arc::new(move || config.lock().unwrap().clone()),
            Arc::new(move || versions.lock().unwrap().clone()),
            Arc::new(|| Box::pin(async { Ok(platform()) })),
        )
    }
}

fn versions_of(value: &Value) -> (String, String) {
    let list = value.as_array().unwrap();
    (
        list[0].as_str().unwrap().to_owned(),
        list[1].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn update_matches_python() {
    let doc = load("update.json");
    let ok_trial =
        |_dir: PathBuf| Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), String>>;
    for scenario in doc["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let tmp = TempDir::new();
        let root = tmp.0.to_string_lossy().into_owned();
        let site_dir = tmp.0.join("root/app/application/site");
        std::fs::create_dir_all(&site_dir).unwrap();
        for (file, data) in scenario["site_dir"].as_object().unwrap() {
            std::fs::write(
                site_dir.join(file),
                hex::decode(data.as_str().unwrap()).unwrap(),
            )
            .unwrap();
        }
        let harness = Harness {
            temp_path: tmp.0.join("temp"),
            site_dir: site_dir.clone(),
            transport: FakeTransport::new(&scenario["routes"]),
            sleeps: Arc::default(),
            config: Arc::new(Mutex::new(config(&scenario["settings"]))),
            versions: Arc::new(Mutex::new(versions_of(&scenario["versions"]))),
        };
        let mut manager = harness.manager();
        let update_root = harness.temp_path.join("site-resource-update");
        for (index, expected) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let step = &expected["step"];
            harness.sleeps.lock().unwrap().clear();
            let mut returned = Value::Null;
            match step["op"].as_str().unwrap() {
                "status" => {}
                "check" => {
                    manager.check(false).await;
                }
                "check_manual" => {
                    manager.check(true).await;
                }
                "check_scheduled" => {
                    manager.check_scheduled().await;
                }
                "download" => {
                    manager.start_download().await;
                    manager.wait_download().await;
                }
                "install" => {
                    let (ok, message) = manager.request_install().await;
                    returned = json!([ok, message]);
                }
                "cancel" => manager.cancel_install(step["reason"].as_str().unwrap()),
                "apply" => {
                    let (ok, message) = manager.apply_prepared_update(&ok_trial).await;
                    returned = json!([ok, message]);
                }
                "set_versions" => {
                    *harness.versions.lock().unwrap() = versions_of(&step["versions"]);
                }
                "set_settings" => {
                    harness.config.lock().unwrap().auto_update =
                        step["settings"]["AUTO_UPDATE_RESOURCE"] == true;
                }
                "set_routes" => harness.transport.set_routes(&step["routes"]),
                "corrupt" => {
                    use std::io::Write;
                    let path = update_root
                        .join("resources")
                        .join(step["file"].as_str().unwrap());
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(path)
                        .unwrap()
                        .write_all(b"tampered")
                        .unwrap();
                }
                "state_file" => {
                    std::fs::create_dir_all(&update_root).unwrap();
                    let text = step
                        .get("raw")
                        .and_then(Value::as_str)
                        .map_or_else(|| step["state"].to_string(), str::to_owned);
                    std::fs::write(update_root.join("state.json"), text).unwrap();
                }
                "restart" => manager = harness.manager(),
                other => panic!("未知操作 {other}"),
            }
            let label = format!("{name} 第 {index} 步 {}", step["op"]);
            let status = mask(&manager.status().await, &root);
            assert_eq!(status, expected["status"], "{label}");
            assert_eq!(returned, expected["returned"], "{label}");
            let state_file = update_root.join("state.json");
            let state = std::fs::read_to_string(&state_file).ok().map(|text| {
                serde_json::from_str::<Value>(&text)
                    .map_or_else(|_| json!({"raw": text}), |v| mask(&v, &root))
            });
            assert_eq!(
                state.unwrap_or(Value::Null),
                expected["state_file"],
                "{label}"
            );
            assert_eq!(
                Value::Object(listing(&update_root, true)),
                volatile(&expected["update_dir"]),
                "{label}"
            );
            assert_eq!(
                Value::Object(listing(&site_dir, false)),
                expected["site_dir"],
                "{label}"
            );
            let expected_sleeps: Vec<u64> = expected["sleeps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_u64().unwrap())
                .collect();
            assert_eq!(*harness.sleeps.lock().unwrap(), expected_sleeps, "{label}");
            assert_eq!(
                harness.transport.requests.lock().unwrap().len() as u64,
                expected["requests"].as_u64().unwrap(),
                "{label}"
            );
        }
        assert_eq!(
            harness.transport.requests.lock().unwrap().clone(),
            python_requests(&scenario["requests"]),
            "{name}"
        );
    }
}

/// 自检失败不替换旧版：站点资源目录不变，状态失败并保留下载包可重试（Rust 版独有）。
#[tokio::test]
async fn failed_trial_keeps_old_resources() {
    let doc = load("update.json");
    let scenario = doc["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "happy_path")
        .unwrap();
    let tmp = TempDir::new();
    let site_dir = tmp.0.join("root/app/application/site");
    std::fs::create_dir_all(&site_dir).unwrap();
    std::fs::write(
        site_dir.join("sites.cpython-314-x86_64-linux-gnu.so"),
        b"old",
    )
    .unwrap();
    let harness = Harness {
        temp_path: tmp.0.join("temp"),
        site_dir: site_dir.clone(),
        transport: FakeTransport::new(&scenario["routes"]),
        sleeps: Arc::default(),
        config: Arc::new(Mutex::new(config(&scenario["settings"]))),
        versions: Arc::new(Mutex::new(versions_of(&scenario["versions"]))),
    };
    let manager = harness.manager();
    manager.start_download().await;
    manager.wait_download().await;
    assert!(manager.request_install().await.0);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let failing = move |dir: PathBuf| {
        record.lock().unwrap().push(listing(&dir, false));
        Box::pin(async { Err("扩展导入失败".to_owned()) }) as BoxFuture<'static, Result<(), String>>
    };
    let (ok, message) = manager.apply_prepared_update(&failing).await;
    assert!(!ok);
    assert_eq!(
        message,
        "站点资源包安装失败：站点资源包自检失败：扩展导入失败"
    );
    // 试运行看到的是装好新资源的暂存副本
    let staged = seen.lock().unwrap()[0].clone();
    assert!(staged.contains_key("user.sites.v3.bin"));
    assert_ne!(
        staged["sites.cpython-314-x86_64-linux-gnu.so"],
        listing(&site_dir, false)["sites.cpython-314-x86_64-linux-gnu.so"]
    );
    assert_eq!(
        std::fs::read(site_dir.join("sites.cpython-314-x86_64-linux-gnu.so")).unwrap(),
        b"old"
    );
    assert_eq!(std::fs::read_dir(&site_dir).unwrap().count(), 1);
    let leftovers: Vec<_> = std::fs::read_dir(site_dir.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from("site")]);
    let status = manager.get_status().await;
    assert_eq!(status["state"], "failed");
    assert_eq!(status["can_update"], true);
    assert!(!manager.has_pending_install());
    // 下载包仍在，可以再次确认安装
    assert!(
        harness
            .temp_path
            .join("site-resource-update/prepared.json")
            .is_file()
    );
}

// ---------------------------------------------------------------------------
// auth
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FakeSites {
    level: Mutex<i64>,
    replies: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
    authsites: Value,
}

impl SitesApi for FakeSites {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async { Ok(*self.level.lock().unwrap()) })
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(self.authsites.clone()) })
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexer<'a>(&'a self, _domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn check<'a>(&'a self, _domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }
    fn check_user<'a>(
        &'a self,
        site: Option<&'a str>,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"site": site, "params": params}));
            let mut replies = self.replies.lock().unwrap();
            let reply = if replies.is_empty() {
                json!([false, "无应答"])
            } else {
                replies.remove(0)
            };
            let ok = reply[0] == true;
            if ok {
                *self.level.lock().unwrap() = 2;
            }
            Ok((ok, reply[1].as_str().unwrap().to_owned()))
        })
    }
}

fn message_json(message: &AuthMessage) -> Value {
    match message {
        AuthMessage::System { title, message } => {
            json!({"kind": "put_message", "title": title, "message": message, "role": "system"})
        }
        AuthMessage::Warning { title, message } => json!({
            "kind": "put_message", "title": title, "message": message, "role": "system", "level": "warning",
        }),
        AuthMessage::Notify { title, text, link } => json!({
            "kind": "post_message", "title": title, "text": text, "link": link, "mtype": "手动处理",
        }),
    }
}

#[tokio::test]
async fn user_auth_matches_python() {
    let doc = load("auth.json");
    for scenario in doc["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let sites = FakeSites {
            level: Mutex::new(scenario["auth_level"].as_i64().unwrap()),
            replies: Mutex::new(scenario["replies"].as_array().unwrap().clone()),
            calls: Mutex::default(),
            authsites: doc["auth_sites"].clone(),
        };
        let stored = &scenario["stored"];
        let auth_site = scenario["auth_site"].as_str().unwrap_or_default();
        let mut state = AuthJobState::default();
        for (index, expected) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            sites.calls.lock().unwrap().clear();
            let messages = if scenario["mode"] == "job" {
                user_auth_job(
                    &sites,
                    &mut state,
                    stored,
                    auth_site,
                    "http://mp.test/#/site",
                )
                .await
            } else {
                startup_user_auth(&sites, stored, auth_site).await;
                Vec::new()
            };
            let label = format!("{name} 第 {index} 步");
            assert_eq!(
                Value::Array(sites.calls.lock().unwrap().clone()),
                expected["calls"],
                "{label}"
            );
            assert_eq!(
                *sites.level.lock().unwrap(),
                expected["auth_level"].as_i64().unwrap(),
                "{label}"
            );
            assert_eq!(
                u64::from(state.count),
                expected["auth_count"].as_u64().unwrap(),
                "{label}"
            );
            assert_eq!(
                state.message_sent,
                expected["auth_message"] == true,
                "{label}"
            );
            // 失败过多后放慢而不是停到重启，提示随之不同。
            let wanted = expected["messages"]
                .to_string()
                .replace("将不再尝试认证！", "之后每 6 小时尝试一次。");
            assert_eq!(
                Value::Array(messages.iter().map(message_json).collect()),
                serde_json::from_str::<Value>(&wanted).unwrap(),
                "{label}"
            );
            if scenario["reset_level_after_success"] == true && *sites.level.lock().unwrap() >= 2 {
                *sites.level.lock().unwrap() = 1;
            }
        }
    }
}

/// 失败次数过多之后每 36 轮（6 小时）再试一次；认证成功后计数清零。
#[tokio::test]
async fn user_auth_keeps_trying_slowly() {
    let sites = FakeSites {
        level: Mutex::new(1),
        replies: Mutex::new(vec![json!([false, "站点无法访问"]); 100]),
        calls: Mutex::default(),
        authsites: json!({}),
    };
    let mut state = AuthJobState::default();
    let mut attempts = Vec::new();
    for round in 0..110 {
        sites.calls.lock().unwrap().clear();
        user_auth_job(&sites, &mut state, &Value::Null, "iyuu", "").await;
        if !sites.calls.lock().unwrap().is_empty() {
            attempts.push(round);
        }
    }
    let fast = attempts.iter().take_while(|round| **round < 40).count();
    let slow = &attempts[fast..];
    assert!((30..=32).contains(&fast), "{attempts:?}");
    assert!(!slow.is_empty() && slow.windows(2).all(|pair| pair[1] - pair[0] == 36));
    *sites.level.lock().unwrap() = 2;
    user_auth_job(&sites, &mut state, &Value::Null, "iyuu", "").await;
    assert_eq!(state, AuthJobState::default());
}
