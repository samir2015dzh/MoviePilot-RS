//! 执行 PostgreSQL 客户端工具：独立进程组、限时、停机即结束并回收，输出有界。

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

use super::BackupError;
use crate::{BoxFuture, StopSignal};

/// 每路输出最多保留的字节数；其余读出后丢弃，避免子进程因管道写满而卡住。
const OUTPUT_LIMIT: usize = 64 * 1024;
/// 子进程结束后等待输出管道关闭的上限（可能还被脱离进程组的后代占用）。
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 一次客户端命令。口令只能放在 `env` 里，不能出现在 `args`。
pub struct ToolCommand {
    /// 可执行文件路径。
    pub program: PathBuf,
    /// 参数。
    pub args: Vec<OsString>,
    /// 覆盖的环境变量。
    pub env: Vec<(&'static str, String)>,
    /// 不继承的环境变量。
    pub env_remove: Vec<&'static str>,
    /// 作为标准输入的已打开文件，没有时为空输入。
    pub stdin: Option<File>,
    /// 执行时限。
    pub timeout: Duration,
}

impl std::fmt::Debug for ToolCommand {
    /// 只显示环境变量名，不显示值。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<&str> = self.env.iter().map(|(name, _)| *name).collect();
        f.debug_struct("ToolCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &env)
            .finish_non_exhaustive()
    }
}

/// 命令结束后的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutput {
    /// 退出码；被信号结束时为负的信号值（同 Python `returncode`）。
    pub code: i32,
    /// 标准输出（截断到上限）。
    pub stdout: String,
    /// 标准错误（截断到上限）。
    pub stderr: String,
}

/// 查找并执行客户端工具的端口，测试可替换。
pub trait ToolRunner: Send + Sync {
    /// 按名称或路径定位可执行文件（Python `shutil.which`）。
    fn resolve(&self, tool: &str) -> Option<PathBuf>;

    /// 执行命令并等待退出。
    fn run(&self, command: ToolCommand) -> BoxFuture<'_, Result<ToolOutput, BackupError>>;
}

/// 真实的子进程执行器。
#[derive(Debug, Clone, Default)]
pub struct SystemTools {
    stop: StopSignal,
}

impl SystemTools {
    /// 停止信号发出后，在途子进程立即结束，之后的命令不再启动。
    #[must_use]
    pub fn new(stop: StopSignal) -> Self {
        Self { stop }
    }
}

impl ToolRunner for SystemTools {
    fn resolve(&self, tool: &str) -> Option<PathBuf> {
        if tool.contains('/') {
            let path = Path::new(tool);
            return executable(path).then(|| path.to_owned());
        }
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(tool))
            .find(|path| executable(path))
    }

    fn run(&self, command: ToolCommand) -> BoxFuture<'_, Result<ToolOutput, BackupError>> {
        Box::pin(run(&self.stop, command))
    }
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// 子进程所在的进程组；未正常结束就离开作用域（超时、停机、任务取消）时整组杀掉。
struct Group(Option<Pid>);

impl Group {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn run(stop: &StopSignal, command: ToolCommand) -> Result<ToolOutput, BackupError> {
    if stop.stopped() {
        return Err(BackupError::Stopped);
    }
    let tool = command.program.file_name().map_or_else(
        || "数据库客户端".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut child = Command::new(&command.program);
    child
        .args(&command.args)
        .stdin(command.stdin.map_or_else(Stdio::null, Stdio::from))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for name in command.env_remove {
        child.env_remove(name);
    }
    child.envs(command.env);
    let mut child = child
        .spawn()
        .map_err(|e| BackupError::io(&format!("启动 {tool} "), e))?;
    let mut group = Group(
        child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw),
    );
    let stdout = tokio::spawn(capture(child.stdout.take()));
    let stderr = tokio::spawn(capture(child.stderr.take()));
    let failure = tokio::select! {
        status = child.wait() => {
            // 已回收，进程号可能被复用，不能再向它发信号。
            group.0 = None;
            let status = status.map_err(|e| BackupError::io(&format!("等待 {tool} 退出"), e))?;
            return Ok(ToolOutput {
                code: status.code().or_else(|| status.signal().map(|s| -s)).unwrap_or(-1),
                stdout: collect(stdout).await,
                stderr: collect(stderr).await,
            });
        }
        () = stop.wait() => BackupError::Stopped,
        () = tokio::time::sleep(command.timeout) => BackupError::failed(format!(
            "{tool} 执行超过 {} 秒，已终止",
            command.timeout.as_secs()
        )),
    };
    group.kill();
    let _ = child.wait().await;
    stdout.abort();
    stderr.abort();
    Err(failure)
}

/// 读完整路输出，只保留开头一段。
async fn capture<R: AsyncRead + Unpin>(stream: Option<R>) -> Vec<u8> {
    let mut kept = Vec::new();
    let Some(mut stream) = stream else {
        return kept;
    };
    let mut buffer = vec![0_u8; 8192];
    while let Ok(read) = stream.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let room = OUTPUT_LIMIT.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..read.min(room)]);
    }
    kept
}

