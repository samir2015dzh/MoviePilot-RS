//! 反向代理头：Python 版由 uvicorn 默认开启的 `ProxyHeadersMiddleware`（`proxy_headers=True`）处理。
//!
//! 直连地址在受信列表（环境变量 `FORWARDED_ALLOW_IPS`，默认 `127.0.0.1`）里时：
//! - `X-Forwarded-Proto`（最后一个，去空白）为 `http`/`https`/`ws`/`wss` 时作为请求协议；
//! - `X-Forwarded-For`（多个头以 `, ` 拼接）从右往左取第一个不受信的地址作为客户端地址，
//!   全部受信时取最左边的。
//!
//! 登录限流按客户端地址计数、资源 Cookie 的 `Secure` 与 MCP 来源校验都依赖这里的结果。

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};

/// 受信代理列表（uvicorn `_TrustedHosts`）。
#[derive(Debug, Clone, Default)]
pub struct TrustedHosts {
    always: bool,
    literals: HashSet<String>,
    hosts: HashSet<IpAddr>,
    networks: Vec<(IpAddr, u8)>,
}

impl TrustedHosts {
    /// 解析逗号分隔的列表：`*` 表示全部受信；IP、CIDR 网段，其余按字面量比较。
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let mut trusted = Self {
            always: raw == "*",
            ..Self::default()
        };
        if trusted.always {
            return trusted;
        }
        for item in raw.split(',').map(str::trim) {
            if item.contains('/') {
                match parse_network(item) {
                    Some(network) => trusted.networks.push(network),
                    None => {
                        trusted.literals.insert(item.to_owned());
                    }
                }
            } else {
                match item.parse::<IpAddr>() {
                    Ok(ip) => {
                        trusted.hosts.insert(ip);
                    }
                    Err(_) => {
                        trusted.literals.insert(item.to_owned());
                    }
                }
            }
        }
        trusted
    }

    /// 从环境变量 `FORWARDED_ALLOW_IPS` 读取（缺省 `127.0.0.1`）。
    #[must_use]
    pub fn from_env() -> Self {
        Self::parse(
            &std::env::var("FORWARDED_ALLOW_IPS").unwrap_or_else(|_| "127.0.0.1".to_owned()),
        )
    }

    /// 地址是否受信。
    #[must_use]
    pub fn contains(&self, host: &str) -> bool {
        if self.always {
            return true;
        }
        if host.is_empty() {
            return false;
        }
        match host.parse::<IpAddr>() {
            Ok(ip) => {
                self.hosts.contains(&ip)
                    || self
                        .networks
                        .iter()
                        .any(|(net, prefix)| in_network(ip, *net, *prefix))
            }
            Err(_) => self.literals.contains(host),
        }
    }

    /// `X-Forwarded-For` 中的客户端地址（uvicorn `get_trusted_client_address`，只取主机部分）。
    #[must_use]
    pub fn client_from_forwarded_for(&self, forwarded_for: &str) -> String {
        let hosts: Vec<&str> = forwarded_for.split(',').map(str::trim).collect();
        if self.always {
            return parse_host(hosts[0]).to_owned();
        }
        for item in hosts.iter().rev() {
            let host = parse_host(item);
            if !self.contains(host) {
                return host.to_owned();
            }
        }
        parse_host(hosts[0]).to_owned()
    }
}

/// `ipaddress.ip_network(strict=True)`：前缀不越界且主机位全为 0。
fn parse_network(raw: &str) -> Option<(IpAddr, u8)> {
    let (addr, prefix) = raw.split_once('/')?;
    let addr: IpAddr = addr.parse().ok()?;
    let prefix: u8 = prefix.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if prefix > max || mask(addr, prefix) != bits(addr) {
        return None;
    }
    Some((addr, prefix))
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v4) => u128::from(u32::from(v4)),
        IpAddr::V6(v6) => u128::from(v6),
    }
}

fn mask(ip: IpAddr, prefix: u8) -> u128 {
    let width: u32 = if ip.is_ipv4() { 32 } else { 128 };
    let host_bits = width - u32::from(prefix);
    let value = bits(ip);
    if host_bits >= 128 {
        0
    } else {
        value >> host_bits << host_bits
    }
}

fn in_network(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    ip.is_ipv4() == net.is_ipv4() && mask(ip, prefix) == mask(net, prefix)
}

/// uvicorn `_parse_host_port` 的主机部分。
fn parse_host(value: &str) -> &str {
    if let Some(rest) = value.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return value;
        };
        let remainder = &rest[end + 1..];
        if remainder.is_empty() || remainder.starts_with(':') {
            return &rest[..end];
        }
        return value;
    }
    if value.matches(':').count() == 1 {
        let (host, port) = value.rsplit_once(':').unwrap_or((value, ""));
        if port.parse::<i64>().is_ok() || port.trim().parse::<i64>().is_ok() {
            return host;
        }
    }
    value
}

/// 请求的客户端信息（代理头处理之后）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    /// 客户端地址（Starlette `request.client.host`）；没有直连信息时为 `None`。
    pub host: Option<String>,
    /// 请求协议（Starlette `request.url.scheme`）。
    pub scheme: String,
}

