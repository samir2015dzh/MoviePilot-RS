//! `GET /subscribe/files/{subscribe_id}` 的契约回放（工单 #80）。
//!
//! `contracts/subscribe_completion/files.json` 由 `scripts/export_subscribe_completion_contract.py` 在 Python 版上导出。
//! 这里注入识别替身，经真实登录与路由比较响应；媒体库文件与媒体服务器条目的组装由 `mp-subscribe` 的 `files` 测试
//! 以替身比较，测试环境没有配置两者，因此跳过相应场景。

use std::sync::Arc;

use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use serde_json::{Value, json};

use crate::chain_support::{Fakes, media_info};
use crate::{Captured, Harness, contract_path};

/// 按契约的表识别；分集取当前场景。
struct Table {
    contract: Value,
    fakes: Arc<Fakes>,
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Table")
    }
}

impl MediaRecognizer for Table {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::default()
    }

    fn recognize_by_path<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        unreachable!("文件明细不按路径识别")
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let key = self.contract["by_title"][meta.name()].as_str();
        let found = media_info(key.map(|key| &self.contract["media"][key]));
        Box::pin(async move { found })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        tmdb_id: Option<i64>,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        let group = episode_group.unwrap_or("None");
        let key = format!("{}:{season}:{group}", tmdb_id.unwrap());
        let found = self.fakes.field("episodes")[key].as_array().cloned();
        Box::pin(async move { found.unwrap_or_default() })
    }

    fn recognize_media<'a>(
        &'a self,
        _: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let key = format!("{media_source}:{media_id}");
        let found = media_info(self.contract["media"].get(key));
        Box::pin(async move { found })
    }
}