async fn collect(task: tokio::task::JoinHandle<Vec<u8>>) -> String {
    let abort = task.abort_handle();
    match tokio::time::timeout(DRAIN_TIMEOUT, task).await {
        Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Err(_)) => String::new(),
        Err(_) => {
            abort.abort();
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str, timeout: Duration) -> ToolCommand {
        ToolCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: Vec::new(),
            env_remove: Vec::new(),
            stdin: None,
            timeout,
        }
    }

    fn alive(pid: &str) -> bool {
        // 已退出但未被回收的进程（僵尸）不算存活；孙进程由 init 回收，可能稍有延迟。
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit(')')
                .next()
                .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
        })
    }

    async fn assert_dead(file: &Path) {
        let pids = std::fs::read_to_string(file).expect("进程号");
        assert_eq!(pids.split_whitespace().count(), 2);
        for _ in 0..100 {
            if !pids.split_whitespace().any(alive) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("子进程仍在运行：{pids}");
    }

    fn pid_file(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mp94-{label}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn output_exit_codes_and_missing_tools() {
        let tools = SystemTools::default();
        let output = tools
            .run(shell(
                "echo out; echo err >&2; exit 3",
                Duration::from_mins(1),
            ))
            .await
            .unwrap();
        assert_eq!(
            (output.code, &*output.stdout, &*output.stderr),
            (3, "out\n", "err\n")
        );
        let output = tools
            .run(shell("kill -9 $$", Duration::from_mins(1)))
            .await
            .unwrap();
        assert_eq!(output.code, -9);
        // 输出远超上限时照常结束，只保留开头。
        let output = tools
            .run(shell(
                "head -c 3000000 /dev/zero | tr '\\0' x",
                Duration::from_mins(1),
            ))
            .await
            .unwrap();
        assert_eq!((output.code, output.stdout.len()), (0, OUTPUT_LIMIT));
        assert!(tools.resolve("sh").is_some());
        assert_eq!(tools.resolve("mp94-no-such-tool"), None);
        assert_eq!(tools.resolve("/etc/passwd"), None, "不可执行");
    }

    /// 超时与停机都结束整个进程组并回收，不留孤儿。
    #[tokio::test]
    async fn timeout_and_stop_kill_the_whole_group() {
        for stopping in [false, true] {
            let stop = StopSignal::default();
            let tools = SystemTools::new(stop.clone());
            let file = pid_file(if stopping { "stop" } else { "timeout" });
            let script = format!("sleep 300 & echo $$ $! > {}; wait", file.display());
            let timeout = Duration::from_secs(if stopping { 300 } else { 2 });
            let run = tokio::spawn({
                let tools = tools.clone();
                async move { tools.run(shell(&script, timeout)).await }
            });
            if stopping {
                while std::fs::read_to_string(&file).map_or(0, |t| t.split_whitespace().count()) < 2
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                stop.stop();
            }
            let error = run.await.unwrap().unwrap_err();
            if stopping {
                assert_eq!(error, BackupError::Stopped);
                let later = tools.run(shell("true", timeout)).await;
                assert_eq!(later, Err(BackupError::Stopped), "停止后不再启动");
            } else {
                assert_eq!(error.to_string(), "sh 执行超过 2 秒，已终止");
            }
            assert_dead(&file).await;
            let _ = std::fs::remove_file(&file);
        }
    }

    /// 等待方被取消（如定时任务中止）时同样结束子进程。
    #[tokio::test]
    async fn dropping_the_future_kills_the_group() {
        let file = pid_file("drop");
        let script = format!("sleep 300 & echo $$ $! > {}; wait", file.display());
        let run = tokio::spawn(async move {
            SystemTools::default()
                .run(shell(&script, Duration::from_mins(5)))
                .await
        });
        while std::fs::read_to_string(&file).map_or(0, |t| t.split_whitespace().count()) < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        run.abort();
        let _ = run.await;
        assert_dead(&file).await;
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn debug_output_hides_values() {
        let mut command = shell("true", Duration::from_secs(1));
        command.env.push(("PGPASSWORD", "synthetic-secret".into()));
        let text = format!("{command:?}");
        assert!(text.contains("PGPASSWORD") && !text.contains("synthetic-secret"));
    }
}
