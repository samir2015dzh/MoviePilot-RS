//! 与 Python 版备份实现逐条对拍。
//!
//! `contracts/maintenance/backup.json` 由 `scripts/export_maintenance_contract.py` 导出。有意差异在比较处写明：
//! `pg_restore` 从标准输入读归档，命令行多一个 `--no-password`；客户端低于服务端时提前报错；
//! 两种不含用户输入的错误文本改为中文。

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jiff::civil::DateTime;
use mp_maintenance::BoxFuture;
use mp_maintenance::backup::{
    BackupArtifact, BackupBackend, BackupCheck, BackupError, BackupFiles, BackupName, BackupPolicy,
    Connection, DatabaseBackupService, PostgresBackup, ServiceOptions, ToolCommand, ToolOutput,
    ToolRunner,
};
use serde_json::{Value, json};

fn contract() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/maintenance/backup.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约 JSON")
}

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("mp94-contract-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn array(value: &Value) -> &[Value] {
    value.as_array().expect("数组")
}

fn text(value: &Value) -> &str {
    value.as_str().expect("文本")
}

fn strings(value: &Value) -> Vec<&str> {
    array(value).iter().map(text).collect()
}

fn time(value: &Value) -> DateTime {
    text(value).parse().expect("时间")
}

/// Python `isoformat()`：微秒为零时省略。
fn iso(at: DateTime) -> String {
    let micros = at.subsec_nanosecond() / 1000;
    let base = at.strftime("%Y-%m-%dT%H:%M:%S");
    if micros == 0 {
        base.to_string()
    } else {
        format!("{base}.{micros:06}")
    }
}

fn error_json(error: &BackupError) -> Value {
    let (kind, text) = match error {
        BackupError::InProgress => ("in_progress", error.to_string()),
        BackupError::Invalid(text) => ("invalid", text.clone()),
        // Python 的异常文本就是文件名。
        BackupError::NotFound(name) => ("not_found", name.clone()),
        BackupError::Stopped | BackupError::Failed(_) => ("failed", error.to_string()),
    };
    json!({"error": kind, "text": text})
}

/// 契约中记录的错误；两种 Python 内部异常的英文文本换成 Rust 的说明。
fn expected_error(case: &Value) -> Value {
    let mut text = text(&case["text"]).to_owned();
    if text.starts_with("time data '") {
        "数据库备份文件名中的时间无效：postgresql_20261322_030000.dump".clone_into(&mut text);
    } else if text == "date value out of range" {
        "数据库备份保留天数超出日期范围：99999999".clone_into(&mut text);
    }
    json!({"error": case["error"], "text": text})
}

#[test]
fn file_names_match_python() {
    let contract = contract();
    let cases = array(&contract["names"]);
    assert!(cases.len() > 30);
    for case in cases {
        let actual = match BackupName::parse(text(&case["name"])) {
            Ok(name) => json!({"name": name.name, "target": name.target, "db_type": name.db_type,
                "created_at": name.created_at().ok().map(iso)}),
            Err(error) => {
                let mut value = error_json(&error);
                value["name"] = case["name"].clone();
                value
            }
        };
        assert_eq!(&actual, case);
    }
}

#[test]
fn available_names_match_python() {
    let contract = contract();
    let cases = array(&contract["available"]);
    assert!(cases.len() > 10);
    for (index, case) in cases.iter().enumerate() {
        let sandbox = Sandbox::new(&format!("available-{index}"));
        for name in strings(&case["existing"]) {
            std::fs::write(sandbox.0.join(name), "x").unwrap();
        }
        let result = BackupFiles::new(sandbox.0.clone()).available_name(
            "postgresql",
            time(&case["now"]),
            text(&case["suffix"]),
            text(&case["target"]),
            case["version"].as_str(),
        );
        match result {
            Ok(name) => assert_eq!(json!(name), case["name"], "{case}"),
            Err(error) => assert_eq!(error_json(&error), expected_error(case), "{case}"),
        }
    }
}

/// 按步骤给定的结果应答的后端。
#[derive(Default)]
struct FakeBackend {
    plan: Mutex<Value>,
    calls: Mutex<Vec<&'static str>>,
}

impl FakeBackend {
    fn call(&self, name: &'static str) -> Value {
        self.calls.lock().unwrap().push(name);
        self.plan.lock().unwrap().clone()
    }
}

fn planned(plan: &Value, key: &str) -> Result<(), BackupError> {
    match plan[key].as_str() {
        Some(text) => Err(BackupError::Failed(text.to_owned())),
        None => Ok(()),
    }
}

