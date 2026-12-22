//! 共享连接池与代理 HTTP/2 熔断（Python `_get_shared_async_transport`、`_h2_proxy_*`）。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use reqwest::Url;

use crate::error::HttpError;

/// 每个配置组合共享一个连接池，最多保留这么多个，超出按最久未用淘汰。
pub const MAX_SHARED_TRANSPORTS: usize = 32;
/// 固定了连接地址的配置另用一个池，最多保留这么多个，不挤占普通配置。
pub const MAX_PINNED_TRANSPORTS: usize = 64;
/// 每个主机保留的空闲长连接上限（Python `max_keepalive_connections`）。
pub const MAX_KEEPALIVE_CONNECTIONS: usize = 20;
/// 空闲长连接有效期（Python `keepalive_expiry`）。
pub const KEEPALIVE_EXPIRY: Duration = Duration::from_secs(30);
/// 代理 HTTP/2 熔断冷却期（Python `_H2_PROXY_BREAKER_COOLDOWN`）。
pub const H2_PROXY_BREAKER_COOLDOWN: Duration = Duration::from_mins(30);
/// 跟随重定向的上限（httpx 默认）。
pub const MAX_REDIRECTS: usize = 20;

/// 证书校验策略（Python `verify`：`False`、`True` 或 CA 文件路径）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Verify {
    /// 不校验证书与主机名（Python 宿主的默认值）
    #[default]
    Disabled,
    /// 用系统信任库校验
    System,
    /// 只信任给定 PEM 文件中的证书（`ssl.create_default_context(cafile=...)`）
    CaFile(PathBuf),
}

/// 固定连接地址：对该主机的连接只使用给定地址，不再解析域名。
///
/// 调用方先解析并检查地址、再请求时用它保证连接的就是检查过的那个地址（防 DNS 重绑定）。端口取自 URL。
/// 主机为 IP 字面量时本来就不解析，地址列表不起作用。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Pin {
    /// URL 中的主机（`Url::host_str` 的写法）
    pub host: String,
    /// 检查过的地址
    pub addresses: Vec<IpAddr>,
}

/// 连接池配置键。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TransportKey {
    pub proxy: Option<String>,
    pub verify: Verify,
    pub http2: bool,
    pub trust_env: bool,
    pub tls12_only: bool,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub pin: Option<Pin>,
}

type Pool = HashMap<TransportKey, (reqwest::Client, Instant)>;

#[derive(Default)]
struct Pools {
    clients: Pool,
    pinned: Pool,
}

static POOLS: LazyLock<Mutex<Pools>> = LazyLock::new(|| Mutex::new(Pools::default()));

fn install_crypto_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // 已有其他组件安装过进程默认 provider 时沿用它。ring 后端没有后量子密钥交换（因此被标记
        // 为弃用），但 aws-lc-rs 后端带 OpenSSL 许可证，不在 deny.toml 允许列表内。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn build(key: &TransportKey) -> Result<reqwest::Client, HttpError> {
    install_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(key.connect_timeout)
        .read_timeout(key.timeout)
        .pool_idle_timeout(KEEPALIVE_EXPIRY)
        .pool_max_idle_per_host(MAX_KEEPALIVE_CONNECTIONS);
    builder = match &key.verify {
        Verify::Disabled => builder
            .tls_danger_accept_invalid_certs(true)
            .tls_danger_accept_invalid_hostnames(true),
        Verify::System => builder,
        Verify::CaFile(path) => {
            let pem = std::fs::read(path)
                .map_err(|e| HttpError::InvalidCertificate(format!("{}: {e}", path.display())))?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|e| HttpError::InvalidCertificate(format!("{}: {e}", path.display())))?;
            builder.tls_certs_only(certs)
        }
    };
    if !key.http2 {
        builder = builder.http1_only();
    }
    if key.tls12_only {
        builder = builder.tls_version_max(reqwest::tls::Version::TLS_1_2);
    }
    if let Some(proxy) = &key.proxy {
        let proxy = reqwest::Proxy::all(proxy.as_str())
            .map_err(|e| HttpError::InvalidProxy(format!("{proxy}: {e}")))?;
        builder = builder.proxy(proxy);
    } else if !key.trust_env {
        builder = builder.no_proxy();
    }
    if let Some(pin) = &key.pin {
        // 端口 0 表示沿用 URL 的端口。
        let addresses: Vec<SocketAddr> = pin
            .addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, 0))
            .collect();
        builder = builder.resolve_to_addrs(&pin.host, &addresses);
    }
    Ok(builder.build()?)
}

