//! 仪表盘的本机信息（Python `SystemUtils` 借助 psutil 读取的数据），只读 Linux `/proc` 与 `statvfs`。
//!
//! - CPU：`psutil.cpu_percent()` 语义，返回距上次调用（首次为进程启动后的 [`init`]）的忙碌占比，
//!   保留一位小数；忙碌时间 = 总时间 − idle − iowait，总时间不含 guest（已计入 user/nice）。
//! - 内存：总量与可用量取 `/proc/meminfo`，缓存为 `Cached + SReclaimable + Buffers`，已用为本进程
//!   RSS；`usage = 已用 / 总量 × 100`。
//! - 磁盘：`statvfs` 的 `f_blocks`、`f_bavail` 乘以 `f_frsize`（psutil `disk_usage`）。多个目录按 `st_dev`
//!   去重；开启 `BTRFS_FSID_DEDUP` 时（只在 Linux amd64/arm64）再把同一 Btrfs 文件系统的不同子卷合并，
//!   见 [`space_usage_with`]。

use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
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

use mp_storage::system::space_usage;

type Usage = (f64, f64);

/// 查询磁盘容量最多等多久。
const USAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 正在进行的容量查询（完成前为 `None`）与上一次的结果。
struct UsageProbe {
    running: Option<tokio::sync::watch::Receiver<Option<Usage>>>,
    last: Usage,
}

/// 同 [`space_usage_with`]，在阻塞线程执行。
///
/// 网络盘挂死时系统调用不返回：同一组目录只留一个查询在等，超时按上一次的结果返回，不会拖住别的请求。
pub async fn space_usage_async(paths: Vec<String>, btrfs_fsid_dedup: bool) -> Usage {
    type Probes = std::collections::HashMap<(Vec<String>, bool), UsageProbe>;
    static PROBES: std::sync::Mutex<Option<Probes>> = std::sync::Mutex::new(None);
    fn probe<T>(key: &(Vec<String>, bool), use_probe: impl FnOnce(&mut UsageProbe) -> T) -> T {
        let mut probes = PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let probes = probes.get_or_insert_default();
        use_probe(probes.entry(key.clone()).or_insert(UsageProbe {
            running: None,
            last: (0.0, 0.0),
        }))
    }
    let key = (paths, btrfs_fsid_dedup);
    let (mut running, last) = probe(&key, |entry| {
        let running = entry.running.clone().unwrap_or_else(|| {
            let (done, running) = tokio::sync::watch::channel(None);
            let key = key.clone();
            tokio::task::spawn_blocking(move || {
                let usage = space_usage_with(&key.0, key.1);
                probe(&key, |entry| {
                    entry.running = None;
                    entry.last = usage;
                });
                done.send_replace(Some(usage));
            });
            entry.running = Some(running.clone());
            running
        });
        (running, entry.last)
    });
    let finished = async {
        running
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|usage| *usage)
    };
    if let Ok(usage) = tokio::time::timeout(USAGE_TIMEOUT, finished).await {
        return usage.unwrap_or(last);
    }
    tracing::warn!(
        "读取磁盘容量超时，某个目录所在的磁盘可能没有响应：{:?}",
        key.0
    );
    last
}

/// 是否支持 Btrfs 文件系统去重（Python 只在 Linux `x86_64`/`aarch64` 读取 FSID）。
const BTRFS_PLATFORM: bool = cfg!(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
));

/// `statvfs` 的 `(总量, 可用量)`（字节）；读取失败为 `None`。
fn disk_usage(path: &Path) -> Option<(f64, f64)> {
    let stat = rustix::fs::statvfs(path).ok()?;
    #[allow(clippy::cast_precision_loss)]
    Some((
        stat.f_blocks.saturating_mul(stat.f_frsize) as f64,
        stat.f_bavail.saturating_mul(stat.f_frsize) as f64,
    ))
}