impl BackupBackend for FakeBackend {
    fn db_type(&self) -> &'static str {
        "postgresql"
    }

    fn suffix(&self) -> &'static str {
        ".dump"
    }

    fn create<'a>(&'a self, destination: &'a Path) -> BoxFuture<'a, Result<(), BackupError>> {
        let plan = self.call("create");
        Box::pin(async move {
            std::fs::write(destination, text(&plan["content"])).unwrap();
            planned(&plan, "error")
        })
    }

    fn verify(&self, _artifact: File) -> BoxFuture<'_, Result<BackupCheck, BackupError>> {
        let plan = self.call("verify");
        Box::pin(async move {
            planned(&plan, "verify_error")?;
            Ok(BackupCheck {
                valid: plan["valid"].as_bool().unwrap(),
                method: "pg_restore --list".into(),
                detail: plan["detail"].as_str().map(str::to_owned),
            })
        })
    }

    fn restore(&self, mut artifact: File) -> BoxFuture<'_, Result<(), BackupError>> {
        let plan = self.call("restore");
        Box::pin(async move {
            let mut content = String::new();
            artifact.read_to_string(&mut content).unwrap();
            assert_eq!(content, "old", "校验之后从头读取");
            planned(&plan, "restore_error")
        })
    }
}

fn shape(root: &Path, item: &BackupArtifact) -> Value {
    assert_eq!(item.path, root.join(&item.name));
    json!({"name": item.name, "db_type": item.db_type, "created_at": iso(item.created_at),
           "size": item.size, "target": item.target})
}

/// 目录内的普通文件；内容不是预置的 `old` 时附权限。
fn left(root: &Path) -> Value {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Value::Null;
    };
    let mut names: Vec<(String, Value)> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            let mode = (std::fs::read_to_string(&path).unwrap() != "old").then(|| {
                format!(
                    "0o{:o}",
                    path.metadata().unwrap().permissions().mode() & 0o777
                )
            });
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            (name, json!(mode))
        })
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    json!(names)
}

#[tokio::test]
async fn service_steps_match_python() {
    let contract = contract();
    let scenarios = array(&contract["service"]);
    assert!(scenarios.len() >= 20);
    for (index, scenario) in scenarios.iter().enumerate() {
        let sandbox = Sandbox::new(&format!("service-{index}"));
        let root = sandbox.0.join("backup");
        let (files, dirs) = (strings(&scenario["files"]), strings(&scenario["dirs"]));
        if !files.is_empty() || !dirs.is_empty() {
            std::fs::create_dir(&root).unwrap();
        }
        for name in files {
            std::fs::write(root.join(name), "old").unwrap();
        }
        for name in dirs {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let backend = Arc::new(FakeBackend::default());
        let clock = Arc::new(Mutex::new(DateTime::constant(2026, 1, 1, 0, 0, 0, 0)));
        let (days, count) = (
            scenario["retention_days"].as_i64().unwrap(),
            scenario["max_count"].as_i64().unwrap(),
        );
        let (policy_root, now) = (root.clone(), Arc::clone(&clock));
        let service = DatabaseBackupService::new(
            backend.clone(),
            Arc::new(move || BackupPolicy::new(policy_root.clone(), days, count)),
            ServiceOptions {
                clock: Arc::new(move || *now.lock().unwrap()),
                version: scenario["version"].as_str().map(str::to_owned),
                ..ServiceOptions::default()
            },
        );
        for (number, step) in array(&scenario["steps"]).iter().enumerate() {
            let label = format!("{} 第 {} 步", scenario["name"], number + 1);
            *clock.lock().unwrap() = time(&step["now"]);
            backend.plan.lock().unwrap().clone_from(&step["backend"]);
            backend.calls.lock().unwrap().clear();
            let name = step["name"].as_str().unwrap_or_default();
            let result = match text(&step["op"]) {
                "create" => service.create().await.map(|item| shape(&root, &item)),
                "list" => service
                    .list()
                    .await
                    .map(|items| items.iter().map(|item| shape(&root, item)).collect()),
                "verify" => service.verify(name).await.map(|check| {
                    json!({"valid": check.valid, "method": check.method, "detail": check.detail})
                }),
                "delete" => service.delete(name).await.map(|()| Value::Null),
                "restore" => service.restore(name).await.map(|item| shape(&root, &item)),
                op => panic!("未知操作 {op}"),
            };
            match &result {
                Ok(value) => {
                    assert!(step.get("error").is_none(), "{label}：{value}");
                    assert_eq!(value, &step["value"], "{label}");
                }
                Err(error) => assert_eq!(error_json(error), expected_error(step), "{label}"),
            }
            assert_eq!(
                json!(*backend.calls.lock().unwrap()),
                step["calls"],
                "{label}"
            );
            assert_eq!(left(&root), step["left"], "{label}");
            if let Some(mode) = step["root_mode"].as_str() {
                let actual = root.metadata().unwrap().permissions().mode() & 0o777;
                assert_eq!(format!("0o{actual:o}"), mode, "{label}");
            }
            if step["op"] == "create" {
                let attempt = service.last_attempt().expect("有尝试记录");
                assert_eq!(attempt.finished_at, time(&step["now"]), "{label}");
                assert_eq!(attempt.result.is_ok(), result.is_ok(), "{label}");
            }
        }
    }
}

/// 记录命令并按契约应答的执行器。
struct FakeTools {
    case: Value,
    commands: Mutex<VecDeque<Value>>,
}

impl ToolRunner for FakeTools {
    fn resolve(&self, tool: &str) -> Option<PathBuf> {
        self.case["tools"][tool].as_str().map(PathBuf::from)
    }

    fn run(&self, command: ToolCommand) -> BoxFuture<'_, Result<ToolOutput, BackupError>> {
        Box::pin(async move {
            let args: Vec<String> = command
                .args
                .iter()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect();
            for name in ["PGPASSWORD", "PGSSLMODE"] {
                assert!(command.env_remove.contains(&name), "不继承 {name}");
            }
            let env: serde_json::Map<String, Value> = command
                .env
                .iter()
                .filter(|(name, _)| name.starts_with("PG"))
                .map(|(name, value)| ((*name).to_owned(), json!(value)))
                .collect();
            self.commands
                .lock()
                .unwrap()
                .push_back(json!({"program": command.program, "args": args, "env": env}));
            let field = |key: &str| self.case[key].as_str().unwrap_or_default().to_owned();
            if args == ["--version"] {
                return Ok(ToolOutput {
                    code: i32::try_from(self.case["version_code"].as_i64().unwrap()).unwrap(),
                    stdout: field("version"),
                    stderr: String::new(),
                });
            }
            assert_eq!(command.stdin.is_some(), self.case["op"] != "create");
            if self.case["op"] == "create" {
                let path = Path::new(&args[args.iter().position(|a| a == "--file").unwrap() + 1]);
                match self.case["content"].as_str() {
                    Some(content) => std::fs::write(path, content).unwrap(),
                    None => std::fs::remove_file(path).unwrap(),
                }
            }
            Ok(ToolOutput {
                code: i32::try_from(self.case["code"].as_i64().unwrap()).unwrap(),
                stdout: field("stdout"),
                stderr: field("stderr"),
            })
        })
    }
}

