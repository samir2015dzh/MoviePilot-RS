//! 系统自检：与 Python 真实代码逐条对拍，以及隔离、合并、时限、只读与遮盖。
//!
//! 每个用例都运行完整的自检，再按标识前缀取出对应检查的发现；有意差异集中在 [`expected`]。

mod common;

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use common::{Sandbox, contract, settings, text};
use jiff::civil::DateTime;
use mp_config::{Environment, Settings};
use mp_diagnosis::doctor::report::{Finding, Report, Severity, Status};
use mp_diagnosis::doctor::{Doctor, DoctorPorts, Limits, ModuleIssue, RuntimeInspector};
use mp_image::dns::BoxFuture;
use mp_maintenance::backup::{
    BackupBackend, BackupCheck, BackupError, BackupPolicy, DatabaseBackupService, ServiceOptions,
    ToolCommand, ToolOutput, ToolRunner,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

static CONTRACT: LazyLock<Value> = LazyLock::new(|| contract("doctor.json"));

fn now() -> DateTime {
    text(&CONTRACT["now"]).parse().unwrap()
}

/// 按文件内容判定的归档校验替身，并统计同时进行与累计的次数。
#[derive(Default)]
struct Archive {
    active: AtomicUsize,
    peak: AtomicUsize,
    total: AtomicUsize,
    delay: Duration,
}

impl BackupBackend for Archive {
    fn db_type(&self) -> &'static str {
        "postgresql"
    }

    fn suffix(&self) -> &'static str {
        ".dump"
    }

    fn create<'a>(&'a self, _: &'a Path) -> BoxFuture<'a, Result<(), BackupError>> {
        panic!("自检不创建备份")
    }

    fn restore(&self, _: std::fs::File) -> BoxFuture<'_, Result<(), BackupError>> {
        panic!("自检不还原备份")
    }

    fn verify(
        &self,
        mut artifact: std::fs::File,
    ) -> BoxFuture<'_, Result<BackupCheck, BackupError>> {
        Box::pin(async move {
            self.total.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            let mut content = String::new();
            artifact.read_to_string(&mut content).unwrap();
            if content == "unavailable" {
                let reason = "未找到 pg_restore，请安装 PostgreSQL client 并加入 PATH";
                return Err(BackupError::Failed(reason.to_owned()));
            }
            let valid = content == "valid";
            Ok(BackupCheck {
                valid,
                method: "pg_restore --list".to_owned(),
                detail: (!valid).then(|| "pg_restore 退出码 1".to_owned()),
            })
        })
    }
}

/// 解释器替身：输出固定内容，或者不存在。
struct Interpreter(Option<ToolOutput>);

impl ToolRunner for Interpreter {
    fn resolve(&self, tool: &str) -> Option<PathBuf> {
        self.0.as_ref().map(|_| PathBuf::from(tool))
    }

    fn run(&self, command: ToolCommand) -> BoxFuture<'_, Result<ToolOutput, BackupError>> {
        assert_eq!(command.args[0], "-I", "与辅助进程相同，隔离启动");
        Box::pin(async { Ok(self.0.clone().unwrap()) })
    }
}

type Issues = Arc<dyn Fn() -> Result<Vec<ModuleIssue>, String> + Send + Sync>;

struct Running(Issues, Option<String>);

impl RuntimeInspector for Running {
    fn module_issues(&self) -> BoxFuture<'_, Result<Vec<ModuleIssue>, String>> {
        Box::pin(async { (self.0)() })
    }

    fn resource_problem(&self) -> Option<String> {
        self.1.clone()
    }
}

/// 一个用例的目录、设置与依赖。
struct Bench {
    sandbox: Sandbox,
    env: Vec<(String, String)>,
    docker: bool,
    values: Map<String, Value>,
    archive: Arc<Archive>,
    handle: Option<Arc<RwLock<Settings>>>,
}

impl Bench {
    fn new() -> Self {
        let sandbox = Sandbox::new();
        std::fs::create_dir_all(sandbox.0.join("conf/logs")).unwrap();
        let mut values = CONTRACT["settings"].as_object().unwrap().clone();
        values.insert(
            "CONFIG_DIR".to_owned(),
            sandbox.0.join("conf").to_str().into(),
        );
        // 端口检查会访问健康接口，换成确定没有监听的端口。
        for name in ["PORT", "NGINX_PORT"] {
            values.insert(name.to_owned(), closed_port().into());
        }
        Self {
            sandbox,
            env: Vec::new(),
            docker: false,
            values,
            archive: Arc::default(),
            handle: None,
        }
    }

