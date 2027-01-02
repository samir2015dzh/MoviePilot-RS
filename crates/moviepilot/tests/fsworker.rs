//! `moviepilot fsworker` 子命令与 Python `fsworker.py` 的协议比对，以及父进程客户端。
//!
//! `contracts/fsworker/protocol.json` 由 `scripts/export_runtime_contract.py` 在临时目录树上运行真实的
//! Python worker 导出：同一棵树、同一串输入，规范化后的输出行必须逐字节相同。规范化（两边相同）：
//! 根目录换成 `<root>`，抹掉设备号、inode、ctime，目录与符号链接的时间和大小。

use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use mp_fsworker::json::{self, PyInt, PyValue};
use mp_fsworker::pystr::PyStr;
use mp_fsworker::{CopyOutcome, FsError, FsProxy, FsProxySettings};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_moviepilot");

fn fixture() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/fsworker/protocol.json");
    serde_json::from_str(&fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

/// 测试专用的临时目录（ASCII 路径），离开作用域时删除。
struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("fsworker-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn build_tree(root: &Path, tree: &Value) {
    for entry in tree.as_array().unwrap() {
        let path = root.join(PathBuf::from(OsString::from_vec(unhex(
            entry["path_hex"].as_str().unwrap(),
        ))));
        match entry["type"].as_str().unwrap() {
            "dir" => fs::create_dir(&path).unwrap(),
            "file" => {
                let mut file = File::create(&path).unwrap();
                file.write_all(entry["content"].as_str().unwrap().as_bytes())
                    .unwrap();
                let ns = entry["mtime_ns"].as_u64().unwrap();
                let at = SystemTime::UNIX_EPOCH + Duration::from_nanos(ns);
                file.set_times(FileTimes::new().set_accessed(at).set_modified(at))
                    .unwrap();
            }
            "symlink" => {
                std::os::unix::fs::symlink(entry["target"].as_str().unwrap(), &path).unwrap();
            }
            other => panic!("未知条目 {other}"),
        }
    }
}

fn set(items: &mut [(PyStr, PyValue)], key: &str, value: PyValue) {
    if let Some(slot) = items.iter_mut().find(|(k, _)| k.eq_str(key)) {
        slot.1 = value;
    }
}

fn truthy(items: &[(PyStr, PyValue)], key: &str) -> bool {
    items
        .iter()
        .any(|(k, v)| k.eq_str(key) && matches!(v, PyValue::Bool(true)))
}

/// 与导出脚本 `normalize_fs_line` 相同的规范化。
fn normalize(line: &str, root: &str) -> String {
    let text: Vec<u32> = line
        .replace(root, "<root>")
        .chars()
        .map(u32::from)
        .collect();
    let mut value = json::loads(&text).expect("worker 输出必须是 JSON");
    if let PyValue::Dict(items) = &mut value
        && let Some((_, PyValue::Dict(result))) = items.iter_mut().find(|(k, _)| k.eq_str("result"))
        && result.iter().any(|(k, _)| k.eq_str("dev"))
        && result.iter().any(|(k, _)| k.eq_str("ino"))
    {
        let zero = || PyValue::Int(PyInt::Small(0));
        set(result, "dev", zero());
        set(result, "ino", zero());
        set(result, "ctime_ns", zero());
        if truthy(result, "is_dir") || truthy(result, "is_symlink") {
            set(result, "mtime", zero());
            set(result, "mtime_ns", zero());
            set(result, "size", zero());
        }
    }
    json::dumps(&value)
}

#[test]
fn protocol_matches_python_worker() {
    let doc = fixture();
    let temp = TempRoot::new("protocol");
    build_tree(&temp.0, &doc["tree"]);
    let root = temp.0.to_str().expect("ASCII 根目录").to_owned();
    let input: String = doc["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<String>()
        .replace("<root>", &root);

    let mut child = Command::new(BIN)
        .arg("fsworker")
        .current_dir(&temp.0)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "子命令不能输出日志");
    let stdout = String::from_utf8(output.stdout).expect("输出只含 ASCII");
    let lines: Vec<&str> = stdout.strip_suffix('\n').unwrap().split('\n').collect();
    let expected: Vec<&str> = doc["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let actual: Vec<String> = lines.iter().map(|line| normalize(line, &root)).collect();
    for (index, (a, e)) in actual.iter().zip(&expected).enumerate() {
        assert_eq!(a, e, "第 {index} 行");
    }
    assert_eq!(actual.len(), expected.len());

    let mut survivors: Vec<Vec<u32>> = fs::read_dir(&temp.0)
        .unwrap()
        .map(|e| {
            PyStr::from_fs_bytes(std::os::unix::ffi::OsStrExt::as_bytes(
                e.unwrap().file_name().as_os_str(),
            ))
            .0
        })
        .collect();
    survivors.sort();
    let survivors: Vec<String> = survivors
        .into_iter()
        .map(|cps| PyStr(cps).to_string_lossy())
        .collect();
    let expected: Vec<String> = doc["root_after"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(survivors, expected);
}

fn proxy(program: &str, args: &[&str], timeout: f64) -> FsProxy {
    let settings = FsProxySettings {
        enabled: true,
        timeout,
        stall_timeout: timeout,
    };
    FsProxy::new(
        PathBuf::from(program),
        args.iter().map(OsString::from).collect(),
        Arc::new(move || settings.clone()),
    )
}

#[tokio::test]
async fn client_round_trips_through_subcommand() {
    let temp = TempRoot::new("client");
    let root = &temp.0;
    fs::create_dir(root.join("media")).unwrap();
    fs::write(root.join("media/a.mkv"), vec![7u8; 300_000]).unwrap();
    fs::write(root.join("media/b.SRT"), b"1").unwrap();
    let fs_proxy = proxy(BIN, &["fsworker"], 30.0);

    assert!(fs_proxy.ping().await.unwrap());
    let info = fs_proxy.stat(&root.join("media/a.mkv")).await.unwrap();
    assert_eq!(
        (info.size, info.is_file, info.is_dir),
        (300_000, true, false)
    );
    assert!(info.mtime_ns.is_some());
    assert!(!fs_proxy.exists(&root.join("missing")).await.unwrap());
    let err = fs_proxy.stat(&root.join("missing")).await.unwrap_err();
    assert_eq!(
        err,
        FsError::Os {
            errno: 2,
            message: "No such file or directory".into()
        }
    );
    assert_eq!(
        fs_proxy.listdir(&root.join("media")).await.unwrap(),
        vec![PathBuf::from("a.mkv"), PathBuf::from("b.SRT")]
    );
    assert!(fs_proxy.has_file_suffix(root, &[".srt"]).await.unwrap());
    let counts = fs_proxy.count_entries(root, 10_000).await.unwrap();
    assert_eq!((counts.file_count, counts.dir_count), (2, 1));

    let mut seen = Vec::new();
    let mut progress = |value: f64| seen.push(value);
    let outcome = fs_proxy
        .copy(
            &root.join("media/a.mkv"),
            &root.join("copy.mkv"),
            Some(&mut progress),
            None,
            Some(65_536),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        CopyOutcome::Copied {
            copied: 300_000,
            total: 300_000
        }
    );
    assert_eq!(seen.first().copied(), Some(0.0));
    let copied = fs_proxy.stat(&root.join("copy.mkv")).await.unwrap();
    assert_eq!(copied.mtime_ns, info.mtime_ns, "复制保留修改时间");

    // 取消：首个 0% 进度后即中止。
    let cancel = || true;
    let aborted = fs_proxy
        .copy(
            &root.join("media/a.mkv"),
            &root.join("cancel.mkv"),
            None,
            Some(&cancel),
            None,
        )
        .await
        .unwrap();
    assert_eq!(aborted, CopyOutcome::Aborted);

    assert!(
        fs_proxy
            .rename(&root.join("copy.mkv"), &root.join("media/c.mkv"))
            .await
            .unwrap()
    );
    assert_eq!(
        fs_proxy
            .realpath(&root.join("media/../media/c.mkv"))
            .await
            .unwrap(),
        root.join("media/c.mkv")
    );
    assert!(fs_proxy.unlink(&root.join("media/c.mkv")).await.unwrap());
    assert!(fs_proxy.rmtree(&root.join("media")).await.unwrap());
    assert!(!root.join("media").exists());
    fs_proxy.close().await;
}

/// 复制没结束时，查询照常返回。
#[tokio::test]
async fn queries_do_not_wait_for_a_running_copy() {
    let temp = TempRoot::new("parallel");
    let source = temp.0.join("source");
    // 从管道复制：没有写入方就一直等着。
    let made = Command::new("mkfifo").arg(&source).status().unwrap();
    assert!(made.success());
    let fs_proxy = Arc::new(proxy(BIN, &["fsworker"], 30.0));
    let copying = tokio::spawn({
        let (fs_proxy, source) = (Arc::clone(&fs_proxy), source.clone());
        let target = temp.0.join("target");
        async move { fs_proxy.copy(&source, &target, None, None, None).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let query = fs_proxy.exists(&source);
    let found = tokio::time::timeout(Duration::from_secs(10), query).await;
    assert_eq!(found.expect("查询被复制挡住"), Ok(true));
    assert!(!copying.is_finished());
    let path = source.clone();
    let write = tokio::task::spawn_blocking(move || fs::write(path, b"data"));
    copying.await.unwrap().unwrap();
    write.await.unwrap().unwrap();
    assert_eq!(fs::read(temp.0.join("target")).unwrap(), b"data");
    fs_proxy.close().await;
}

#[tokio::test]
async fn unresponsive_worker_times_out_and_is_replaced() {
    // `sleep` 读不到请求也不回应，模拟卡死的挂载。
    let fs_proxy = proxy("sleep", &["1000"], 0.3);
    let err = fs_proxy.ping().await.unwrap_err();
    assert_eq!(err.errno(), 110);
    assert_eq!(
        err.to_string(),
        "[Errno 110] 文件系统操作超过 0.3 秒无响应，挂载可能已无响应"
    );
    // 回收后下一次调用重新拉起子进程，仍然超时而不是挂起。
    assert!(matches!(
        fs_proxy.ping().await,
        Err(FsError::Timeout { .. })
    ));
    fs_proxy.close().await;
}

/// 代理进程单独成组：终端 Ctrl+C 或发给主进程整组的停止信号打断不了正在移动的文件。
#[tokio::test]
async fn worker_leads_its_own_process_group() {
    // 同时运行的其他测试也会启动 fsworker，用单独的路径认出这里启动的。
    let temp = TempRoot::new("group");
    let program = temp.0.join("moviepilot");
    std::os::unix::fs::symlink(BIN, &program).unwrap();
    let program = program.to_str().unwrap();
    let fs_proxy = proxy(program, &["fsworker"], 30.0);
    assert!(fs_proxy.ping().await.unwrap());
    let expected = format!("{program}\0fsworker\0");
    let mut found = 0;
    for entry in fs::read_dir("/proc").unwrap() {
        let path = entry.unwrap().path();
        let command = fs::read(path.join("cmdline")).unwrap_or_default();
        let stat = fs::read_to_string(path.join("stat")).unwrap_or_default();
        // 右括号之后依次是状态、父进程号、进程组号
        let Some((_, rest)) = stat.rsplit_once(") ") else {
            continue;
        };
        let fields: Vec<&str> = rest.split(' ').collect();
        if command == expected.as_bytes() {
            assert_eq!(path.file_name().unwrap().to_str(), Some(fields[2]));
            found += 1;
        }
    }
    assert_eq!(found, 1, "应当正好有一个代理进程");
    fs_proxy.close().await;
}
