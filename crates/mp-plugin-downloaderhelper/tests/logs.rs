//! 日志、通知与仪表盘里没有凭据。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use mp_runtime::event::EventType;
use serde_json::{Value, json};
use support::{Client, Harness, ID, QB, Setup, TestSites, delete_only, hash, torrent, with};

/// Tracker、磁力链接里的 passkey，地址里的账号与下载器密码都不出现；凭据也不会变成标签。
#[tokio::test]
async fn credentials_stay_out_of_everything() {
    let secret = "secret-passkey";
    let hosts = [
        "tracker.alpha.example",
        "none.example",
        "[bad",
        "secret-user.x:secret-pass@tracker.alpha.example",
        "localhost",
    ];
    let mut torrents: Vec<Value> = hosts
        .iter()
        .zip(1..)
        .map(|(host, index)| {
            let url = format!("https://{host}/announce?passkey={secret}");
            let trackers = json!([{"url": "** [DHT] **", "status": 0}, {"url": url, "status": 2, "msg": secret}]);
            with(torrent(index, "One"), &json!({"tags": "", "tracker": url, "trackers": trackers, "state": "stoppedUP"}))
        })
        .collect();
    torrents[4]["tracker"] = json!("");
    torrents[4]["magnet_uri"] = json!(format!(
        "magnet:?tr=https%3A%2F%2Falpha.example%2F%3Fpasskey%3D{secret}"
    ));
    let mut client = Client::new(QB, torrents);
    client.qb.fail = vec![
        ("torrents/addTags".to_owned(), 0, 1),
        ("torrents/trackers".to_owned(), 1, 1),
        ("torrents/start".to_owned(), 0, 1),
    ];
    let config = json!({
        "下载器一_enable_tagging": true, "下载器一_enable_seeding": true, "enable_dashboard_widget": true, "dashboard_widget_target_downloaders": [QB],
        "dashboard_widget_display_fields": ["NAME", "STATE", "TAGS", "SAVE_PATH"],
    });
    let h = Harness::new(
        "dhsecrets",
        Setup {
            clients: vec![client],
            sites: TestSites {
                sites: vec![(
                    "alpha.example".to_owned(),
                    "甲站".to_owned(),
                    "https://alpha.example/".to_owned(),
                )],
                ..TestSites::default()
            },
            config: delete_only(&config),
            files: vec!["tv/other.mkv".to_owned()],
            ..Setup::default()
        },
    )
    .await;
    h.round().await;
    h.round().await;
    h.send(EventType::DownloadAdded, &json!({"hash": hash(1)}))
        .await;
    h.source("tv/Other/1.mkv").await;
    let board = h
        .runtime
        .dashboard(ID, "active_torrent_下载器一")
        .await
        .expect("组件");
    let texts = [
        h.logs().join("\n"),
        json!(h.messages()).to_string(),
        json!(h.alerts()).to_string(),
        board.to_string(),
    ];
    let state = h.qb().state().to_string();
    assert!(
        texts[0].contains("自动标签：One") && texts[1].contains("打标数"),
        "{texts:?}"
    );
    assert!(state.contains("站点/甲站"), "{state}");
    for text in texts.iter().chain([&state]) {
        for secret in [secret, "secret-user", "secret-pass", "contract-password"] {
            assert!(!text.contains(secret), "{secret}：{text}");
        }
    }
    h.finish().await;
}