async fn harness(label: &str) -> (Harness, Value) {
    let text = std::fs::read_to_string(contract_path("subscribe_completion/files.json")).unwrap();
    let contract: Value = serde_json::from_str(&text).unwrap();
    let harness = Harness::new(label, &contract, true).await;
    harness.state.set_recognizer(Arc::new(Table {
        contract: contract.clone(),
        fakes: Arc::clone(&harness.fakes),
    }));
    (harness, contract)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_files_api_matches_python_contract() {
    let (harness, contract) = harness("subscribe_files_http").await;
    let mut failures = Vec::new();
    let mut compared = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        if !scenario["files"].is_null() || !scenario["servers"].is_null() {
            continue;
        }
        let name = scenario["name"].as_str().unwrap();
        compared.push(name);
        harness.begin(scenario).await;
        for exchange in scenario["exchanges"].as_array().unwrap() {
            let (got, _) = harness.request(&exchange["request"], 0).await;
            let want = &exchange["response"];
            if *want != got {
                let request = &exchange["request"];
                failures.push(format!("{name} {request}\n  期望 {want}\n  实际 {got}"));
            }
        }
    }
    assert_eq!(
        compared,
        ["permission", "invalid", "episodes", "downloads"],
        "场景有增减"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 不能访问的订阅与不存在的订阅得到同样的空明细，不泄露归属；未登录与凭据写法不对时拒绝。
#[tokio::test]
async fn files_of_other_users_stay_hidden() {
    use tracing_subscriber::layer::SubscriberExt;

    let (harness, contract) = harness("subscribe_files_owner").await;
    let scenarios = contract["scenarios"].as_array().unwrap();
    harness.begin(&scenarios[0]).await;
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let _guard = tracing::subscriber::set_default(subscriber);
    let empty = json!({"subscribe": null, "episodes": {}});
    for id in [1, 3, 9] {
        let path = format!("/subscribe/files/{id}");
        let request = json!({"method": "GET", "path": path, "user": "user"});
        let (reply, calls) = harness.request(&request, 0).await;
        assert_eq!(reply["status"], 200);
        assert_eq!(reply["json"]["data"], empty, "{id}");
        assert!(calls.is_empty());
        for denied in [
            json!({"method": "GET", "path": path}),
            json!({"method": "GET", "path": path, "authorization": crate::API_KEY}),
            json!({"method": "GET", "path": path, "query": {"apikey": "wrong"}}),
            json!({"method": "GET", "path": path, "query": {"token": "wrong"}}),
        ] {
            let (reply, _) = harness.request(&denied, 0).await;
            let status = reply["status"].as_u64().unwrap();
            assert!([401, 403].contains(&status), "{denied} {reply}");
            assert!(!reply.to_string().contains(crate::API_KEY), "{reply}");
        }
    }
    // 停用后已签发的令牌失效
    let request = json!({"method": "GET", "path": "/subscribe/files/2", "user": "user"});
    let (reply, _) = harness.request(&request, 0).await;
    assert_eq!(reply["json"]["data"]["subscribe"]["id"], 2, "{reply}");
    sqlx::query("UPDATE \"user\" SET is_active = false WHERE name = 'user'")
        .execute(&harness.pool)
        .await
        .unwrap();
    let (reply, _) = harness.request(&request, 0).await;
    assert!(reply["status"].as_u64().unwrap() >= 400, "{reply}");
    let logs = captured.0.lock().unwrap().clone();
    let session = harness.tokens["user"].as_str().unwrap();
    for secret in [crate::API_KEY, session.trim_start_matches("Bearer ")] {
        assert!(!logs.contains(secret), "日志含有凭据");
    }
}

/// 生产的下载端口：没有配置下载器时核对为空、候选下载不成，订阅与提交记录都不变，也不产生完成记录。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_downloads_leave_the_subscription_when_nothing_is_submitted() {
    use mp_download::batch::{NoExists, NotExistMediaInfo};
    use mp_download::submission::DownloadContext;
    use mp_download::submission::context::TorrentInfo;
    use mp_subscribe::policy::CandidateRequest;

    let (harness, contract) = harness("subscribe_downloads").await;
    harness
        .begin(&json!({"seed": [
            "INSERT INTO subscribe (name, year, type, media_source, media_id, season, state, username, \
             total_episode, manual_total_episode, lack_episode) VALUES \
             ('剧甲', '2023', '电视剧', 'themoviedb', '100', 1, 'R', 'user', 4, 1, 4)"
        ]}))
        .await;
    let service = harness.state.auth().unwrap();
    let chain = harness.state.subscribe_chain_with_library(&service).await;
    let chain = chain.unwrap();
    let pending = chain.reconcile_pending_downloads(None, None).await.unwrap();
    assert!(pending.confirmed.is_empty());

    let mut conn = harness.pool.acquire().await.unwrap();
    let subscribe = mp_subscribe::repository::get(&mut conn, 1).await.unwrap();
    let subscribe = subscribe.unwrap();
    drop(conn);
    let title = "剧甲 S01E01";
    // 没有下载链接，提交在取种子前就失败，不产生网络请求
    let torrent = json!({"title": title, "pri_order": 80});
    let context = DownloadContext {
        meta: Some(mp_meta::parse_metainfo(
            title,
            None,
            None,
            &ParseOptions::default(),
        )),
        media: media_info(contract["media"].get("themoviedb:100")).unwrap(),
        torrent: Some(TorrentInfo::from_dict(torrent.as_object().unwrap())),
        ..DownloadContext::default()
    };
    let key = mp_subscribe::priority::subscribe_media_key(&subscribe).unwrap();
    let info = NotExistMediaInfo {
        season: Some(1),
        episodes: vec![1, 2, 3, 4],
        total_episode: Some(4),
        start_episode: Some(1),
        require_complete_coverage: false,
    };
    let no_exists = NoExists::from([(key.clone(), [(1, info)].into())]);
    let outcome = Box::pin(chain.submit_candidates(CandidateRequest {
        subscribe: &subscribe,
        contexts: vec![context],
        no_exists: no_exists.clone(),
        media_key: &key,
        allow_paused: false,
        eligible_targets: None,
        observer: None,
    }))
    .await
    .unwrap();
    assert!(outcome.downloads.is_empty());
    assert_eq!(outcome.no_exists.len(), 1);
    let kept: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM subscribe WHERE lack_episode = 4 AND note IS NULL), \
         (SELECT count(*) FROM subscribehistory), (SELECT count(*) FROM downloadhistory), \
         (SELECT count(*) FROM downloadpending)",
    )
    .fetch_one(&harness.pool)
    .await
    .unwrap();
    assert_eq!(kept, (1, 0, 0, 0));
}