/// 取（或创建）该配置的共享客户端。reqwest 客户端内部即连接池，克隆只增加引用。
pub(crate) fn client(key: &TransportKey) -> Result<reqwest::Client, HttpError> {
    let mut pools = POOLS.lock().unwrap_or_else(PoisonError::into_inner);
    let (pool, limit) = if key.pin.is_some() {
        (&mut pools.pinned, MAX_PINNED_TRANSPORTS)
    } else {
        (&mut pools.clients, MAX_SHARED_TRANSPORTS)
    };
    let now = Instant::now();
    if let Some((client, used)) = pool.get_mut(key) {
        *used = now;
        return Ok(client.clone());
    }
    let client = build(key)?;
    pool.insert(key.clone(), (client.clone(), now));
    while pool.len() > limit {
        let Some(oldest) = pool
            .iter()
            .min_by_key(|(_, (_, used))| *used)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        pool.remove(&oldest);
    }
    Ok(client)
}

static H2_BREAKER: LazyLock<Mutex<HashMap<(String, String), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn breaker_key(proxy: &str, url: &Url) -> (String, String) {
    (
        proxy.to_owned(),
        url.host_str().unwrap_or_default().to_owned(),
    )
}

/// 该代理 + 目标主机当前是否允许尝试 HTTP/2（不在熔断冷却期）。
pub(crate) fn h2_allowed(proxy: Option<&str>, url: &Url) -> bool {
    let Some(proxy) = proxy else { return true };
    let breaker = H2_BREAKER.lock().unwrap_or_else(PoisonError::into_inner);
    breaker
        .get(&breaker_key(proxy, url))
        .is_none_or(|retry_at| Instant::now() >= *retry_at)
}

/// 记录一次代理 HTTP/2 隧道中断：冷却期内该 (代理, 主机) 只用 HTTP/1.1；顺手清理过期条目。
pub(crate) fn trip_h2_breaker(proxy: &str, url: &Url) {
    let now = Instant::now();
    let mut breaker = H2_BREAKER.lock().unwrap_or_else(PoisonError::into_inner);
    breaker.retain(|_, retry_at| now < *retry_at);
    breaker.insert(breaker_key(proxy, url), now + H2_PROXY_BREAKER_COOLDOWN);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaker_isolated_by_proxy_and_host() {
        let a = Url::parse("https://a.example/x").unwrap();
        let b = Url::parse("https://b.example/x").unwrap();
        assert!(h2_allowed(Some("http://p:1"), &a));
        trip_h2_breaker("http://p:1", &a);
        assert!(!h2_allowed(Some("http://p:1"), &a));
        assert!(h2_allowed(Some("http://p:1"), &b));
        assert!(h2_allowed(Some("http://q:1"), &a));
        assert!(h2_allowed(None, &a));
    }

    #[test]
    fn pools_reused_and_bounded() {
        let key = |n: u64| TransportKey {
            proxy: None,
            verify: Verify::Disabled,
            http2: true,
            trust_env: false,
            tls12_only: false,
            timeout: Duration::from_secs(1000 + n),
            connect_timeout: Duration::from_secs(1000 + n),
            pin: None,
        };
        for n in 0..40 {
            client(&key(n)).unwrap();
        }
        for n in 0..70 {
            let pin = Pin {
                host: format!("h{n}.example"),
                addresses: vec![IpAddr::from([192, 0, 2, 1])],
            };
            client(&TransportKey {
                pin: Some(pin),
                ..key(0)
            })
            .unwrap();
        }
        let pools = POOLS.lock().unwrap();
        assert!(pools.clients.len() <= MAX_SHARED_TRANSPORTS);
        assert!(pools.pinned.len() <= MAX_PINNED_TRANSPORTS);
    }
}
