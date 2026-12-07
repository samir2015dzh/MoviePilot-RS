//! 文件系统操作代理：`moviepilot fsworker` 子进程与父进程客户端（对应 Python
//! `app/adapters/system/fsworker.py`、`app/adapters/system/fsproxy.py`）。
//!
//! FUSE/网络挂载卡死时，系统调用既不返回也不报错，阻塞其上的线程无法回收。把调用放进可以
//! `SIGKILL` 的子进程，超时即强杀，把“永久阻塞”转换成普通的 `ETIMEDOUT` 错误。
//!
//! 协议与 Python 版逐字节相同（逐行 JSON，`json.dumps` 默认格式），两边的父子进程可以互换：
//! 见 [`worker`] 模块文档。请求解析按 `CPython` `json` 扫描器实现，错误文本相同；路径与文件名按
//! Python `surrogateescape` 规则处理非 UTF-8 字节（见 [`pystr`]）。
//!
//! 契约基准：`contracts/fsworker/protocol.json` 是在临时目录树上运行真实 Python worker 的输入与
//! 规范化输出，`crates/moviepilot/tests/fsworker.rs` 用 `moviepilot fsworker` 跑同一输入逐行比对。
//!
//! # 与 Python 版的差异
//!
//! - 子进程是同一个可执行文件的 `fsworker` 子命令（Python 用 `python fsworker.py`），不输出日志。
//! - 输入行不是合法 UTF-8 时按 `surrogateescape` 解码继续处理（Python 子进程会因解码异常退出）。
//! - 路径参数为整数（Python 当作文件描述符）时按类型错误处理；`bool`、浮点等异常类型的错误文本
//!   只覆盖常见情形。
//! - `has_file_suffix` 的大小写折叠用 Unicode 小写映射，`ß` 等少数字符与 `str.casefold()` 不同。
//! - 嵌套超过 2000 层的请求报 `RecursionError` 文本（CPython 的上限取决于栈深度）。
//! - 客户端是异步的（tokio），超时、强杀、重试一次、取消与“进度断流”判定与 Python 相同；
//!   Windows 不支持。

pub mod client;
pub mod json;
pub mod pystr;
pub mod worker;

pub use client::{
    CopyOutcome, EntryCounts, FsError, FsProxy, FsProxySettings, SettingsProvider, StatInfo,
};
pub use worker::run_stdio;
