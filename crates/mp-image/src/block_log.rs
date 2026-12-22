//! 拒绝访问图片地址时的日志（Python `_emit_image_proxy_block_warning`）。
//!
//! 媒体详情页一次会触发很多相同的拦截，所以按（主机、原因）合并：窗口内只写第一条，窗口过后再写一条汇总。

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::proxy::Denied;

/// 合并窗口。
const WINDOW: Duration = Duration::from_mins(1);
/// 同时记录的（主机、原因）数量上限。
const MAX_KEYS: usize = 1024;
/// fake-ip 用户最常漏配的开关。
const FAKE_IP_HINT: &str = "提示：若使用 fake-ip / 旁路 DNS（常见网段 198.18.0.0/15、100.64.0.0/10），\
                            请将对应网段加入 IMAGE_PROXY_ALLOWED_PRIVATE_RANGES";

struct Window {
    started: Instant,
    count: usize,
    ips: String,
}

#[derive(Default)]
pub(crate) struct BlockLog {
    windows: Mutex<HashMap<(String, String), Window>>,
}

impl BlockLog {
    /// 记录一次拒绝。`origin` 只含协议、主机与端口。
    pub(crate) fn record(
        &self,
        origin: Option<&str>,
        denied: &Denied,
        signature_carried: bool,
        ranges: &[String],
    ) {
        let mut reason = denied.reason.as_str().to_owned();
        if signature_carried {
            reason.push_str("+invalid_signature");
        }
        let origin = origin.unwrap_or("无效地址");
        let ips = denied
            .ips
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let now = Instant::now();
        let first = {
            let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
            windows.retain(|(host, reason), window| {
                let open = now.duration_since(window.started) < WINDOW;
                if !open && window.count > 1 {
                    tracing::warn!(
                        "Blocked unsafe image URL (aggregated): host={host}, reason={reason}, \
                         count={}, window=60s, sample_ips={}",
                        window.count,
                        window.ips
                    );
                }
                open
            });
            let key = (origin.to_owned(), reason.clone());
            let full = windows.len() >= MAX_KEYS;
            match windows.get_mut(&key) {
                Some(window) => {
                    window.count += 1;
                    false
                }
                None if full => false,
                None => {
                    let window = Window {
                        started: now,
                        count: 1,
                        ips: ips.clone(),
                    };
                    windows.insert(key, window);
                    true
                }
            }
        };
        if first {
            let hint = if denied.reason == crate::proxy::Reason::NonGlobal && ranges.is_empty() {
                format!(" | {FAKE_IP_HINT}")
            } else {
                String::new()
            };
            tracing::warn!(
                "Blocked unsafe image URL: url={origin}, reason={reason}, ips={ips}, \
                 allowed_private_ranges={}{hint}",
                ranges.join(",")
            );
        }
    }
}
