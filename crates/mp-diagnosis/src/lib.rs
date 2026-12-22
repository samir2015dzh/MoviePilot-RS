//! 网络连通性测试与系统自检（工单 #93）。
//!
//! - [`nettest`]：`GET /system/nettest`、`GET /system/nettest/targets`；
//! - [`doctor`]：`GET /system/doctor` 与命令行 `moviepilot doctor`。

pub mod doctor;
pub mod nettest;
