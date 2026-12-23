//! 存储层：存储接口、本地存储与整理方式（对应 Python `app/modules/filemanager/storages/__init__.py`、
//! `storages/local.py`、`app/adapters/system/host.py` 中的文件操作，以及
//! `app/application/storage_instances.py` 的存储实例配置）。
//!
//! - [`base`]：存储接口 [`StorageBase`] 与通用目录快照 [`base::snapshot`]（`max_depth`、增量快照、
//!   严格查询）。
//! - [`local`]：本地存储 [`LocalStorage`]：文件状态经 `mp-fsworker` 代理读取；复制先写同目录隐藏
//!   中间文件 `.{目标名}.{随机标识}.mp-partial` 再原子替换，按文件名上限截断，清理 24 小时前的残留（以及没有进程在写的）；
//!   移动、硬链接、软链接（悬空链接原子修复）、引用链接（`FICLONE`）。
//! - [`system`]：Python `SystemUtils` 的文件操作（`link`/`softlink`/`reflink`/`move`、容量统计、
//!   同盘与网络文件系统判断）。
//! - [`progress`]：整理进度（`transfer_process`）与停止请求。
//! - [`instances`]：存储实例配置（`Storages` 系统配置的规范化、实例 ID、快照与别名解析）。
//! - [`fileitem`]：`FileItem` 与存储 URI。
//! - [`browse`]：文件浏览的子名称校验、自然排序与通配符过滤；[`mime`]：文件响应的类型与缓存头。
//! - [`pathutil`]：Python `pathlib`/`posixpath` 语义的纯路径运算。
//!
//! 契约基准：`contracts/storage/*.json` 由 `scripts/export_storage_contract.py` 在真实目录树上
//! 运行 Python 实现导出（固定随机标识与时钟），本 crate 与 `moviepilot`（代理模式）、`mp-api`
//! （`/api/v1/storage` 接口）的测试逐项回放。
//!
//! # 与 Python 版的有意差异
//!
//! - 只实现本地存储；远端存储（Alist、115、阿里云盘、SMB、Rclone 等）与插件的
//!   `StorageOperSelection` 钩子不在本 crate 范围内。
//! - 网络文件系统判断读 `/proc/self/mounts`（Python 调用 `df -T` 并做子串匹配）；路径必须存在。
//! - 容量统计按设备号去重，不实现 `BTRFS_FSID_DEDUP` 的 Btrfs FSID 去重。
//! - 保留 Python 的两处行为：复制时的写时复制尝试针对尚不存在的中间文件判断“同盘”，因而实际
//!   不会生效；中间文件名触发 `ENAMETOOLONG` 时的紧凑名重试会因删除超长中间文件同样报
//!   `ENAMETOOLONG` 而失败。两者都由契约固定，修改需先改 Python 版。
//! - 进度键对非 UTF-8 路径按原始字节计算 MD5（Python 会因编码异常失败）。
//! - 不支持 Windows。

pub mod base;
pub mod browse;
pub mod fileitem;
pub mod instances;
pub mod local;
pub mod mime;
pub mod pathutil;
pub mod progress;
pub mod system;
pub mod tables;

pub use base::{
    SnapshotEntry, SnapshotInfo, SnapshotOptions, StorageBase, StorageError, StorageResult,
};
pub use fileitem::{FileItem, StorageUsage};
pub use local::{LocalHooks, LocalSettings, LocalStorage};
pub use progress::TransferStops;