/// Python 命令换成 Rust 的写法：`pg_restore` 不带归档路径，连接参数后加 `--no-password`。
fn expected_command(command: &Value) -> Value {
    let mut args: Vec<&str> = strings(&command["args"]).into_iter().collect();
    if !args.contains(&"--file") {
        args.retain(|arg| *arg != "<artifact>");
    }
    if args.contains(&"--username") {
        args.push("--no-password");
    }
    json!({"program": command["program"], "args": args, "env": command["env"]})
}

#[tokio::test]
async fn tool_selection_and_commands_match_python() {
    let contract = contract();
    let sandbox = Sandbox::new("tools");
    let cases = array(&contract["tools"]);
    assert!(cases.len() > 50);
    let mut refused_early = 0;
    for case in cases {
        let label = &case["name"];
        let path = sandbox.0.join("artifact");
        let file = File::create(&path).unwrap();
        let tools = Arc::new(FakeTools {
            case: case.clone(),
            commands: Mutex::default(),
        });
        let connection = &case["connection"];
        let field = |key: &str| connection[key].as_str().unwrap_or_default().to_owned();
        let server = case["server"].as_u64().map(|n| u32::try_from(n).unwrap());
        let backend = PostgresBackup::new(
            Connection {
                host: field("host"),
                port: connection["port"]
                    .as_i64()
                    .map(|port| port.to_string())
                    .unwrap_or_default(),
                username: field("username"),
                database: field("database"),
                password: field("password"),
                ssl: Vec::new(),
            },
            Arc::new(move || Box::pin(async move { Ok(server) })),
            tools.clone(),
        );
        let result = match text(&case["op"]) {
            "create" => backend.create(&path).await.map(|()| Value::Null),
            "restore" => backend.restore(file).await.map(|()| Value::Null),
            "verify" => backend.verify(file).await.map(|check| {
                json!({"valid": check.valid, "method": check.method, "detail": check.detail})
            }),
            op => panic!("未知操作 {op}"),
        };
        let mut commands: Vec<Value> = tools.commands.lock().unwrap().iter().cloned().collect();
        for arg in commands
            .iter_mut()
            .flat_map(|c| c["args"].as_array_mut().unwrap())
        {
            if arg == path.to_str().unwrap() {
                *arg = json!("<artifact>");
            }
        }
        let mut expected: Vec<Value> = array(&case["commands"])
            .iter()
            .map(expected_command)
            .collect();
        for command in &commands {
            let args = command["args"].to_string();
            assert!(!args.contains("synthetic"), "{label}：口令不进命令行");
        }
        if let Err(error) = &result
            && error.to_string().contains("客户端版本低于")
        {
            // Python 照样执行，由 `pg_dump` 自己以非零退出码失败。
            refused_early += 1;
            assert_eq!(case["op"], "create", "{label}");
            assert_eq!(case["value"], Value::Null, "{label}");
            expected.pop();
            assert_eq!(commands, expected, "{label}");
            continue;
        }
        assert_eq!(commands, expected, "{label}");
        match result {
            Ok(value) => assert_eq!(Some(&value), case.get("value"), "{label}"),
            Err(error) => assert_eq!(error_json(&error), expected_error(case), "{label}"),
        }
    }
    assert_eq!(refused_early, 3);
}
