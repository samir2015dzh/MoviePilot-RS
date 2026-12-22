//! 日志不带图片地址里的凭据，且重复的拦截会合并。
//!
//! 单独一个测试文件：日志点是否启用按进程缓存，捕获日志的测试不能与其他测试混在一起。

mod common;

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Lookup, Script, TempDir, config, moved, status};
use mp_image::{ImageConfig, ImageProxy, ImageRequest};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        struct Text(String);
        impl Visit for Text {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        let level = event.metadata().level();
        self.0.lock().unwrap().push(format!("{level} {}", text.0));
    }
}

#[tokio::test(start_paused = true)]
async fn logs_never_contain_paths_queries_or_signatures() {
    let captured = Captured::default();
    tracing::subscriber::set_global_default(Registry::default().with(captured.clone())).unwrap();
    let dir = TempDir::new();
    let resolver = Lookup::default()
        .with("emby.lan", "192.168.1.5")
        .with("cdn.example", "93.184.216.34")
        .with("lan.example", "10.0.0.1");
    let secret = "synthetic-key";
    let emby = |path: &str| format!("http://emby.lan:8096/{path}?api_key={secret}");
    let transport = Script::default()
        .on(&emby("missing"), Some(status(404)))
        .on(&emby("broken"), None)
        .on(&emby("text"), Some(common::found(secret.into())))
        .on(
            &emby("moved"),
            Some(moved(&format!("http://lan.example/{secret}"))),
        );
    let proxy = ImageProxy::with_ports(&dir.0, Arc::new(resolver), Arc::new(transport));
    let config = ImageConfig {
        trusted_hosts: vec!["emby.lan:8096".to_owned()],
        allowed_domains: vec!["lan.example".to_owned()],
        secret: secret.to_owned(),
        ..config()
    };
    let fetch = |url: String| {
        let (proxy, config) = (&proxy, &config);
        async move {
            let request = ImageRequest {
                url: &url,
                ..ImageRequest::default()
            };
            assert_eq!(proxy.fetch(config, request).await, None);
        }
    };
    for path in ["missing", "broken", "text", "moved"] {
        fetch(emby(path)).await;
    }
    fetch(format!("https://{secret}:{secret}@lan.example/{secret}")).await;
    fetch(format!(
        "https://cdn.example/{secret}#mp_sig={secret}&mp_purpose=image-proxy"
    ))
    .await;
    for i in 0..5 {
        fetch(format!("https://lan.example/{i}?token={secret}")).await;
    }
    let lines = std::mem::take(&mut *captured.0.lock().unwrap());
    let text = lines.join("\n");
    assert!(!text.contains(secret), "{text}");
    assert!(text.contains("Failed to fetch image from URL: http://emby.lan:8096"));
    assert!(text.contains("url=https://cdn.example, reason=domain_not_allowed+invalid_signature"));
    assert!(text.contains("url=无效地址, reason=domain_not_allowed"));
    let blocked = |host: &str| {
        let needle = format!("url={host}, reason=non_global_dns_result, ips=10.0.0.1");
        lines.iter().filter(|l| l.contains(&needle)).count()
    };
    // 协议不同算不同来源；同一来源窗口内只写一条，并提示 fake-ip 的开关。
    assert_eq!(blocked("https://lan.example"), 1, "{text}");
    assert_eq!(blocked("http://lan.example"), 1, "{text}");
    assert!(text.contains("IMAGE_PROXY_ALLOWED_PRIVATE_RANGES"));
    // 窗口过后汇总。
    tokio::time::advance(Duration::from_secs(61)).await;
    fetch("https://other.example/a".to_owned()).await;
    let lines = captured.0.lock().unwrap();
    let summary: Vec<_> = lines.iter().filter(|l| l.contains("aggregated")).collect();
    assert_eq!(summary.len(), 1, "{lines:?}");
    assert!(summary[0].contains("host=https://lan.example") && summary[0].contains("count=5"));
}
