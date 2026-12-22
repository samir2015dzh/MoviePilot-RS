//! 判断 IP 地址能否当作公网目标（Python `ipaddress` 的 `is_global`/`is_private` 与 `IMAGE_PROXY_ALLOWED_PRIVATE_RANGES`）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const fn v4(a: u8, b: u8, c: u8, d: u8, prefix: u8) -> (Ipv4Addr, u8) {
    (Ipv4Addr::new(a, b, c, d), prefix)
}

/// `CPython` 3.14 的 `_IPv4Constants._private_networks`。
const PRIVATE_V4: [(Ipv4Addr, u8); 12] = [
    v4(0, 0, 0, 0, 8),
    v4(10, 0, 0, 0, 8),
    v4(127, 0, 0, 0, 8),
    v4(169, 254, 0, 0, 16),
    v4(172, 16, 0, 0, 12),
    v4(192, 0, 0, 0, 24),
    v4(192, 0, 2, 0, 24),
    v4(192, 168, 0, 0, 16),
    v4(198, 18, 0, 0, 15),
    v4(198, 51, 100, 0, 24),
    v4(203, 0, 113, 0, 24),
    v4(240, 0, 0, 0, 4),
];

/// `_IPv4Constants._private_networks_exceptions`。
const PUBLIC_V4: [Ipv4Addr; 2] = [Ipv4Addr::new(192, 0, 0, 9), Ipv4Addr::new(192, 0, 0, 10)];

/// Python 视为公网、这里仍拒绝的 IPv4 网段：组播，以及云主机内部的元数据地址（Azure `WireServer`）。
const EXTRA_V4: [(Ipv4Addr, u8); 2] = [v4(224, 0, 0, 0, 4), v4(168, 63, 129, 16, 32)];

const fn v6(a: u16, b: u16, c: u16, d: u16, prefix: u8) -> (Ipv6Addr, u8) {
    (Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0), prefix)
}

/// `_IPv6Constants._private_networks`（IPv4 映射地址另行判断）。
const PRIVATE_V6: [(Ipv6Addr, u8); 10] = [
    (Ipv6Addr::LOCALHOST, 128),
    (Ipv6Addr::UNSPECIFIED, 128),
    v6(0x64, 0xff9b, 1, 0, 48),
    v6(0x100, 0, 0, 0, 64),
    v6(0x2001, 0, 0, 0, 23),
    v6(0x2001, 0xdb8, 0, 0, 32),
    v6(0x2002, 0, 0, 0, 16),
    v6(0x3fff, 0, 0, 0, 20),
    v6(0xfc00, 0, 0, 0, 7),
    v6(0xfe80, 0, 0, 0, 10),
];

/// `_IPv6Constants._private_networks_exceptions`。
const PUBLIC_V6: [(Ipv6Addr, u8); 6] = [
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1), 128),
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2), 128),
    v6(0x2001, 3, 0, 0, 32),
    v6(0x2001, 4, 0x112, 0, 48),
    v6(0x2001, 0x20, 0, 0, 28),
    v6(0x2001, 0x30, 0, 0, 28),
];

/// 全球单播地址段，其余 IPv6 地址（组播、站点本地、IPv4 兼容、保留段）都不是公网目标。
const GLOBAL_UNICAST: (Ipv6Addr, u8) = v6(0x2000, 0, 0, 0, 3);
/// NAT64 的公共前缀，末 32 位是内嵌的 IPv4 地址。
const NAT64: (Ipv6Addr, u8) = v6(0x64, 0xff9b, 0, 0, 96);

fn in_v4(ip: Ipv4Addr, (network, prefix): (Ipv4Addr, u8)) -> bool {
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
    ip.to_bits() & mask == network.to_bits() & mask
}

fn in_v6(ip: Ipv6Addr, (network, prefix): (Ipv6Addr, u8)) -> bool {
    let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
    ip.to_bits() & mask == network.to_bits() & mask
}

fn private_v4(ip: Ipv4Addr) -> bool {
    PRIVATE_V4.iter().any(|n| in_v4(ip, *n)) && !PUBLIC_V4.contains(&ip)
}

fn global_v4(ip: Ipv4Addr) -> bool {
    // 100.64.0.0/10（运营商级 NAT）既不算私有也不算公网。
    !private_v4(ip) && !in_v4(ip, v4(100, 64, 0, 0, 10)) && !EXTRA_V4.iter().any(|n| in_v4(ip, *n))
}

fn private_v6(ip: Ipv6Addr) -> bool {
    PRIVATE_V6.iter().any(|n| in_v6(ip, *n)) && !PUBLIC_V6.iter().any(|n| in_v6(ip, *n))
}

/// 是否为公网地址。
///
/// 比 Python 的 `is_global` 严：NAT64 地址看内嵌的 IPv4；IPv6 只认全球单播；IPv4 组播与 Azure 元数据地址不算公网。
#[must_use]
pub fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => global_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return global_v4(mapped);
            }
            if in_v6(ip, NAT64) {
                let [.., a, b, c, d] = ip.octets();
                return global_v4(Ipv4Addr::new(a, b, c, d));
            }
            in_v6(ip, GLOBAL_UNICAST) && !private_v6(ip)
        }
    }
}

/// Python `is_private`，只用来决定要不要走代理。
#[must_use]
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => private_v4(ip),
        IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map_or_else(|| private_v6(ip), private_v4),
    }
}

/// 一个 IP 网段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// IPv4 网段
    V4(Ipv4Addr, u8),
    /// IPv6 网段
    V6(Ipv6Addr, u8),
}

impl Network {
    /// `ipaddress.ip_network(value.strip(), strict=False)`；无效时为 `None`。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let value = mp_config::py_strip(value);
        let (address, prefix) = match value.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (value, None),
        };
        let digits = |max: u8| match prefix {
            None => Some(max),
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                p.parse::<u8>().ok().filter(|p| *p <= max)
            }
            Some(_) => None,
        };
        match address.parse().ok()? {
            IpAddr::V4(ip) => {
                let prefix = digits(32).or_else(|| netmask(prefix?))?;
                Some(Self::V4(ip, prefix))
            }
            IpAddr::V6(ip) => Some(Self::V6(ip, digits(128)?)),
        }
    }

    /// 地址是否在网段内；IPv4 映射的 IPv6 地址不算在 IPv4 网段内（同 Python）。
    #[must_use]
    pub fn contains(self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::V4(network, prefix), IpAddr::V4(ip)) => in_v4(ip, (network, prefix)),
            (Self::V6(network, prefix), IpAddr::V6(ip)) => in_v6(ip, (network, prefix)),
            _ => false,
        }
    }
}

/// 点分十进制的子网掩码或反掩码。
fn netmask(text: &str) -> Option<u8> {
    let bits = text.parse::<Ipv4Addr>().ok()?.to_bits();
    let prefix = |mask: u32| {
        (mask.leading_ones() + mask.trailing_zeros() >= 32)
            .then(|| u8::try_from(mask.leading_ones()).ok())
            .flatten()
    };
    prefix(bits).or_else(|| prefix(!bits))
}

/// 解析配置里的网段，无效的条目忽略。
#[must_use]
pub fn parse_networks<S: AsRef<str>>(ranges: &[S]) -> Vec<Network> {
    ranges
        .iter()
        .filter_map(|value| Network::parse(value.as_ref()))
        .collect()
}
