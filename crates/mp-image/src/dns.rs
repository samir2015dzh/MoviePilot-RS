//! 域名解析端口与结果缓存（Python `DnsResolver` 与 `SecurityUtils._hostname_addresses_async`）。

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// 装箱的异步返回值。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 解析成功的缓存时间。
pub const POSITIVE_TTL: Duration = Duration::from_mins(2);
/// 解析失败的缓存时间。
pub const NEGATIVE_TTL: Duration = Duration::from_secs(15);
/// 缓存的主机数上限。
const MAX_ENTRIES: usize = 1024;

/// 域名解析端口。
pub trait Resolver: Send + Sync {
    /// 返回主机名的全部地址；解析失败时为空。
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>>;
}

/// 用系统解析器（`getaddrinfo`）解析。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async move {
            let mut addresses = Vec::new();
            if let Ok(found) = tokio::net::lookup_host((host, 0)).await {
                for address in found {
                    if !addresses.contains(&address.ip()) {
                        addresses.push(address.ip());
                    }
                }
            }
            addresses
        })
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<(Instant, Vec<IpAddr>)>>>;

/// 带缓存的解析；同一主机的并发请求只解析一次。
pub(crate) struct Dns {
    resolver: Arc<dyn Resolver>,
    entries: Mutex<HashMap<String, Slot>>,
}

impl Dns {
    pub(crate) fn new(resolver: Arc<dyn Resolver>) -> Self {
        Self {
            resolver,
            entries: Mutex::default(),
        }
    }

    pub(crate) async fn addresses(&self, host: &str) -> Vec<IpAddr> {
        let slot = self.slot(host);
        let mut entry = slot.lock().await;
        if let Some((expires, addresses)) = entry.as_ref()
            && Instant::now() < *expires
        {
            return addresses.clone();
        }
        let addresses = self.resolver.resolve(host).await;
        let ttl = if addresses.is_empty() {
            NEGATIVE_TTL
        } else {
            POSITIVE_TTL
        };
        *entry = Some((Instant::now() + ttl, addresses.clone()));
        addresses
    }

    fn slot(&self, host: &str) -> Slot {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = entries.get(host) {
            return Arc::clone(slot);
        }
        if entries.len() >= MAX_ENTRIES {
            let now = Instant::now();
            // 正在解析的条目拿不到锁，留着。
            entries.retain(|_, slot| {
                slot.try_lock()
                    .map_or(true, |e| e.as_ref().is_some_and(|(at, _)| now < *at))
            });
            if entries.len() >= MAX_ENTRIES
                && let Some(host) = entries.keys().next().cloned()
            {
                entries.remove(&host);
            }
        }
        let slot = Slot::default();
        entries.insert(host.to_owned(), Arc::clone(&slot));
        slot
    }
}
