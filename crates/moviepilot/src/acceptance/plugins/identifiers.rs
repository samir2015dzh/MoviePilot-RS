//! 识别词同步两件（工单 #101）：写入后识别立即换用新的识别词，与设置页的保存互不覆盖。

use super::super::scrape::support::MockProxy;
use super::*;

impl App {
    /// 启用识别词同步两件，共享词表取 GitHub 上的 `path`。
    async fn enable_identifiers(&self, token: &str, path: &str) {
        let remote = json!({"enable": true, "flitter": true, "cron": "30 4 * * *",
                            "file_urls": format!("https://raw.githubusercontent.com{path}")});
        for (id, config) in [
            ("RemoteIdentifiers", remote),
            ("USyncIdentifiers", json!({"enabled": true})),
        ] {
            let enable = json!({"enabled": true});
            let path = format!("instance/{id}/enabled");
            let done = self.plugin("POST", &path, token, &enable).await;
            assert_eq!(done["success"], true, "{done}");
            let done = self.plugin("PUT", id, token, &config).await;
            assert_eq!(done["success"], true, "{done}");
        }
    }

    /// 标题识别出来的名称；`title` 是编码后的文字。
    async fn parsed_name(&self, token: &str, title: &str) -> String {
        let path = format!("/media/recognize?title={title}.S01E02.1080p");
        let reply = self.http("GET", &path, token, "{}").await;
        reply["data"]["meta_info"]["name"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// 设置页逐条加五行手写的识别词；带着旧值保存，被别人抢先时重新读取再存。
    async fn save_identifiers(&self, token: &str) {
        for number in 0..5 {
            loop {
                let read = self.http("GET", "/system/identifiers", token, "").await;
                let old = read["data"]["identifiers"].clone();
                let mut new = old.as_array().unwrap().clone();
                new.push(json!(format!("手写旧{number} => 手写新{number}")));
                let body = json!({"identifiers": new, "expected_identifiers": old});
                let body = body.to_string();
                let done = self.exchange("POST", "/system/identifiers", token, &body);
                match done.await {
                    (200, _) => break,
                    (status, reply) => assert_eq!(status, 409, "{reply}"),
                }
            }
        }
    }
}

/// 写入识别词后，马上用新的识别；共享词表更新、订阅事件与设置页的保存同时进行，谁也不盖掉谁。
async fn identifiers() {
    const URL_PATH: &str = "/words/main/TV.txt";
    let world = World::new("acceptance_identifiers").await;
    let proxy = MockProxy::start(Map::new()).await;
    proxy.record_extra_headers(&["authorization"]);
    let publish = |lines: &str| {
        let words = json!({"host": "raw.githubusercontent.com", "path": URL_PATH,
                           "responses": [{"status": 200, "text": lines}]});
        proxy.configure(&[words], None);
    };
    publish("[写坏的(正则 => 甲\n共享旧名 => 共享新名");
    let env = format!(
        "PROXY_HOST={}\nTMDB_API_KEY=identifiers-key\nMEDIA_RECOGNIZE_SHARE=false\nGITHUB_TOKEN=github-token-0000\n",
        proxy.url()
    );
    std::fs::write(world.root.join("config/app.env"), env).unwrap();
    let app = world.boot_with_chain(start()).await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    app.enable_identifiers(&token, URL_PATH).await;
    let named = async |title| app.parsed_name(&token, title).await;
    let job = "RemoteIdentifiers_RemoteIdentifiers";
    assert_eq!(
        named("%E5%85%B1%E4%BA%AB%E6%97%A7%E5%90%8D").await,
        "共享旧名"
    );
    proxy.take();
    app.run(job).await;
    let sent = proxy.take().0;
    let mut words = sent.iter().filter(|request| request["path"] == URL_PATH);
    let headers = &words.next().unwrap()["headers"];
    assert_eq!(headers["authorization"], "Bearer github-token-0000");
    assert_eq!(
        named("%E5%85%B1%E4%BA%AB%E6%97%A7%E5%90%8D").await,
        "共享新名"
    );

    // 识别词同步与保存同时进行；设置页带着旧值保存，被别人抢先时重新读取再存。
    let id = app.subscribe(&token).await;
    let save = app.save_identifiers(&token);
    let shared = async {
        for number in 0..5 {
            publish(&format!("共享旧名 => 共享新名{number}"));
            app.run(job).await;
        }
    };
    let subscribed = async {
        for number in 0..5 {
            let body = json!({"id": id, "custom_words": format!("订阅旧名 => 订阅新名{number}")});
            let body = body.to_string();
            let done = app.http("PUT", "/subscribe/", &token, &body);
            assert_eq!(done.await["success"], true);
        }
    };
    tokio::join!(save, shared, subscribed);
    app.wait(
        "订阅的识别词同步完",
        "SELECT value::text LIKE '%订阅新名4%' FROM systemconfig WHERE key = 'CustomIdentifiers'",
    )
    .await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    let read = app.http("GET", "/system/identifiers", &token, "").await;
    let words = read["data"]["identifiers"].as_array().unwrap();
    let mut wanted: Vec<_> = (0..5).map(|n| format!("手写旧{n} => 手写新{n}")).collect();
    wanted.push("共享旧名 => 共享新名4".into());
    wanted.push("订阅旧名 => 订阅新名4".into());
    wanted.push("#========以下识别词由 RemoteIdentifiers 插件添加========#".into());
    wanted.sort();
    let mut words: Vec<_> = words.iter().map(|word| word.as_str().unwrap()).collect();
    words.sort_unstable();
    assert_eq!(words, wanted);
    assert_eq!(
        named("%E5%85%B1%E4%BA%AB%E6%97%A7%E5%90%8D").await,
        "共享新名4"
    );
    assert_eq!(
        named("%E8%AE%A2%E9%98%85%E6%97%A7%E5%90%8D").await,
        "订阅新名4"
    );
    assert_eq!(named("%E6%89%8B%E5%86%99%E6%97%A73").await, "手写新3");

    // 删除订阅后撤下。
    app.http("DELETE", &format!("/subscribe/{id}"), &token, "")
        .await;
    app.wait(
        "撤下订阅的识别词",
        "SELECT value::text NOT LIKE '%订阅新名%' FROM systemconfig WHERE key = 'CustomIdentifiers'",
    )
    .await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert_eq!(named("%E6%89%8B%E5%86%99%E6%97%A73").await, "手写新3");
    app.stop().await;
}

#[test]
fn synced_identifiers_take_effect_and_keep_the_owners() {
    accept(identifiers());
}
