//! 进程列表与网络流量（Python `SystemUtils` 借助 psutil 读取的部分），只读 Linux `/proc`。
//!
//! 只读每个进程的 `stat`、`statm` 与 `exe` 链接，从不读取 `cmdline` 与 `environ`：命令行参数和环境变量里常有口令。
//! 读不到的进程（已退出、无权限）跳过；没有 `/proc` 时两者都是错误，接口为 500，与 Python 读取失败时相同。
//!
//! 与 Python 的差异：内核只保存进程名的前 15 个字节，psutil 用命令行的第一个参数补全，这里用可执行文件的名称补全；
//! 两者都要求以截断的名称开头，解释器运行的脚本等补不全时保留截断的名称。

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use jiff::Timestamp;
use serde_json::{Value, json};

/// 内核保存的进程名长度。
const COMM_LENGTH: usize = 15;
const SECONDS_PER_DAY: i64 = 24 * 60 * 60;
const MIB: f64 = 1024.0 * 1024.0;

/// 全部非僵尸进程，按进程号排列（Python `SystemUtils.processes`）。
///
/// # Errors
///
/// 读不到 `/proc`，或其中没有进程。
pub fn processes(root: &Path, now: Timestamp) -> io::Result<Vec<Value>> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut pids = Vec::new();
    for entry in std::fs::read_dir(root)? {
        if let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            pids.push(pid);
        }
    }
    if pids.is_empty() {
        return Err(invalid("没有进程信息"));
    }
    let boot = boot_time(root)?.ok_or_else(|| invalid("没有系统启动时刻"))?;
    pids.sort_unstable();
    Ok(pids
        .into_iter()
        .filter_map(|pid: u32| process(&root.join(pid.to_string()), pid, boot, now))
        .collect())
}

/// 系统启动时刻（Unix 秒）。
fn boot_time(root: &Path) -> io::Result<Option<u64>> {
    let text = std::fs::read_to_string(root.join("stat"))?;
    let line = text.lines().find_map(|line| line.strip_prefix("btime"));
    Ok(line.and_then(|value| value.trim().parse().ok()))
}

