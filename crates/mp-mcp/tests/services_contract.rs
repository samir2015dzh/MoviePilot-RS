//! 下载器与媒体服务器的固定动作与 Python 版两个 Skill 脚本对拍：请求按次序逐个比对，结果逐字段比对。

#[path = "../../mp-downloader/tests/common/mod.rs"]
mod downloader_mock;
#[path = "../../mp-mediaserver/tests/common/mod.rs"]
mod mediaserver_mock;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use mp_downloader::config::{DownloaderConf, parse_downloader_configs};
use mp_downloader::qbittorrent::{self, Qbittorrent};
use mp_mcp::service::{Failure, downloader, mediaserver};
use mp_mediaserver::config::{MediaServerConf, parse_mediaserver_configs};
use mp_mediaserver::emby::{self, Emby};
use serde_json::{Map, Value, json};

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp/services.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn files() -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let number = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let folder = std::env::temp_dir().join(format!("mp95-files-{}-{number}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

async fn qbittorrent(config: &DownloaderConf) -> Result<Arc<Qbittorrent>, Failure> {
    let deps = qbittorrent::ClientDeps {
        sleeper: Arc::new(downloader_mock::RecordingSleeper::default()),
        trust_env: false,
    };
    let config = config.config.clone().unwrap_or_default();
    let client = Qbittorrent::new(&config, deps).await;
    client
        .map(Arc::new)
        .map_err(|error| Failure::exception(error.class, error.message))
}

async fn emby(config: &MediaServerConf) -> Result<Arc<Emby>, Failure> {
    let client = Emby::new(
        config.config.as_ref(),
        config.sync_libraries.clone(),
        Some("admin".to_owned()),
        emby::ClientDeps { trust_env: false },
    );
    client
        .await
        .map(Arc::new)
        .map_err(|error| Failure::exception(error.class, error.message))
}

/// 第三方库自己的说明文字不比较，只比较异常类。
fn compare(at: &str, mut actual: Value, expected: &Value) {
    let kind = expected["error_type"].as_str().unwrap_or_default();
    if ["ValidationError", "JSONDecodeError"].contains(&kind) {
        actual["message"] = expected["message"].clone();
    }
    assert_eq!(actual, *expected, "{at}");
}

#[tokio::test]
async fn downloader_actions_match_python() {
    let contract = contract();
    let folder = files();
    let torrent = base64::engine::general_purpose::STANDARD
        .decode(contract["torrent"].as_str().unwrap())
        .unwrap();
    std::fs::write(folder.join("a.torrent"), torrent).unwrap();
    for (index, case) in contract["downloader"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let action = case["action"].as_str().unwrap();
        let at = format!("{index} {action} {}", case["arguments"]);
        let exchanges = case["exchanges"].as_array().unwrap();
        let server = downloader_mock::MockServer::start(exchanges).await;
        let configs = parse_downloader_configs(&server.substitute(&case["configs"]));
        let mut arguments = case["arguments"].as_object().unwrap().clone();
        for value in arguments.values_mut() {
            let name = match value.as_str() {
                Some("<torrent>") => "a.torrent",
                Some("<missing>") => "missing",
                _ => continue,
            };
            *value = folder.join(name).display().to_string().into();
        }
        let selector = case["selector"].as_str();
        let result = downloader::call(&configs, qbittorrent, selector, action, &arguments).await;
        compare(&at, server.normalize(&result), &case["result"]);
        server.assert_requests(&at, exchanges);
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn mediaserver_actions_match_python() {
    let contract = contract();
    for (index, case) in contract["mediaserver"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let action = case["action"].as_str().unwrap();
        let at = format!("{index} {action} {}", case["arguments"]);
        let exchanges = case["exchanges"].as_array().unwrap();
        let server = mediaserver_mock::MockServer::start(exchanges).await;
        let configs = parse_mediaserver_configs(&server.substitute(&case["configs"]));
        let arguments = case["arguments"].as_object().unwrap();
        let selector = case["selector"].as_str();
        let result = mediaserver::call(&configs, emby, selector, action, arguments).await;
        compare(&at, server.normalize(&result), &case["result"]);
        server.assert_requests(&at, exchanges);
    }
}

/// 合同里的每个动作都有用例，新增动作时不会漏掉实现。
#[test]
fn every_action_is_covered() {
    let contract = contract();
    for (tool, part) in [
        ("downloader_operation", "downloader"),
        ("mediaserver_operation", "mediaserver"),
    ] {
        let cases = contract[part].as_array().unwrap();
        for action in mp_mcp::catalog::actions(tool) {
            let covered = |case: &Value| {
                case["action"] == action["action"] && case["result"]["success"] == true
            };
            assert!(cases.iter().any(covered), "{tool} {}", action["action"]);
        }
    }
}

/// 本地种子文件只接受有大小上限的普通种子文件：其他文件的内容不会发给下载器。
#[tokio::test]
async fn local_files_must_be_torrents() {
    let folder = files();
    let configs = parse_downloader_configs(&json!([
        {"name": "主", "type": "qbittorrent", "enabled": true, "config": {}}
    ]));
    std::fs::write(folder.join("app.env"), "API_TOKEN=secret-marker").unwrap();
    std::fs::write(folder.join("empty"), "").unwrap();
    let large = std::fs::File::create(folder.join("large")).unwrap();
    large.set_len(17 * 1024 * 1024).unwrap();
    let case = contract()["downloader"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["action"] == "tasks.start" && case["result"]["success"] == true)
        .unwrap()
        .clone();
    let exchanges = &case["exchanges"].as_array().unwrap()[..3];
    for name in ["app.env", "empty", "large", "."] {
        let server = downloader_mock::MockServer::start(exchanges).await;
        let configs = parse_downloader_configs(&server.substitute(&case["configs"]));
        let mut arguments = Map::new();
        arguments.insert("torrent_file".to_owned(), true.into());
        let path = folder.join(name).display().to_string();
        arguments.insert("content".to_owned(), path.into());
        let result =
            downloader::call(&configs, qbittorrent, None, "tasks.add.direct", &arguments).await;
        assert_eq!(result["message"], "content 不是可读取的种子文件", "{name}");
        // 除了登录没有别的请求。
        server.assert_requests(name, exchanges);
    }
    assert_eq!(configs.len(), 1);
    std::fs::remove_dir_all(folder).unwrap();
}

/// 结果里任意层级的凭据字段都会去掉，包括转成文本的深层内容。
#[tokio::test]
async fn deep_credentials_are_removed() {
    let mut deep = json!({"cookie": "secret-marker", "ok": 1});
    for _ in 0..9 {
        deep = json!({"level": deep, "api_key": "secret-marker"});
    }
    let mut case = contract()["downloader"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["action"] == "tasks.peers" && case["result"]["success"] == true)
        .unwrap()
        .clone();
    case["exchanges"][3]["response"]["body"] = deep.to_string().into();
    let exchanges = case["exchanges"].as_array().unwrap();
    let server = downloader_mock::MockServer::start(exchanges).await;
    let configs = parse_downloader_configs(&server.substitute(&case["configs"]));
    let arguments = case["arguments"].as_object().unwrap();
    let result = downloader::call(&configs, qbittorrent, None, "tasks.peers", arguments).await;
    assert_eq!(result["success"], true);
    assert!(result.to_string().contains("'ok': 1"), "{result}");
    assert!(!result.to_string().contains("secret-marker"), "{result}");
}
