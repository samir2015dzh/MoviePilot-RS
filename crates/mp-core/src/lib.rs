//! MoviePilot-RS 的公共基础：版本信息与各 crate 共用的定义。
//!
//! - [`pyjson`]：与 Python `json.dumps` 逐字节一致的序列化（Outbox 载荷、webhook 签名、文件系统代理协议共用）；
//! - [`pystr`]：与 Python `str` 方法一致的文本处理。
//!
//! 部署配置（含 `HOST`、`PORT`）见 `mp-config`。

pub mod pyjson;
pub mod pystr;

/// 当前构建的版本号，来自工作区 `Cargo.toml`。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