#[allow(clippy::cast_precision_loss)]
fn process(directory: &Path, pid: u32, boot: u64, now: Timestamp) -> Option<Value> {
    let stat = std::fs::read(directory.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    // 进程名可能含空格与括号，取第一个左括号到最后一个右括号。
    let (head, rest) = stat.rsplit_once(')')?;
    let (_, name) = head.split_once('(')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if *fields.first()? == "Z" {
        return None;
    }
    let ticks: u64 = fields.get(19)?.parse().ok()?;
    let created = boot + ticks / rustix::param::clock_ticks_per_second().max(1);
    let elapsed = now.as_second() - i64::try_from(created).ok()?;
    let statm = std::fs::read_to_string(directory.join("statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let rss = pages.saturating_mul(rustix::param::page_size() as u64);
    Some(json!({
        "pid": pid,
        "name": full_name(directory, name),
        "status": null,
        "cpu": 0.0,
        "memory": format!("{:.1}", rss as f64 / MIB).parse::<f64>().ok()?,
        "create_time": 0.0,
        // `timedelta.seconds` 不含整天。
        "run_time": elapsed.rem_euclid(SECONDS_PER_DAY) as f64,
    }))
}

/// 补全被内核截断的进程名。
fn full_name(directory: &Path, name: &str) -> String {
    if name.len() >= COMM_LENGTH
        && let Ok(target) = std::fs::read_link(directory.join("exe"))
        && let Some(file) = target.file_name().and_then(|file| file.to_str())
    {
        let file = file.strip_suffix(" (deleted)").unwrap_or(file);
        if file.starts_with(name) {
            return file.to_owned();
        }
    }
    name.to_owned()
}

/// 每个网卡的累计字节数：上行与下行。
pub type Traffic = BTreeMap<String, [u64; 2]>;

/// 读取各网卡的累计字节数。
///
/// # Errors
///
/// 读不到、格式不符或没有网卡。
pub fn traffic(root: &Path) -> io::Result<Traffic> {
    let text = std::fs::read_to_string(root.join("net/dev"))?;
    let traffic: Option<Traffic> = text
        .lines()
        .skip(2)
        .map(|line| {
            let (name, fields) = line.rsplit_once(':')?;
            let fields: Vec<u64> = fields
                .split_whitespace()
                .map(|field| field.parse().ok())
                .collect::<Option<_>>()?;
            Some((name.trim().to_owned(), [*fields.get(8)?, *fields.first()?]))
        })
        .collect();
    traffic
        .filter(|traffic| !traffic.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "没有可用的网卡统计"))
}

/// 两次采样之间的上行与下行字节数。
///
/// 计数变小时视为回绕，加上原来的值（psutil `nowrap`）；期间消失的网卡使结果变小，可能为负，与 Python 相同。
#[must_use]
pub fn difference(before: &Traffic, after: &Traffic) -> [i64; 2] {
    let sum = |values: &mut dyn Iterator<Item = u64>| -> i128 { values.map(i128::from).sum() };
    [0, 1].map(|field| {
        let old = sum(&mut before.values().map(|counts| counts[field]));
        let new = sum(&mut after.iter().flat_map(|(name, counts)| {
            let known = before.get(name).map_or(0, |counts| counts[field]);
            let wrapped = if counts[field] < known { known } else { 0 };
            [counts[field], wrapped]
        }));
        i64::try_from(new - old).unwrap_or(i64::MAX)
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct Root(PathBuf);

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn root(tag: &str) -> Root {
        let root = std::env::temp_dir().join(format!("mp-api-procfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Root(root)
    }

    #[test]
    fn missing_or_broken_procfs_degrades() {
        let root = root("missing");
        assert!(processes(&root.0, Timestamp::UNIX_EPOCH).is_err());
        assert!(processes(&root.0.join("none"), Timestamp::UNIX_EPOCH).is_err());
        assert!(traffic(&root.0).is_err());
        std::fs::create_dir_all(root.0.join("net")).unwrap();
        for text in ["", "a\nb\n", "a\nb\n lo: 1 2\n", "a\nb\nlo 1\n"] {
            std::fs::write(root.0.join("net/dev"), text).unwrap();
            assert!(traffic(&root.0).is_err(), "{text:?}");
        }
        // 残缺的进程目录跳过。
        for (pid, stat) in [("1", ""), ("2", "2 (a) S 1"), ("3", "3 a S")] {
            std::fs::create_dir(root.0.join(pid)).unwrap();
            std::fs::write(root.0.join(pid).join("stat"), stat).unwrap();
        }
        assert!(processes(&root.0, Timestamp::UNIX_EPOCH).is_err());
        std::fs::write(root.0.join("stat"), "cpu 1\nbtime 100\n").unwrap();
        let list = processes(&root.0, Timestamp::UNIX_EPOCH).unwrap();
        assert!(list.is_empty());
    }

    /// 本机真实的 `/proc`：能看到自己，且结果里没有命令行参数与环境变量。
    #[cfg(target_os = "linux")]
    #[test]
    fn real_processes_reveal_no_arguments() {
        let secret = "synthetic-argument-secret";
        // 等标准输入关闭后自己退出，不需要发信号。
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read line", secret])
            .env("SYNTHETIC_TOKEN", secret)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let list = processes(Path::new("/proc"), Timestamp::now()).unwrap();
        let found = list.iter().any(|item| item["pid"] == child.id());
        let mine = list
            .iter()
            .find(|item| item["pid"] == std::process::id())
            .cloned();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(found);
        assert!(mine.unwrap()["memory"].as_f64().unwrap() > 0.0);
        assert!(!json!(list).to_string().contains(secret));
        assert!(traffic(Path::new("/proc")).is_ok());
    }

    #[test]
    fn counters_wrap_and_interfaces_disappear() {
        let sample = |items: &[(&str, u64, u64)]| -> Traffic {
            items
                .iter()
                .map(|(name, sent, received)| ((*name).to_owned(), [*sent, *received]))
                .collect()
        };
        let before = sample(&[("eth0", 100, 1000), ("lo", 5, 5)]);
        let after = sample(&[("eth0", 150, 10), ("lo", 6, 6), ("new", 7, 8)]);
        assert_eq!(difference(&before, &after), [58, 19]);
        assert_eq!(difference(&before, &sample(&[("lo", 5, 5)])), [-100, -1000]);
    }
}
