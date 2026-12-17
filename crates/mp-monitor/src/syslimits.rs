//! 系统目录监控限制与监控模式决策（Python `app/monitor/syslimits.py`）。

use std::path::Path;

use tracing::{debug, info};

use crate::dispatcher::MonitorFiles;

/// 统计目录规模时最多检查的条目数。
pub const COUNT_MAX_CHECK: i64 = 10_000;
/// 读取 `max_user_watches` 失败时的默认值。
pub const DEFAULT_MAX_USER_WATCHES: i64 = 8192;

/// 系统监控相关限制。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemLimits {
    /// `fs.inotify.max_user_watches`（0 为未知）。
    pub max_user_watches: i64,
    /// `fs.inotify.max_user_instances`（0 为未知）。
    pub max_user_instances: i64,
    /// 检查时的告警。
    pub warnings: Vec<String>,
}

/// 宿主机信息（网络文件系统判断与 inotify 限制；契约回放注入替身）。
pub trait HostProbe: Send + Sync {
    /// 目录是否位于网络文件系统。
    fn is_network_filesystem(&self, directory: &Path) -> bool;
    /// 读取系统限制。
    fn system_limits(&self) -> SystemLimits;
}

/// 真实宿主机。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemHost;

fn read_limit(path: &str) -> Option<i64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl HostProbe for SystemHost {
    fn is_network_filesystem(&self, directory: &Path) -> bool {
        mp_storage::system::is_network_filesystem(directory)
    }

    fn system_limits(&self) -> SystemLimits {
        check_system_limits()
    }
}

/// 检查 inotify 限制（读取失败时 `max_user_watches` 取 8192、`max_user_instances` 保持 0）。
#[must_use]
pub fn check_system_limits() -> SystemLimits {
    let max_user_watches =
        read_limit("/proc/sys/fs/inotify/max_user_watches").unwrap_or_else(|| {
            debug!("读取 inotify 限制失败");
            DEFAULT_MAX_USER_WATCHES
        });
    let max_user_instances =
        read_limit("/proc/sys/fs/inotify/max_user_instances").unwrap_or_else(|| {
            debug!("读取 inotify 实例限制失败");
            0
        });
    SystemLimits {
        max_user_watches,
        max_user_instances,
        warnings: Vec::new(),
    }
}

/// 系统优化建议（`platform.system()` 为 `Linux`、`Darwin`、`Windows` 时各有一组，其余为空）。
#[must_use]
pub fn optimization_tips_for(system: &str) -> Vec<&'static str> {
    match system {
        "Linux" => vec![
            "增加 inotify 监控数量限制:",
            "echo fs.inotify.max_user_watches=524288 | sudo tee -a /etc/sysctl.conf",
            "echo fs.inotify.max_user_instances=524288 | sudo tee -a /etc/sysctl.conf",
            "sudo sysctl -p",
            "",
            "如果在Docker中运行，请在宿主机上执行以上命令",
        ],
        "Darwin" => vec![
            "macOS 系统优化建议:",
            "sudo sysctl kern.maxfiles=65536",
            "sudo sysctl kern.maxfilesperproc=32768",
            "ulimit -n 32768",
        ],
        "Windows" => vec![
            "Windows 系统优化建议:",
            "1. 关闭不必要的实时保护软件对监控目录的扫描",
            "2. 将监控目录添加到Windows Defender排除列表",
            "3. 确保有足够的可用内存",
        ],
        _ => Vec::new(),
    }
}

/// 当前系统的优化建议（Rust 版只支持 Linux）。
#[must_use]
pub fn get_system_optimization_tips() -> Vec<&'static str> {
    optimization_tips_for("Linux")
}

/// 监控模式决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeDecision {
    /// 是否使用轮询（兼容模式）。
    pub use_polling: bool,
    /// 原因。
    pub reason: String,
    /// 系统限制（只有快速模式候选才读取）。
    pub limits: Option<SystemLimits>,
    /// 目录内文件数量（只有快速模式候选才统计）。
    pub file_count: Option<i64>,
}

/// 统计目录下的文件与子目录数量（经可强杀子进程；失败为 `(0, 0)`）。
pub async fn count_directory_entries(files: &dyn MonitorFiles, directory: &Path) -> (i64, i64) {
    match files.count_entries(directory, COUNT_MAX_CHECK).await {
        Ok(counts) => counts,
        Err(e) => {
            debug!("统计目录规模失败: {e}");
            (0, 0)
        }
    }
}

/// 决策监控模式：兼容模式与网络文件系统直接短路，快速模式候选才统计目录规模并与
/// `max_user_watches` 的 80% 比较（inotify 按目录计数）。
pub async fn decide_monitor_mode(
    directory: &Path,
    monitor_mode: &str,
    network_fast_mode: bool,
    host: &dyn HostProbe,
    files: &dyn MonitorFiles,
) -> ModeDecision {
    if monitor_mode == "compatibility" {
        return ModeDecision {
            use_polling: true,
            reason: "用户配置为兼容模式".to_owned(),
            limits: None,
            file_count: None,
        };
    }
    if host.is_network_filesystem(directory) {
        if !network_fast_mode {
            return ModeDecision {
                use_polling: true,
                reason: "检测到网络文件系统，建议使用兼容模式".to_owned(),
                limits: None,
                file_count: None,
            };
        }
        info!(
            "检测到网络文件系统，但已配置允许快速模式: {}",
            directory.display()
        );
    }
    let limits = host.system_limits();
    let (file_count, dir_count) = count_directory_entries(files, directory).await;
    let max_watches = limits.max_user_watches;
    #[allow(clippy::cast_precision_loss)]
    if max_watches != 0 && (dir_count as f64) > (max_watches as f64) * 0.8 {
        return ModeDecision {
            use_polling: true,
            reason: format!("目录数量({dir_count})接近 inotify 监控上限({max_watches})"),
            limits: Some(limits),
            file_count: Some(file_count),
        };
    }
    ModeDecision {
        use_polling: false,
        reason: "使用快速模式".to_owned(),
        limits: Some(limits),
        file_count: Some(file_count),
    }
}
