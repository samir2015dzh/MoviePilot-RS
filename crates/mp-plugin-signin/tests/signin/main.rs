//! 站点自动签到与站点自动更新的集成测试（工单 #105）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。站点、浏览器、验证码识别与登录都是替身，不访问网络。

#[path = "../../../mp-db/tests/support/mod.rs"]
mod database;

mod contract;
mod login;
mod migration;
mod signing;
mod support;
