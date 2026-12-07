//! MoviePilot-RS 的公共基础：版本信息、错误类型等各 crate 共用的定义。

use std::net::{IpAddr, SocketAddr};

/// 当前构建的版本号，来自工作区 `Cargo.toml`。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 与 Python 版一致的 API 默认监听地址（`HOST`）。
pub const DEFAULT_HOST: &str = "0.0.0.0";

/// 与 Python 版一致的 API 默认监听端口（`PORT`）。
pub const DEFAULT_PORT: u16 = 3001;

/// 公共错误类型。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 配置项取值无效。
    #[error("配置项 {key} 的值无效：{value}")]
    InvalidConfig {
        /// 配置项名称
        key: &'static str,
        /// 原始取值
        value: String,
    },
}

/// 由 `HOST`、`PORT` 取值组成监听地址，未设置时使用与 Python 版相同的默认值。
///
/// 完整的配置加载在工单 #24 实现，这里只处理启动所需的两项。
pub fn listen_addr(host: Option<&str>, port: Option<&str>) -> Result<SocketAddr, Error> {
    let host = host.unwrap_or(DEFAULT_HOST);
    let ip: IpAddr = host.parse().map_err(|_| Error::InvalidConfig {
        key: "HOST",
        value: host.to_owned(),
    })?;
    let port = match port {
        None => DEFAULT_PORT,
        Some(raw) => raw.parse().map_err(|_| Error::InvalidConfig {
            key: "PORT",
            value: raw.to_owned(),
        })?,
    };
    Ok(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_python() {
        let addr = listen_addr(None, None).unwrap();
        assert_eq!(addr.to_string(), "0.0.0.0:3001");
    }

    #[test]
    fn explicit_values_are_used() {
        let addr = listen_addr(Some("127.0.0.1"), Some("8080")).unwrap();
        assert_eq!(addr.to_string(), "127.0.0.1:8080");
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(matches!(
            listen_addr(Some("not-an-ip"), None),
            Err(Error::InvalidConfig { key: "HOST", .. })
        ));
        assert!(matches!(
            listen_addr(None, Some("70000")),
            Err(Error::InvalidConfig { key: "PORT", .. })
        ));
    }
}
