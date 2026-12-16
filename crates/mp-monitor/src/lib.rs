//! 目录监控（工单 #49；对应 Python `app/monitor/`：`snapshot.py`、`poller.py`、`dispatcher.py`、
//! `watcher.py`、`recovery.py`、`syslimits.py`、`monitor.py`，以及 `app/startup/initializers/monitor.py`
//! 的装配）。
//!
//! - [`snapshot`]：远程存储快照的持久化、对比与轮询间隔。
//! - [`poller`]：远程存储轮询（每存储串行、失败计数告警、首轮基线与部分失败的游标规则）。
//! - [`dispatcher`]：文件事件分发：临时文件过滤、蓝光目录折叠、TTL 去重、整理历史查重闸、
//!   失败重试队列，最终交给整理准入（[`TransferIntake`]）。
//! - [`watcher`]：本地目录监控线程（notify）：攒批、整体移入目录的展开与延迟重扫、文件稳定性队列、
//!   退避重启。
//! - [`recovery`]：有界等待的恢复执行器与可放弃的挂载探测。
//! - [`syslimits`]：inotify 限制与监控模式决策。
//! - [`history`]：基于整理历史库的查重闸（`mp-history` 的判定策略）。
//! - [`config`]：从系统配置读取监控目录与目录媒体类型。
//! - [`monitor`]：[`Monitor`] 门面：启动、健康检查、挂载隔离、补偿扫描与生命周期。
//! - [`source`]：`mp-storage` 存储快照到远程轮询的适配。
//!
//! 契约基准：`contracts/monitor/*.json` 由 `scripts/export_monitor_contract.py` 在临时目录上驱动 Python
//! 实现导出（固定时钟、路径归一化），本 crate 的测试逐项回放。
//!
//! # 与 Python 版的有意差异
//!
//! - 同一批变化（Python `set` 迭代顺序不确定）按路径排序后派发；补偿扫描候选在修改时间相同时按路径排序
//!   （Python 沿用 `rglob` 的目录枚举顺序）。
//! - 监控线程是 OS 线程上的 notify 循环；事件回调在线程里同步执行门面的异步处理。watchfiles 的 Rust 扩展
//!   与 notify 的事件映射按 watchfiles 的规则实现（重命名拆成删除+新增，非改名的修改含元数据变化记为修改）。
//! - 新增目录展开时顶层 `read_dir` 失败计为整体扫描失败（Python `os.walk` 吞掉顶层错误后的结果相同：
//!   该目录进入重扫并累计失败次数）。
//! - 挂载探测用一次性的 fsworker 子进程（`FsProxy`，超时强杀），而不是 Python 的 `multiprocessing` 子进程；
//!   结果语义相同（超时或异常即未通过）。
//! - 定时任务（远程轮询、健康检查）是 tokio 任务；调整间隔在下一次等待生效（Python `APScheduler` 的
//!   `reschedule_job` 立即重算下次运行时间）。
//! - 远程存储只有接入了快照实现的存储才能轮询（当前只有本地存储实现了 `StorageBase`）；其他存储的快照
//!   视为失败并告警，与 Python 中没有模块处理该存储时的结果相同。
//! - 整理准入与整理历史查重通过 [`TransferIntake`]、[`HistoryGate`] 端口接入。
//! - 存储引用（旧类型别名）只在门面入口（远程轮询、快照读写）按当前存储配置固定为实例 ID；Python
//!   `storage_module_invocation` 另外装在分发器入口并为旧插件提供类型兼容视图，Rust 的调用方本就传实例 ID。
//! - 快照内容里的 `snapshot` 不是对象（如列表、字符串）时直接视为读取失败；Python 读取成功后在本轮对比时
//!   报错，两者都计一次轮询失败并保留原基线，只是失败原因的文字不同。
//! - `MONITOR_POLL_DELAY_NETWORK` 为负数时按 0 处理（使用默认的 5000 毫秒）；Python 会把负数原样交给 watchfiles。
//! - 恢复动作执行顺序：[`MonitorTiming::pending_settle`] 为 0（默认）时与 Python 一样完全并发；契约回放设为正值，
//!   让重试驱动先等同一轮的重建与探测结束。

pub mod config;
pub mod dispatcher;
pub mod filter;
pub mod history;
pub mod monitor;
pub mod paths;
pub mod poller;
pub mod pyval;
pub mod recovery;
pub mod settings;
pub mod snapshot;
pub mod source;
pub mod syslimits;
pub mod ttl;
pub mod watcher;

pub use config::{DirectoryMediaTypes, MonitorConfigSource, MonitorDirectory, StaticConfig};
pub use dispatcher::{
    FileVersion, HistoryGate, MediaTypeSource, MonitorFiles, TransferDispatcher, TransferIntake,
    TransferSubmission,
};
pub use history::DbHistoryGate;
pub use monitor::{MessageSink, Monitor, MonitorDeps, MonitorStatus, MonitorTiming};
pub use poller::{RemotePoller, SnapshotSource};
pub use recovery::{FsProxyProber, PathProber, RecoveryExecutor, RecoveryState};
pub use settings::{MonitorSettings, SettingsProvider};
pub use snapshot::{FileSnapshotCache, MemorySnapshotCache, SnapshotCache, SnapshotStore};
pub use source::StorageSnapshotSource;
pub use syslimits::{HostProbe, SystemHost};
pub use watcher::{LocalDirectoryWatcher, NotifyWatcherFactory, WatcherFactory, WatcherHandle};
