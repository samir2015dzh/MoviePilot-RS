//! 运行时基础设施：事件总线、调度器、进度快照与时钟。
//!
//! 详见各模块文档；与 Python 版的有意差异汇总在本文件末尾（随调度器补全）。

pub mod clock;
pub mod event;
pub mod progress;
pub mod scheduler;