    /// 契约里的用例：写入文件、套用设置。
    fn for_case(case: &Value) -> Self {
        let mut bench = Self::new();
        for (path, content) in case["files"].as_object().into_iter().flatten() {
            // 契约里日志目录单独指定，这里固定在配置目录下。
            let path = path
                .strip_prefix("logs/")
                .map_or_else(|| path.clone(), |name| format!("conf/logs/{name}"));
            bench.sandbox.write(&path, text(content));
        }
        for (name, value) in case["settings"].as_object().into_iter().flatten() {
            let value = value
                .as_str()
                .map_or_else(|| value.clone(), |value| bench.absolute(value).into());
            bench.values.insert(name.clone(), value);
        }
        for (name, value) in case["env"].as_object().into_iter().flatten() {
            bench.env.push((name.clone(), text(value).to_owned()));
        }
        bench.docker = case["docker"] == true;
        bench
    }

    fn absolute(&self, text: &str) -> String {
        text.replace("{root}", self.sandbox.0.to_str().unwrap())
    }

    fn ports(&mut self) -> DoctorPorts {
        let conf = self.sandbox.0.join("conf").display().to_string();
        self.env.push(("CONFIG_DIR".to_owned(), conf));
        let env = Environment::new(std::mem::take(&mut self.env))
            .with_exe_dir(self.sandbox.0.join("app"))
            .with_docker(self.docker);
        let handle = Arc::new(RwLock::new(settings(env, &[&self.values])));
        self.handle = Some(Arc::clone(&handle));
        let root = self.sandbox.0.join("backup");
        let backups = DatabaseBackupService::new(
            Arc::clone(&self.archive) as _,
            Arc::new(move || BackupPolicy::new(root.clone(), 0, 0)),
            ServiceOptions::default(),
        );
        let tools = Arc::new(Interpreter(None));
        let mut ports = DoctorPorts::new(handle, "v3.0.0", Arc::new(backups), tools);
        ports.clock = now;
        ports.root.clone_from(&self.sandbox.0);
        ports.procfs = self.sandbox.0.join("proc");
        ports
    }

    async fn report(&mut self) -> Arc<Report> {
        Doctor::new(self.ports()).run(false).await.unwrap()
    }
}

/// 刚刚释放、没有监听的端口。
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn runtime(issues: Vec<ModuleIssue>) -> Arc<dyn RuntimeInspector> {
    let issues: Issues = Arc::new(move || Ok(issues.clone()));
    Arc::new(Running(issues, None))
}

/// 标识以 `prefix` 开头的发现，路径换回占位符。
fn picked(report: &Report, bench: &Bench, prefix: &str) -> Value {
    let root = bench.sandbox.0.to_str().unwrap();
    let all = report.to_json(true)["findings"].take();
    let found: Vec<Value> = all
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| text(&finding["id"]).starts_with(prefix))
        .cloned()
        .collect();
    serde_json::from_str(&json!(found).to_string().replace(root, "{root}")).unwrap()
}

/// Python 的结果套用有意差异。
fn expected(case: &Value) -> Value {
    let raw = case["findings"].to_string();
    let raw = raw
        // 日志目录在配置目录下。
        .replace("{root}/logs", "{root}/conf/logs")
        // 没有虚拟环境。
        .replace("{root}/opt/venv/bin/python3 不存在；", "");
    let mut findings: Value = serde_json::from_str(&raw).unwrap();
    for finding in findings.as_array_mut().unwrap() {
        let replacement = match (
            text(&finding["id"]),
            finding["context"]["component"].as_str(),
        ) {
            // 没有 `moviepilot config` 命令。
            ("config.api_token_invalid", _) => {
                "执行 `moviepilot doctor --fix` 自动生成安全 token，或在 app.env 里设置 API_TOKEN。"
            }
            // 不运行插件，也没有安全模式。
            (_, Some("plugin")) => "本版本不运行插件；这些通常是 Python 版留下的日志，可以忽略。",
            // 没有 `python -m app.cli`。
            ("docker.runtime_incomplete", _) => "重新构建镜像，并确认 /config 已挂载。",
            // 没有 runtime 文件。
            ("port.frontend_listening_unmanaged", _) => "无需处理。",
            _ => continue,
        };
        finding["recommendation"] = replacement.into();
    }
    findings
}