/// `SystemUtils.space_usage(dir_list, btrfs_fsid_dedup)`：一组目录所在文件系统的 `(总量, 可用量)`（字节）。
///
/// 默认按 `st_dev` 去重（[`space_usage`]）。`btrfs_fsid_dedup` 且平台为 Linux amd64/arm64 时，先按 `st_dev`
/// 分组（每组取第一个目录读空间），再用组内唯一的 Btrfs 文件系统标识合并同一文件系统的不同子卷；
/// 组内标识冲突或缺失时保守按 `st_dev` 计数。
///
/// Python 用 `BTRFS_IOC_FS_INFO` 读 FSID；这里不使用 `unsafe` 的 ioctl，改从 `/proc/self/mountinfo`
/// 取目录所在挂载点（最长前缀，后挂载者优先）的超级块设备号作为文件系统标识：同一 Btrfs 文件系统的
/// 所有子卷挂载共享一个超级块，因此合并结果相同；无法确认（读不到挂载表、不是 Btrfs）时视为缺失。
#[must_use]
pub fn space_usage_with(paths: &[String], btrfs_fsid_dedup: bool) -> (f64, f64) {
    if !(btrfs_fsid_dedup && BTRFS_PLATFORM) {
        return space_usage(paths);
    }
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mounts = parse_mountinfo(&mounts);
    let mut groups: Vec<(u64, PathBuf, BTreeSet<String>)> = Vec::new();
    for path in paths {
        if path.is_empty() {
            continue;
        }
        let path = Path::new(path);
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let index = if let Some(index) = groups.iter().position(|(dev, ..)| *dev == meta.dev()) {
            index
        } else {
            groups.push((meta.dev(), path.to_path_buf(), BTreeSet::new()));
            groups.len() - 1
        };
        if let Some(id) = btrfs_identity(&mounts, path) {
            groups[index].2.insert(id);
        }
    }
    let mut seen: HashSet<(bool, String)> = HashSet::new();
    let (mut total, mut free) = (0.0, 0.0);
    for (dev, path, ids) in &groups {
        let key = match ids.iter().next() {
            Some(id) if ids.len() == 1 => (true, id.clone()),
            _ => (false, dev.to_string()),
        };
        if seen.insert(key)
            && let Some((t, f)) = disk_usage(path)
        {
            total += t;
            free += f;
        }
    }
    (total, free)
}

/// `/proc/self/mountinfo` 的一条挂载：挂载点、超级块设备号（`major:minor`）与文件系统类型。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    point: PathBuf,
    device: String,
    fstype: String,
}

/// 解析挂载表（按出现顺序）；格式不符的行跳过。
fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let (head, tail) = line.split_once(" - ")?;
            let fields: Vec<&str> = head.split(' ').collect();
            let device = (*fields.get(2)?).to_owned();
            let point = PathBuf::from(unescape_mount(fields.get(4)?));
            let fstype = (*tail.split(' ').next()?).to_owned();
            Some(Mount {
                point,
                device,
                fstype,
            })
        })
        .collect()
}

/// 还原挂载表中的八进制转义（如 `\040` 为空格）。
fn unescape_mount(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..=i + 3]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = bytes[i + 1..=i + 3]
                .iter()
                .fold(0u32, |acc, b| acc * 8 + u32::from(b - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 目录所在 Btrfs 文件系统的标识（挂载的超级块设备号）；不是 Btrfs 或无法确认时为 `None`。
fn btrfs_identity(mounts: &[Mount], path: &Path) -> Option<String> {
    let canonical = std::fs::canonicalize(path).ok()?;
    mount_of(mounts, &canonical)
        .filter(|mount| mount.fstype == "btrfs")
        .map(|mount| mount.device.clone())
}

/// 路径所在挂载：最长的挂载点前缀；同一挂载点多次挂载时后挂载者遮住前者（`max_by_key` 取最后一个）。
fn mount_of<'a>(mounts: &'a [Mount], canonical: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|mount| canonical.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_identity() {
        let table = "\
22 1 0:21 / / rw - ext4 /dev/sda1 rw
30 22 0:40 /@data /mnt/data rw - btrfs /dev/sdb1 rw,subvol=/@data
31 22 0:40 /@media /mnt/my\\040media rw - btrfs /dev/sdb1 rw,subvol=/@media
32 30 0:41 / /mnt/data/inner rw - btrfs /dev/sdc1 rw
33 30 0:50 / /mnt/data/inner rw - xfs /dev/sdd1 rw
";
        let mounts = parse_mountinfo(table);
        assert_eq!(mounts.len(), 5);
        assert_eq!(mounts[2].point, PathBuf::from("/mnt/my media"));
        let pick = |p: &str| {
            mount_of(&mounts, Path::new(p))
                .filter(|m| m.fstype == "btrfs")
                .map(|m| m.device.clone())
        };
        assert_eq!(pick("/mnt/data/x"), Some("0:40".to_owned()));
        assert_eq!(pick("/mnt/my media/tv"), Some("0:40".to_owned()));
        assert_eq!(pick("/mnt/data/inner/a"), None);
        assert_eq!(pick("/home"), None);
        assert_eq!(unescape_mount("a\\134b"), "a\\b");
    }

    #[test]
    fn btrfs_dedup_falls_back_to_st_dev() {
        let paths = ["/".to_owned(), "/".to_owned(), "/nonexistent".to_owned()];
        assert_eq!(
            space_usage_with(&paths, true).0 > 0.0,
            space_usage(&paths).0 > 0.0
        );
    }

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
