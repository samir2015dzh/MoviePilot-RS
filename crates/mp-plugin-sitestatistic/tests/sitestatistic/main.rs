//! 站点数据统计的集成测试（工单 #104）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../../mp-db/tests/support/mod.rs"]
mod database;
#[path = "../../../mp-plugin/tests/support/host.rs"]
#[expect(dead_code, reason = "认证等级由框架的测试改")]
mod host;

mod behaviour;
mod contract;
mod support;