async fn compare(group: &str, prefix: &str) {
    for case in CONTRACT["groups"][group].as_array().unwrap() {
        let mut bench = Bench::for_case(case);
        if group == "config" && case["settings"]["PORT"].is_null() {
            for name in ["PORT", "NGINX_PORT"] {
                let value = CONTRACT["settings"][name].clone();
                bench.values.insert(name.to_owned(), value);
            }
        }
        let doctor = Doctor::new(bench.ports());
        let report = if case["fix"] == true {
            Arc::new(doctor.run_fixing(false).await)
        } else {
            doctor.run(false).await.unwrap()
        };
        let got = picked(&report, &bench, prefix);
        assert_eq!(got, expected(case), "{group}：{}", case["name"]);
        if case["fix"] == true {
            let token = {
                let settings = bench.handle.as_ref().unwrap().read().unwrap();
                settings.api_token.clone().unwrap_or_default()
            };
            let file = std::fs::read_to_string(bench.sandbox.0.join("conf/app.env"));
            let generated = token.len() >= 16;
            // 有意差异：空令牌同样生成并写入，Python 只报告已修复。
            let empty = case["name"] == "令牌为空并修复";
            assert!(!empty || case["generated"] == false);
            assert_eq!(
                generated,
                empty || case["generated"] == true,
                "{}",
                case["name"]
            );
            let written = generated && file.unwrap_or_default().contains(&token);
            assert_eq!(
                written,
                empty || case["written"] == true,
                "{}",
                case["name"]
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_match_python() {
    compare("logs", "logs.").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn config_matches_python() {
    compare("config", "config.").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn backups_match_python() {
    compare("backups", "database.backup_recovery").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn frontend_matches_python() {
    compare("frontend", "frontend.").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn docker_matches_python() {
    compare("docker", "docker.").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn database_matches_python() {
    for case in CONTRACT["groups"]["database"].as_array().unwrap() {
        let mut bench = Bench::for_case(case);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut port = "5432".to_owned();
        if let Some(listen) = case["listen"].as_bool() {
            port = listener.local_addr().unwrap().port().to_string();
            if !listen {
                drop(listener);
            }
        }
        let value = port.clone().into();
        bench.values.insert("DB_POSTGRESQL_PORT".to_owned(), value);
        let deep = case["deep"] == true;
        let report = Doctor::new(bench.ports()).run(deep).await.unwrap();
        let got = picked(&report, &bench, "database.postgresql").to_string();
        let got: Value = serde_json::from_str(&got.replace(&port, "{port}")).unwrap();
        assert_eq!(got, expected(case), "{}", case["name"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn modules_match_python() {
    for case in CONTRACT["groups"]["modules"].as_array().unwrap() {
        let mut bench = Bench::for_case(case);
        let mut ports = bench.ports();
        ports.runtime = case["issues"].as_array().map(|issues| {
            let issue = |issue: &Value| ModuleIssue {
                id: text(&issue["id"]).to_owned(),
                name: text(&issue["name"]).to_owned(),
                kind: text(&issue["type"]).to_owned(),
                failed: issue["lifecycle"] == "failed",
                errors: issue["init_errors"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(name, error)| (name.clone(), text(error).to_owned()))
                    .collect(),
            };
            runtime(issues.iter().map(issue).collect())
        });
        let report = Doctor::new(ports).run(false).await.unwrap();
        let got = picked(&report, &bench, "modules.");
        assert_eq!(got, expected(case), "{}", case["name"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ports_match_python() {
    for case in CONTRACT["groups"]["ports"].as_array().unwrap() {
        let name = &case["name"];
        let mut bench = Bench::new();
        // 后端端口换成健康接口替身的端口。
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        for (path, content) in case["files"].as_object().unwrap() {
            let content = text(content).replace(":0BB9 ", &format!(":{port:04X} "));
            bench.sandbox.write(path, &content);
        }
        let processes = case["processes"].as_array().unwrap();
        for process in processes {
            let directory = format!("proc/{}/fd", process[0]);
            std::fs::create_dir_all(bench.sandbox.0.join(directory)).unwrap();
        }
        for (path, target) in case["links"].as_object().unwrap() {
            std::os::unix::fs::symlink(text(target), bench.sandbox.0.join(path)).unwrap();
        }
        bench.values.insert("PORT".to_owned(), port.into());
        bench.values.insert("NGINX_PORT".to_owned(), 3000.into());
        let health = case["health"].to_string();
        let serving = tokio::spawn(async move {
            loop {
                let (mut stream, _) = server.accept().await.unwrap();
                let mut request = [0; 1024];
                let size = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..size]).into_owned();
                let line = "GET /api/v1/system/global?token=moviepilot HTTP/1.1\r\n";
                assert!(request.starts_with(line), "{request}");
                let length = health.len();
                let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(health.as_bytes()).await.unwrap();
            }
        });
        let report = bench.report().await;
        serving.abort();
        let got = picked(&report, &bench, "port.").to_string();
        assert!(!got.contains("synthetic-pw"), "{name}");
        let got: Value = serde_json::from_str(&got.replace(&port.to_string(), "3001")).unwrap();
        // 不输出命令行参数。
        let mut want = expected(case);
        for finding in want.as_array_mut().unwrap() {
            for process in processes {
                let arguments = text(&process[2]).trim_end_matches('\0').replace('\0', " ");
                if !arguments.is_empty() {
                    let detail = text(&finding["detail"]).replace(&format!(" {arguments}"), "");
                    finding["detail"] = detail.into();
                }
            }
        }
        assert_eq!(got, want, "{name}");
    }
}

/// 从契约里的样例构造发现。
fn finding(value: &Value) -> Finding {
    let severity = match text(&value["severity"]) {
        "info" => Severity::Info,
        "warn" => Severity::Warn,
        _ => Severity::Error,
    };
    let status = match text(&value["status"]) {
        "ok" => Status::Ok,
        "skipped" => Status::Skipped,
        "degraded" => Status::Degraded,
        "failed" => Status::Failed,
        _ => Status::Fixed,
    };
    let [id, title, detail, recommendation] =
        ["id", "title", "detail", "recommendation"].map(|key| text(&value[key]));
    let mut finding = Finding::new(id, (severity, status), title, detail, recommendation)
        .context(value["context"].clone());
    finding.fixable = value["fixable"] == true;
    finding.fixed = value["fixed"] == true;
    finding.affects_report = value["affects_report_status"] != false;
    finding
}

#[test]
fn report_formats_match_python() {
    for case in CONTRACT["reports"].as_array().unwrap() {
        let want = &case["json"];
        let report = Report {
            generated_at: now(),
            version: text(&want["version"]).to_owned(),
            environment: want["environment"].as_object().unwrap().clone(),
            findings: case["findings"]
                .as_array()
                .unwrap()
                .iter()
                .map(finding)
                .collect(),
        };
        assert_eq!(&report.to_json(true), want);
        assert_eq!(report.to_text(), text(&case["text"]));
        assert_eq!(report.exit_code(), case["exit_code"]);
        // 接口的 `include_details=false`。
        for finding in report.to_json(false)["findings"].as_array().unwrap() {
            let keys: Vec<&str> = finding
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let want = [
                "id",
                "severity",
                "status",
                "title",
                "fixable",
                "fixed",
                "affects_report_status",
            ];
            assert_eq!(keys, want);
        }
    }
}

/// 检查的次序与 Python 相同，环境字段只把解释器换成程序文件。
#[tokio::test(flavor = "multi_thread")]
async fn order_and_environment_match_python() {
    let mut bench = Bench::new();
    let mut ports = bench.ports();
    ports.runtime = Some(runtime(Vec::new()));
    let report = Doctor::new(ports).run(false).await.unwrap();
    let mut order: Vec<&str> = report
        .findings
        .iter()
        .map(|finding| match finding.id.split('.').next().unwrap() {
            "runtime" => "_check_runtime_paths",
            "config" => "_check_config",
            "startup" if finding.id.contains("safe_mode") => "_check_safe_mode",
            "startup" => "_check_process_topology",
            "port" => "_check_processes_and_ports",
            "dependencies" => "_check_dependencies",
            "database" => "_check_database",
            "frontend" => "_check_frontend_assets",
            "modules" => "_check_runtime_modules",
            "logs" => "_check_logs",
            "docker" => "_check_docker",
            other => panic!("未知的检查 {other}"),
        })
        .collect();
    order.dedup();
    assert_eq!(json!(order), CONTRACT["checks"]);

    let mut keys: Vec<&str> = report.environment.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut want: Vec<&str> = CONTRACT["environment"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .filter(|key| !key.starts_with("python"))
        .collect();
    want.push("executable");
    want.sort_unstable();
    assert_eq!(keys, want);
}

/// 超时、返回错误与崩溃都只影响自己，已得到的发现保留。
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_check_does_not_affect_the_others() {
    let mut bench = Bench::new();
    let backup = "backup/postgresql_20261221_010101.dump";
    bench.sandbox.write(backup, "valid");
    bench.archive = Arc::new(Archive {
        delay: Duration::from_mins(10),
        ..Archive::default()
    });
    let mut ports = bench.ports();
    ports.limits = Limits {
        database: Duration::from_millis(200),
        ..Limits::default()
    };
    let error: Issues = Arc::new(|| Err("示例".to_owned()));
    ports.runtime = Some(Arc::new(Running(error, None)));
    let report = Doctor::new(ports.clone()).run(false).await.unwrap();
    assert!(report.find("database.postgresql_config").is_some());
    let failed = report.find("doctor.check_failed.check_database").unwrap();
    assert_eq!(failed.detail, "_check_database: 检查超过 0.2 秒，已停止");
    let failed = report
        .find("doctor.check_failed.check_runtime_modules")
        .unwrap();
    assert_eq!(failed.detail, "_check_runtime_modules: 示例");
    let sample = &CONTRACT["failed_check"][0];
    assert_eq!(failed.title, text(&sample["title"]));
    assert_eq!(failed.recommendation, text(&sample["recommendation"]));
    assert!(report.find("startup.safe_mode_off").is_some());

    let crash: Issues = Arc::new(|| panic!("示例崩溃"));
    ports.runtime = Some(Arc::new(Running(crash, None)));
    let report = Doctor::new(ports).run(false).await.unwrap();
    let failed = report
        .find("doctor.check_failed.check_runtime_modules")
        .unwrap();
    assert_eq!(failed.detail, "_check_runtime_modules: 检查意外中止");
    assert!(report.find("logs.none").is_some());
}

/// 并发请求共用一次自检，选项不同的排队；请求方离开不影响其他人。
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_never_verify_backups_twice_at_once() {
    let mut bench = Bench::new();
    let backup = "backup/postgresql_20261221_010101.dump";
    bench.sandbox.write(backup, "valid");
    bench.archive = Arc::new(Archive {
        delay: Duration::from_millis(500),
        ..Archive::default()
    });
    let doctor = Doctor::new(bench.ports());
    let leaving = {
        let doctor = doctor.clone();
        tokio::spawn(async move { doctor.run(false).await })
    };
    while bench.archive.total.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    leaving.abort();
    let runs: Vec<_> = [false, false, true, false, true]
        .into_iter()
        .map(|deep| {
            let doctor = doctor.clone();
            tokio::spawn(async move { doctor.run(deep).await.unwrap() })
        })
        .collect();
    let mut reports = Vec::new();
    for run in runs {
        reports.push(run.await.unwrap());
    }
    assert!(Arc::ptr_eq(&reports[0], &reports[1]) && Arc::ptr_eq(&reports[0], &reports[3]));
    assert!(Arc::ptr_eq(&reports[2], &reports[4]));
    let count = |counter: &AtomicUsize| counter.load(Ordering::SeqCst);
    assert_eq!(count(&bench.archive.total), 2, "两种选项各一次");
    assert_eq!(count(&bench.archive.peak), 1, "从不同时校验");
    // 结束后的请求重新检查。
    doctor.run(false).await.unwrap();
    assert_eq!(count(&bench.archive.total), 3);
}

type Tree = BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)>;

fn snapshot(root: &Path) -> Tree {
    let mut tree = Tree::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap().flatten() {
            let (path, meta) = (entry.path(), entry.metadata().unwrap());
            let content = if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            if meta.is_dir() {
                pending.push(path.clone());
            }
            tree.insert(path, (content, meta.modified().unwrap()));
        }
    }
    tree
}

/// 不带修复开关时不改动任何文件与设置。
#[tokio::test(flavor = "multi_thread")]
async fn checks_only_read() {
    let mut bench = Bench::new();
    for (path, content) in [
        ("backup/postgresql_20261221_010101.dump", "broken"),
        ("backup/readme.txt", "x"),
        ("conf/logs/moviepilot.log", "error"),
        ("conf/temp/moviepilot.runtime.json", "{\"pid\": 1}"),
        ("conf/app.env", "API_TOKEN=''\n"),
        ("app/public/version.txt", "v1"),
    ] {
        bench.sandbox.write(path, content);
    }
    bench.values.insert("API_TOKEN".to_owned(), "".into());
    let before = snapshot(&bench.sandbox.0);
    let doctor = Doctor::new(bench.ports());
    let report = doctor.run(true).await.unwrap();
    assert!(report.find("config.api_token_invalid").unwrap().fixable);
    assert_eq!(snapshot(&bench.sandbox.0), before);
    let settings = bench.handle.as_ref().unwrap().read().unwrap();
    assert_eq!(settings.api_token.as_deref(), Some(""));
}

/// 任何来源的密钥都不出现在两种输出里。
#[tokio::test(flavor = "multi_thread")]
async fn reports_never_contain_secrets() {
    const TOKEN: &str = "synthetic-api-token-93";
    let secrets = [
        TOKEN,
        "synthetic-db-password",
        "synthetic-proxy-password",
        "synthetic-tmdb-secret",
        "synthetic-cookie-two",
        "synthetic-basic",
        "synthetic-json",
        "AAsyntheticsyntheticsyntheticsynthetic",
    ];
    let mut bench = Bench::new();
    for (name, value) in [
        ("DB_POSTGRESQL_PASSWORD", secrets[1].to_owned()),
        ("PROXY_HOST", format!("user:{}@127.0.0.1:7890", secrets[2])),
        ("TMDB_API_KEY", secrets[3].to_owned()),
    ] {
        bench.values.insert(name.to_owned(), value.into());
    }
    let lines = [
        format!("裸露的 {TOKEN}"),
        format!("数据库 {}", secrets[1]),
        format!("路径 /{}/x", secrets[3]),
        format!("Cookie: a=1; b={}", secrets[4]),
        format!("Authorization: Basic {}", secrets[5]),
        format!("{{\"api_key\": \"{}\"}}", secrets[6]),
        format!("https://api.telegram.org/bot123456789:{}/x", secrets[7]),
    ];
    let lines = lines.map(|line| format!("【ERROR】2026-12-22 07:00:00 error {line}"));
    let lines = lines.join("\n");
    bench.sandbox.write("conf/logs/moviepilot.log", &lines);
    // 链接指向日志目录之外的内容，不读。
    bench.sandbox.write("outside.txt", "error 目录之外\n");
    let link = bench.sandbox.0.join("conf/logs/moviepilot.stdout.log");
    std::os::unix::fs::symlink(bench.sandbox.0.join("outside.txt"), link).unwrap();
    let mut ports = bench.ports();
    let error = format!("连接失败 {}", secrets[1]);
    ports.runtime = Some(runtime(vec![ModuleIssue {
        id: "EmbyModule".to_owned(),
        name: "Emby".to_owned(),
        kind: "mediaserver".to_owned(),
        failed: false,
        errors: vec![("甲".to_owned(), error)],
    }]));
    let report = Doctor::new(ports).run(true).await.unwrap();
    assert!(report.find("config.proxy_format").is_some());
    assert!(report.find("modules.runtime_unhealthy").is_some());
    let logs = report.find("logs.moviepilot.recent_errors").unwrap();
    assert_eq!(logs.detail.lines().count(), 7, "{}", logs.detail);
    for output in [report.to_json(true).to_string(), report.to_text()] {
        assert!(!output.contains("目录之外"));
        for secret in secrets {
            assert!(!output.contains(secret), "{secret}：{output}");
        }
    }
}

fn interpreter(code: i32, stdout: &str) -> Arc<dyn ToolRunner> {
    Arc::new(Interpreter(Some(ToolOutput {
        code,
        stdout: stdout.to_owned(),
        stderr: "解释器自己的输出".to_owned(),
    })))
}

/// 外部组件：解释器、模块与资源包。
#[tokio::test(flavor = "multi_thread")]
async fn external_components() {
    let platform = r#""tag": "cp314", "system": "linux", "machine": "x86_64""#;
    let healthy = format!("{{{platform}, \"missing\": []}}\n");
    let incomplete = format!("{{{platform}, \"missing\": [\"ruamel.yaml\"]}}\n");
    let mut bench = Bench::new();
    let mut ports = bench.ports();
    let mut detail = Vec::new();
    for (step, tools) in [
        Arc::new(Interpreter(None)) as Arc<dyn ToolRunner>,
        interpreter(1, ""),
        interpreter(0, "不是 JSON"),
        interpreter(0, &incomplete),
        interpreter(0, &healthy),
        interpreter(0, &healthy),
        interpreter(0, &healthy),
    ]
    .into_iter()
    .enumerate()
    {
        ports.tools = tools;
        if step == 5 {
            let site = "app/app/application/site";
            bench
                .sandbox
                .write(&format!("{site}/user.sites.v3.bin"), "");
            let library = "sites.cpython-314-x86_64-linux-gnu.so";
            bench.sandbox.write(&format!("{site}/{library}"), "");
        }
        if step == 6 {
            let none: Issues = Arc::new(|| Ok(Vec::new()));
            let reason = Some("启动超时".to_owned());
            ports.runtime = Some(Arc::new(Running(none, reason)));
        }
        let report = Doctor::new(ports.clone()).run(false).await.unwrap();
        let found = report
            .findings
            .iter()
            .find(|finding| finding.id.starts_with("dependencies."))
            .unwrap();
        assert!(!found.detail.contains("解释器自己的输出"));
        detail.push((found.id == "dependencies.core", found.detail.clone()));
    }
    let root = bench.sandbox.0.display();
    let site = format!("{root}/app/app/application/site");
    let files = "user.sites.v3.bin, sites.cpython-314-x86_64-linux-gnu.so";
    let want = [
        (false, "解释器 python3.14 不存在或不可执行。".to_owned()),
        (false, "解释器 python3.14 无法运行，退出码 1。".to_owned()),
        (false, "解释器 python3.14 无法运行，退出码 0。".to_owned()),
        (
            false,
            format!("缺少 Python 模块：ruamel.yaml；站点资源目录 {site} 缺少文件：{files}。"),
        ),
        (false, format!("站点资源目录 {site} 缺少文件：{files}。")),
        (
            true,
            format!(
                "解释器：python3.14；模块：Crypto, cryptography, requests, ruamel.yaml；站点资源目录：{site}。"
            ),
        ),
        (false, "站点资源辅助进程未就绪：启动超时。".to_owned()),
    ];
    assert_eq!(detail, want);
}

/// 改写的检查：容器里的重启声明、不起作用的多进程与安全模式。
#[tokio::test(flavor = "multi_thread")]
async fn rewritten_checks() {
    let mut bench = Bench::new();
    bench.docker = true;
    bench.sandbox.write("config/x", "");
    bench.sandbox.write("usr/local/bin/moviepilot", "");
    bench.values.insert("API_WORKERS".to_owned(), 4.into());
    let safe = "MOVIEPILOT_SAFE_MODE".to_owned();
    bench.values.insert(safe, true.into());
    let mut ports = bench.ports();
    let report = Doctor::new(ports.clone()).run(false).await.unwrap();
    let docker = report.find("docker.runtime").unwrap();
    assert!(
        docker.detail.contains("MOVIEPILOT_RESTART_MANAGED"),
        "{}",
        docker.detail
    );
    assert_eq!(docker.context["restart_managed"], false);
    for id in ["startup.process_topology", "startup.safe_mode"] {
        let found = report.find(id).unwrap();
        assert!(
            !found.affects_report && found.severity == Severity::Warn,
            "{id}"
        );
    }
    assert_eq!(report.environment["runtime"], "Docker");
    ports.restart_managed = true;
    let report = Doctor::new(ports).run(false).await.unwrap();
    let docker = report.find("docker.runtime").unwrap();
    assert!(
        docker
            .detail
            .ends_with("内建重启：已声明由外部管理器重新拉起")
    );
}
