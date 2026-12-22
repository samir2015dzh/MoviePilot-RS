//! 浏览器进程树清理（Linux `/proc`）。
//!
//! Playwright 让 Chromium 自成会话，渲染进程还会改写自己的环境区，单靠进程组、父子关系或环境标记都可能漏。
//! 所以同时用三种归属：环境里的归属标记、已知进程的后代、已知进程所在会话的其他成员。主进程崩溃时由工作进程
//! 按同样规则自行清理（`helper/_browser_tree.py`）。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

/// 归属标记的环境变量；每个工作进程的值唯一，浏览器进程继承。
pub(crate) const OWNER_ENV: &str = "MOVIEPILOT_BROWSER_OWNER";

/// 两次扫描的间隔。
const SCAN_INTERVAL: Duration = Duration::from_millis(20);

struct Process {
    parent: i32,
    session: i32,
    marked: bool,
}

/// 当前全部存活进程；读取期间退出的进程跳过，僵尸进程视为已退出。
fn snapshot(owner: &str) -> HashMap<i32, Process> {
    let expected = format!("{OWNER_ENV}={owner}");
    let mut found = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        let stat = String::from_utf8_lossy(&stat);
        // 进程名可能含空格和括号，从最后一个右括号之后取字段：状态、父进程、进程组、会话。
        let fields: Vec<&str> = stat
            .rsplit(')')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let number = |index: usize| fields.get(index).and_then(|f| f.parse::<i32>().ok());
        let (Some(parent), Some(session)) = (number(1), number(3)) else {
            continue;
        };
        if matches!(fields[0], "Z" | "X") {
            continue;
        }
        let marked = std::fs::read(entry.path().join("environ")).is_ok_and(|environ| {
            environ
                .split(|byte| *byte == 0)
                .any(|item| item == expected.as_bytes())
        });
        found.insert(
            pid,
            Process {
                parent,
                session,
                marked,
            },
        );
    }
    found
}

/// 归属于 `owner` 的存活进程。`sessions` 是已确认归属的会话：会话首进程先退出时，靠它找回其余成员。
fn members_of(owner: &str, sessions: &mut HashSet<i32>) -> HashSet<i32> {
    let processes = snapshot(owner);
    let mut members: HashSet<i32> = processes
        .iter()
        .filter(|(_, process)| process.marked)
        .map(|(pid, _)| *pid)
        .collect();
    loop {
        // 会话首进程不在归属内时，该会话属于本进程一侧（工作进程还没来得及自成会话），不能连带清理。
        sessions.extend(
            members
                .iter()
                .map(|pid| processes[pid].session)
                .filter(|session| members.contains(session)),
        );
        let extra: Vec<i32> = processes
            .iter()
            .filter(|(pid, process)| {
                !members.contains(pid)
                    && (members.contains(&process.parent) || sessions.contains(&process.session))
            })
            .map(|(pid, _)| *pid)
            .collect();
        if extra.is_empty() {
            return members;
        }
        members.extend(extra);
    }
}

/// 反复扫描并强杀归属于 `owner` 的进程，直到没有存活成员；超过时限仍有剩余时返回剩余数量。阻塞调用。
pub(crate) fn kill_tree(owner: &str, timeout: Duration) -> Result<(), usize> {
    let deadline = Instant::now() + timeout;
    let mut sessions = HashSet::new();
    loop {
        let remaining = members_of(owner, &mut sessions);
        if remaining.is_empty() {
            return Ok(());
        }
        for pid in &remaining {
            if let Some(pid) = Pid::from_raw(*pid) {
                // 扫描后已退出的进程返回 ESRCH，下一轮扫描会确认。
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        if Instant::now() >= deadline {
            return Err(remaining.len());
        }
        std::thread::sleep(SCAN_INTERVAL);
    }
}