/// 外层反向代理没有列入 `FORWARDED_ALLOW_IPS` 时，返回它的地址。
///
/// 可信代理转来的地址是内网地址、左边还有别的地址，说明前面多半还有一层代理；此时所有访客看起来是同一个地址。
#[must_use]
pub fn outer_proxy(
    trusted: &TrustedHosts,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> Option<String> {
    let host = client_info(trusted, extensions, headers).host?;
    let internal = match host.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    };
    let peer = extensions.get::<ConnectInfo<SocketAddr>>()?;
    let hops = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|hop| parse_host(hop.trim()))
        .collect::<Vec<_>>();
    let at = hops.iter().rposition(|hop| *hop == host)?;
    (internal && at > 0 && trusted.contains(&peer.0.ip().to_string())).then_some(host)
}

/// 计算客户端信息。直连地址来自 `ConnectInfo<SocketAddr>`（以
/// `into_make_service_with_connect_info` 启动时才有）。
#[must_use]
pub fn client_info(
    trusted: &TrustedHosts,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> ClientInfo {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string());
    let mut info = ClientInfo {
        host: peer.clone(),
        scheme: "http".to_owned(),
    };
    if !peer.as_deref().is_some_and(|p| trusted.contains(p)) {
        return info;
    }
    let latin1 = |bytes: &[u8]| bytes.iter().map(|&b| char::from(b)).collect::<String>();
    if let Some(proto) = headers.get_all("x-forwarded-proto").iter().next_back() {
        let proto = latin1(proto.as_bytes());
        let proto = proto.trim();
        if ["http", "https", "ws", "wss"].contains(&proto) {
            proto.clone_into(&mut info.scheme);
        }
    }
    let forwarded: Vec<String> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|v| latin1(v.as_bytes()))
        .collect();
    if !forwarded.is_empty() {
        let host = trusted.client_from_forwarded_for(&forwarded.join(", "));
        if !host.is_empty() {
            info.host = Some(host);
        }
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_hosts_like_uvicorn() {
        let trusted = TrustedHosts::parse("127.0.0.1, 10.0.0.0/8, ::1, unix:sock, 10.0.0.1/8");
        assert!(trusted.contains("127.0.0.1"));
        assert!(trusted.contains("10.2.3.4"));
        assert!(trusted.contains("::1"));
        assert!(trusted.contains("unix:sock"));
        assert!(trusted.contains("10.0.0.1/8"));
        assert!(!trusted.contains("192.168.1.1"));
        assert!(!trusted.contains(""));
        assert_eq!(
            trusted.client_from_forwarded_for("1.1.1.1, 2.2.2.2, 10.0.0.5"),
            "2.2.2.2"
        );
        assert_eq!(
            trusted.client_from_forwarded_for("10.0.0.9, 127.0.0.1"),
            "10.0.0.9"
        );
        assert_eq!(
            trusted.client_from_forwarded_for("[2001:db8::1]:443"),
            "2001:db8::1"
        );
        assert_eq!(trusted.client_from_forwarded_for("3.3.3.3:8080"), "3.3.3.3");
        assert_eq!(trusted.client_from_forwarded_for(""), "");
        assert!(TrustedHosts::parse("*").contains("anything"));
    }

    #[test]
    fn unlisted_outer_proxies_are_noticed() {
        let check = |allowed: &str, peer: [u8; 4], forwarded: &str| {
            let mut headers = HeaderMap::new();
            headers.append("x-forwarded-for", forwarded.parse().unwrap());
            let mut extensions = Extensions::new();
            extensions.insert(ConnectInfo(SocketAddr::from((peer, 5000))));
            outer_proxy(&TrustedHosts::parse(allowed), &extensions, &headers)
        };
        let local = [127, 0, 0, 1];
        let found = check("127.0.0.1", local, "8.8.8.8, 172.17.0.1");
        assert_eq!(found.as_deref(), Some("172.17.0.1"));
        // 已经列入、没有外层代理，或直接连上来的都不提示。
        assert_eq!(
            check("127.0.0.1,172.17.0.1", local, "8.8.8.8, 172.17.0.1"),
            None
        );
        assert_eq!(check("127.0.0.1", local, "192.168.1.5"), None);
        assert_eq!(check("127.0.0.1", local, "1.1.1.1, 8.8.8.8"), None);
        assert_eq!(
            check("127.0.0.1", [192, 168, 1, 2], "8.8.8.8, 172.17.0.1"),
            None
        );
    }

    #[test]
    fn client_info_only_trusts_configured_peers() {
        let trusted = TrustedHosts::parse("127.0.0.1");
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "8.8.8.8".parse().unwrap());
        headers.append("x-forwarded-proto", "https".parse().unwrap());
        let mut extensions = Extensions::new();
        extensions.insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        let info = client_info(&trusted, &extensions, &headers);
        assert_eq!(info.host.as_deref(), Some("8.8.8.8"));
        assert_eq!(info.scheme, "https");
        let mut extensions = Extensions::new();
        extensions.insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 2], 5000))));
        let info = client_info(&trusted, &extensions, &headers);
        assert_eq!(info.host.as_deref(), Some("192.168.1.2"));
        assert_eq!(info.scheme, "http");
        assert_eq!(
            client_info(&trusted, &Extensions::new(), &headers).host,
            None
        );
    }
}
