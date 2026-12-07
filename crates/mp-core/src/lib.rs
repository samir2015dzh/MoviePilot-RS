//! MoviePilot-RS 的公共基础：版本信息等各 crate 共用的定义。
//!
//! 部署配置（含 `HOST`、`PORT`）见 `mp-config`。

/// 当前构建的版本号，来自工作区 `Cargo.toml`。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
