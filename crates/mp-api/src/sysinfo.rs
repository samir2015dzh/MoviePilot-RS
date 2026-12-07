//! 仪表盘的本机信息（Python `SystemUtils` 借助 psutil 读取的数据），只读 Linux `/proc` 与 `statvfs`。
//!
//! - CPU：`psutil.cpu_percent()` 语义，返回距上次调用（首次为进程启动后的 [`init`]）的忙碌占比，
//!   保留一位小数；忙碌时间 = 总时间 − idle − iowait，总时间不含 guest（已计入 user/nice）。
//! - 内存：总量与可用量取 `/proc/meminfo`，缓存为 `Cached + SReclaimable + Buffers`，已用为本进程
//!   RSS；`usage = 已用 / 总量 × 100`。
//! - 磁盘：`statvfs` 的 `f_blocks`、`f_bavail` 乘以 `f_frsize`（psutil `disk_usage`）。

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde_json::{Value, json};

static CPU_LAST: Mutex<Option<(u64, u64)>> = Mutex::new(None);
static STARTED: OnceLock<Instant> = OnceLock::new();

/// 记录进程启动时刻与 CPU 基准（Python 在导入 psutil 时取基准）。
pub fn init() {
    STARTED.get_or_init(Instant::now);
    let mut last = CPU_LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_none() {
        *last = cpu_times();
    }
}

/// `/proc/stat` 首行的 `(总时间, 忙碌时间)`（单位为时钟节拍）。
fn cpu_times() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .map(|v| v.parse().unwrap_or(0))
        .collect();
    let get = |i: usize| fields.get(i).copied().unwrap_or(0);
    // user nice system idle iowait irq softirq steal guest guest_nice
    let total: u64 = fields.iter().take(8).sum();
    let busy = total.saturating_sub(get(3)).saturating_sub(get(4));
    Some((total, busy))
}

/// CPU 使用率（百分比，一位小数）。
#[must_use]
pub fn cpu_percent() -> f64 {
    let Some(now) = cpu_times() else {
        return 0.0;
    };
    let mut last = CPU_LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = last.replace(now);
    let Some((total0, busy0)) = previous else {
        return 0.0;
    };
    let total = now.0.saturating_sub(total0);
    let busy = now.1.saturating_sub(busy0);
    if total == 0 {
        return 0.0;
    }
    #[allow(clippy::cast_precision_loss)]
    let percent = busy as f64 / total as f64 * 100.0;
    (percent * 10.0).round() / 10.0
}

fn meminfo() -> std::collections::HashMap<String, u64> {
    std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_owned(), kb.saturating_mul(1024)))
        })
        .collect()
}

fn process_rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("VmRSS:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
        .unwrap_or(0)
        .saturating_mul(1024)
}

/// 仪表盘内存信息（`DashboardMemoryInfo`）。
#[must_use]
pub fn memory() -> Value {
    let info = meminfo();
    let get = |key: &str| info.get(key).copied().unwrap_or(0);
    let total = get("MemTotal");
    let used = process_rss();
    let cached = get("Cached") + get("SReclaimable") + get("Buffers");
    let available = get("MemAvailable");
    #[allow(clippy::cast_precision_loss)]
    let usage = if total == 0 {
        0.0
    } else {
        used as f64 / total as f64 * 100.0
    };
    json!({
        "total": total,
        "used": used,
        "cached": cached,
        "available": available,
        "usage": usage,
    })
}

/// `socket.gethostname()`。
#[must_use]
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// `platform.freedesktop_os_release()` 的 `PRETTY_NAME`，其次 `NAME`。
#[must_use]
pub fn operating_system() -> String {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let mut pretty = None;
        let mut name = None;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value)
                .to_owned();
            match key.trim() {
                "PRETTY_NAME" => pretty = Some(value),
                "NAME" => name = Some(value),
                _ => {}
            }
        }
        if let Some(found) = pretty
            .filter(|v| !v.is_empty())
            .or(name.filter(|v| !v.is_empty()))
        {
            return found;
        }
        return "Linux".to_owned();
    }
    "Linux".to_owned()
}

/// 进程已运行秒数。
#[must_use]
pub fn runtime_seconds() -> u64 {
    STARTED.get_or_init(Instant::now).elapsed().as_secs()
}

/// 一组目录所在文件系统的 `(总量, 可用量)`（字节），按 `st_dev` 去重，不存在的目录跳过
/// （Python `SystemUtils.space_usage` 的默认分支）。
#[must_use]
pub fn space_usage(paths: &[String]) -> (f64, f64) {
    let mut seen = HashSet::new();
    let (mut total, mut free) = (0.0, 0.0);
    for path in paths {
        if path.is_empty() {
            continue;
        }
        let path = Path::new(path);
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !seen.insert(meta.dev()) {
            continue;
        }
        if let Ok(stat) = rustix::fs::statvfs(path) {
            #[allow(clippy::cast_precision_loss)]
            {
                total += (stat.f_blocks.saturating_mul(stat.f_frsize)) as f64;
                free += (stat.f_bavail.saturating_mul(stat.f_frsize)) as f64;
            }
        }
    }
    (total, free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_are_sane() {
        init();
        let cpu = cpu_percent();
        assert!((0.0..=100.0).contains(&cpu));
        let memory = memory();
        assert!(memory["total"].as_u64().unwrap() > 0);
        assert!(memory["used"].as_u64().unwrap() > 0);
        assert!(!operating_system().is_empty());
        let (total, free) =
            space_usage(&["/".to_owned(), "/".to_owned(), "/nonexistent".to_owned()]);
        assert!(total >= free && total > 0.0);
    }
}
