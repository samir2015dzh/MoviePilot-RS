//! 回放 `contracts/torrent/download.json`：用脚本化的本地传输重放 Python `download_torrent` 的请求序列、
//! 站点额度、退避、无效地址记忆、缓存写入与结果。

use std::sync::{Arc, Mutex};

use data_encoding::BASE64;
use mp_torrent::cache::{InvalidTorrentCache, TorrentFileCache};
use mp_torrent::helper::{
    DownloadRequest, SiteRequestKey, SiteThrottle, Sleeper, TorrentContent, TorrentHelper,
};
use mp_torrent::transport::{
    BoxFuture, TorrentMethod, TorrentRequest, TorrentRequestError, TorrentResponse,
    TorrentTransport,
};
use serde_json::{Value, json};

fn corpus() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/torrent/download.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取 download.json"))
        .expect("解析 download.json")
}

fn b64(value: &Value) -> Vec<u8> {
    BASE64
        .decode(value.as_str().expect("base64").as_bytes())
        .expect("base64 解码")
}

struct ScriptTransport {
    script: Mutex<Vec<Value>>,
    log: Mutex<Vec<Value>>,
}

impl TorrentTransport for ScriptTransport {
    fn request(
        &self,
        request: TorrentRequest,
    ) -> BoxFuture<'_, Result<Option<TorrentResponse>, TorrentRequestError>> {
        self.log.lock().unwrap().push(json!({
            "method": match request.method {
                TorrentMethod::Get => "GET",
                TorrentMethod::Post => "POST",
            },
            "url": request.url,
            "cookie": request.cookie,
            "ua": request.ua,
            "referer": request.referer,
            "proxy": request.proxy.is_some(),
            "follow_redirects": request.follow_redirects,
            "data": request.data.map(|data| {
                data.into_iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>()
            }),
        }));
        let step = {
            let mut script = self.script.lock().unwrap();
            assert!(!script.is_empty(), "脚本响应不足");
            script.remove(0)
        };
        Box::pin(async move {
            if let Some(error) = step.get("error") {
                return Err(TorrentRequestError(error.as_str().unwrap().to_owned()));
            }
            if step.get("none").is_some() {
                return Ok(None);
            }
            let headers = step["headers"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect();
            Ok(Some(TorrentResponse {
                status: u16::try_from(step["status"].as_u64().unwrap()).unwrap(),
                headers,
                content: b64(&step["content"]),
                text: step["text"].as_str().unwrap().to_owned(),
                reason: String::new(),
            }))
        })
    }
}

#[derive(Default)]
struct RecordingThrottle {
    error: Option<String>,
    waits: Mutex<Vec<Value>>,
    defers: Mutex<Vec<Value>>,
}

impl SiteThrottle for RecordingThrottle {
    fn wait<'a>(&'a self, site: &'a SiteRequestKey) -> BoxFuture<'a, Result<(), String>> {
        self.waits
            .lock()
            .unwrap()
            .push(json!([site.url, site.site_id]));
        let result = self.error.clone().map_or(Ok(()), Err);
        Box::pin(async move { result })
    }

    fn defer(&self, site: &SiteRequestKey, error: &str) {
        self.defers
            .lock()
            .unwrap()
            .push(json!([site.url, site.site_id, error]));
    }
}

#[derive(Default)]
struct RecordingSleeper(Mutex<Vec<u64>>);

impl Sleeper for RecordingSleeper {
    fn sleep(&self, seconds: u64) -> BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(seconds);
        Box::pin(async {})
    }
}

fn request(value: &Value) -> DownloadRequest {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    DownloadRequest {
        url: value["url"].as_str().unwrap().to_owned(),
        cookie: text("cookie"),
        ua: text("ua"),
        referer: text("referer"),
        proxy: value["proxy"].as_bool().unwrap(),
        cache_invalid: value["cache_invalid"].as_bool().unwrap(),
        site_id: value["site_id"].as_i64(),
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn download_scenarios() {
    let doc = corpus();
    let scenarios = doc["scenarios"].as_array().unwrap();
    assert_eq!(
        doc["meta"]["counts"]["scenarios"].as_u64(),
        Some(scenarios.len() as u64)
    );
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let dir =
            std::env::temp_dir().join(format!("mp-torrent-contract-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = TorrentFileCache::new(&dir);
        let req = request(&scenario["request"]);
        let cache_key = mp_torrent::helper::torrent_cache_key(&req.url);
        let seeded = scenario["cache"].get("content").map(b64);
        if let Some(content) = &seeded {
            cache.set(&cache_key, content).unwrap();
        }
        let transport = Arc::new(ScriptTransport {
            script: Mutex::new(scenario["script"].as_array().unwrap().clone()),
            log: Mutex::new(Vec::new()),
        });
        let throttle = Arc::new(RecordingThrottle {
            error: scenario["throttle_error"].as_str().map(str::to_owned),
            ..RecordingThrottle::default()
        });
        let sleeper = Arc::new(RecordingSleeper::default());
        let helper = TorrentHelper::new(
            transport.clone(),
            cache.clone(),
            InvalidTorrentCache::default(),
        )
        .with_proxy(Some("http://proxy.test:3128".to_owned()))
        .with_throttle(throttle.clone())
        .with_sleeper(sleeper.clone());

        let outcome = helper.download_torrent(req.clone()).await;

        assert_eq!(
            Value::Array(transport.log.lock().unwrap().clone()),
            scenario["requests"],
            "{name} 请求序列"
        );
        assert!(
            transport.script.lock().unwrap().is_empty(),
            "{name} 未用完脚本响应"
        );
        assert_eq!(
            Value::Array(throttle.waits.lock().unwrap().clone()),
            scenario["waits"],
            "{name} 站点额度"
        );
        assert_eq!(
            Value::Array(throttle.defers.lock().unwrap().clone()),
            scenario["defers"],
            "{name} 限流记录"
        );
        assert_eq!(
            json!(sleeper.0.lock().unwrap().clone()),
            scenario["sleeps"],
            "{name} 退避"
        );
        let invalid: Vec<&str> = scenario["invalid"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            helper.is_invalid(Some(&req.url)),
            invalid.contains(&req.url.as_str()),
            "{name} 无效地址记忆"
        );

        let result = &scenario["result"];
        assert_eq!(
            outcome.cache_path.as_deref(),
            result["cache_path"].as_str(),
            "{name} 缓存键"
        );
        let (magnet, content) = match &outcome.content {
            Some(TorrentContent::Magnet(m)) => (Some(m.clone()), None),
            Some(TorrentContent::Bytes(b)) => (None, Some(BASE64.encode(b))),
            None => (None, None),
        };
        assert_eq!(magnet.as_deref(), result["magnet"].as_str(), "{name} 磁力");
        assert_eq!(
            content.as_deref(),
            result["content"].as_str(),
            "{name} 内容"
        );
        assert_eq!(
            outcome.folder,
            result["folder"].as_str().unwrap(),
            "{name} 目录"
        );
        assert_eq!(json!(outcome.files), result["files"], "{name} 文件");
        assert_eq!(
            outcome.error,
            result["error"].as_str().unwrap(),
            "{name} 错误"
        );

        let sets: Vec<&str> = scenario["cache_sets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let stored = cache.get(&cache_key).unwrap();
        if sets.is_empty() {
            assert_eq!(stored, seeded, "{name} 缓存未写入");
        } else {
            assert_eq!(sets, [cache_key.as_str()], "{name} 缓存键");
            let expected = result["content"]
                .as_str()
                .map(|c| BASE64.decode(c.as_bytes()).unwrap());
            assert_eq!(stored, expected, "{name} 缓存内容");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
