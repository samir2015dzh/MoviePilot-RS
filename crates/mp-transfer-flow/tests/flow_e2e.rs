//! 端到端：`do_transfer` 在临时媒体库上完成识别、准入、规划、执行与结算（同步与后台队列两条路径），
//! 以及进程重启后由恢复调度把遗留的持久任务送回整理队列执行、目录监控经整理准入端口提交的文件进入队列。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::{
    TempDir, build_sized_tree, clock, fresh_db, local_storage, media_from_spec, storage_with,
};
use mp_history::retry::FailedRetryCache;
use mp_meta::{MediaType, MetaInfo, ParseOptions, ParseOptionsInput, parse_metainfo_path};
use mp_monitor::{TransferIntake, TransferSubmission};
use mp_naming::{CategoryResolver, NamingSettings};
use mp_recognize::MediaInfo;
use mp_transfer::planner::build_planning_input;
use mp_transfer::task::TransferTask;
use mp_transfer_flow::files::FileRules;
use mp_transfer_flow::intake::FlowIntake;
use mp_transfer_flow::queue::ClearedQueue;
use mp_transfer_flow::recognizer::{BoxFuture, FlowRecognizer, IdQuery, MetaQuery};
use mp_transfer_flow::redo::RedoIdentity;
use mp_transfer_flow::workflow::{
    FlowConfig, FlowDeps, FlowEnv, FlowEnvSource, TransferFlow, TransferRequest,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Notify, Semaphore};

const MB: u64 = 1024 * 1024;

/// 按识别名返回固定电影。
struct MovieRecognizer;

/// 数据源是否已恢复（只有 `an_unreachable_source_defers_the_task` 使用）。
static RECOVERED: AtomicBool = AtomicBool::new(false);

impl FlowRecognizer for MovieRecognizer {
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        let name = meta.name();
        let media = match name.as_str() {
            "Movie" => media_from_spec(&json!({
                "type": "电影", "title": "Movie", "year": "2026", "tmdb_id": 550,
                "media_source": "themoviedb", "media_id": "550", "category": "外语电影"})),
            "Other" => media_from_spec(&json!({
                "type": "电影", "title": "Other", "year": "2025", "tmdb_id": 551,
                "media_source": "themoviedb", "media_id": "551", "category": "外语电影"})),
            "Replay" => media_from_spec(&json!({
                "type": "电影", "title": "Replay", "year": "2024", "tmdb_id": 552,
                "media_source": "themoviedb", "media_id": "552", "category": "外语电影"})),
            "Intake" => media_from_spec(&json!({
                "type": "电影", "title": "Intake", "year": "2023", "tmdb_id": 553,
                "media_source": "themoviedb", "media_id": "553", "category": "外语电影"})),
            // 数据源第一次连不上，之后恢复。
            "Flaky" if !RECOVERED.swap(true, Ordering::SeqCst) => {
                return Box::pin(async {
                    mp_media::outage::note();
                    None
                });
            }
            "Flaky" => media_from_spec(&json!({
                "type": "电影", "title": "Flaky", "year": "2019", "tmdb_id": 554,
                "media_source": "themoviedb", "media_id": "554", "category": "外语电影"})),
            "Panic" => panic!("识别时程序异常"),
            _ => None,
        };
        Box::pin(async move { media })
    }

    /// 按编号只认得一部电影，用于指定身份的重新整理。
    fn recognize_media(&self, query: IdQuery) -> BoxFuture<'_, Option<MediaInfo>> {
        let media = (query.media_source == "themoviedb" && query.media_id == "560")
            .then(|| {
                media_from_spec(&json!({
                "type": "电影", "title": "Redone", "year": "2022", "tmdb_id": 560,
                "media_source": "themoviedb", "media_id": "560", "category": "外语电影"}))
            })
            .flatten();
        Box::pin(async move { media })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: i64,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }
}

struct Env {
    root: String,
    settings: mp_config::Settings,
}

impl Env {
    fn rules(&self) -> FileRules {
        FileRules::from_settings(&self.settings)
    }
}

impl FlowEnvSource for Env {
    fn load(&self) -> BoxFuture<'_, Result<FlowEnv, String>> {
        let root = &self.root;
        let rules = self.rules();
        let all: Vec<String> = [rules.media_exts, rules.subtitle_exts, rules.audio_exts].concat();
        let env = FlowEnv::from_config(FlowConfig {
            directories: json!([{
                "name": "默认", "storage": "local", "download_path": format!("{root}/downloads"),
                "priority": 0, "monitor_type": "downloader", "media_type": "", "media_category": "",
                "download_type_folder": false, "download_category_folder": false,
                "transfer_type": "copy", "overwrite_mode": "never",
                "library_path": format!("{root}/library"), "library_storage": "local",
                "renaming": true, "scraping": false, "notify": false,
                "library_type_folder": true, "library_category_folder": false}]),
            storages: vec![
                json!({"id": "local", "type": "local", "name": "本地存储"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ],
            resolver: CategoryResolver::new(None),
            naming: NamingSettings::from_settings(&self.settings, "test-host"),
            exclude_words: Value::Null,
            parse_options: ParseOptions::from_input(ParseOptionsInput {
                media_exts: Some(all),
                ..ParseOptionsInput::default()
            }),
            scrape_follow_tmdb: true,
            max_failed_retries: 3,
        });
        Box::pin(async move { Ok(env) })
    }
}

fn settings(config_dir: &Path) -> mp_config::Settings {
    mp_config::Settings::load_with(
        mp_config::Environment::new([("CONFIG_DIR", config_dir.to_string_lossy().into_owned())]),
        Vec::new(),
    )
    .unwrap()
}

fn flow(pool: &PgPool, root: &str, config_dir: &Path, owner: &str) -> Arc<TransferFlow> {
    let env = Env {
        root: root.to_owned(),
        settings: settings(config_dir),
    };
    let rules = env.rules();
    flow_with(pool, owner, rules, Arc::new(env))
}

fn flow_with(
    pool: &PgPool,
    owner: &str,
    rules: FileRules,
    env: Arc<dyn FlowEnvSource>,
) -> Arc<TransferFlow> {
    flow_on(local_storage(), pool, owner, rules, env)
}

fn flow_on(
    storage: mp_storage::LocalStorage,
    pool: &PgPool,
    owner: &str,
    rules: FileRules,
    env: Arc<dyn FlowEnvSource>,
) -> Arc<TransferFlow> {
    let (_manual, history_clock) = clock();
    Arc::new(TransferFlow::new(FlowDeps {
        pool: pool.clone(),
        clock: history_clock,
        owner_id: owner.into(),
        storage,
        rules: rules.into(),
        recognizer: Arc::new(MovieRecognizer),
        env,
        retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
        effects: None,
        followup: None,
        scrape: None,
        queue_probe: None,
    }))
}

/// 第二次读配置起停住，直到放行：第一次是整理入口，第二次是取走任务的队列 worker。
struct WorkerGate {
    env: Env,
    loads: AtomicUsize,
    arrived: Notify,
    open: Semaphore,
}

impl FlowEnvSource for WorkerGate {
    fn load(&self) -> BoxFuture<'_, Result<FlowEnv, String>> {
        Box::pin(async {
            if self.loads.fetch_add(1, Ordering::SeqCst) > 0 {
                self.arrived.notify_one();
                self.open.acquire().await.unwrap().forget();
                self.open.add_permits(1);
            }
            self.env.load().await
        })
    }
}

fn library_files(root: &str) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(&PathBuf::from(root).join("library"), &mut out);
    out.sort();
    out.into_iter()
        .map(|p| p.replacen(root, "<root>", 1))
        .collect()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// 等待整理历史达到期望条数且没有遗留登记（最多 60 秒）。
///
/// 超时返回错误而不是直接恐慌：调用方先关闭队列 worker 再断言，否则阻塞线程上的 worker 不退出，
/// 测试运行时无法结束，失败信息也不会输出。
async fn wait_until_settled(pool: &PgPool, histories: i64) -> Result<(), String> {
    let mut last = (0, 0);
    for _ in 0..600 {
        let done = count(pool, "SELECT count(*) FROM transferhistory").await;
        let pending = count(pool, "SELECT count(*) FROM transferpending").await;
        if done >= histories && pending == 0 {
            return Ok(());
        }
        last = (done, pending);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT task_id, state, lease_owner FROM transferpending ORDER BY task_id")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    Err(format!(
        "整理队列未在期限内完成：历史 {} 条、遗留登记 {} 条 {rows:?}",
        last.0, last.1
    ))
}

fn tree() -> Vec<Value> {
    vec![
        json!({"path": "downloads/Movie.2026.1080p.mkv", "size": 2 * MB}),
        json!({"path": "downloads/Other.2025.1080p.mkv", "size": 2 * MB}),
        json!({"path": "downloads/Replay.2024.1080p.mkv", "size": 2 * MB}),
        json!({"path": "downloads/Intake.2023.1080p.mkv", "size": 2 * MB}),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn do_transfer_sync_and_queue_settle() {
    let temp = TempDir::new("mp-transfer-flow-e2e-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t50_e2e").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-a");
    let storage = local_storage();

    // 同步：识别、准入、规划、执行与结算在本次调用内完成。
    let item = storage
        .get_item(&temp.0.join("downloads/Movie.2026.1080p.mkv"))
        .await
        .unwrap()
        .unwrap();
    let mut request = TransferRequest::new(item);
    request.background = false;
    request.report_results = true;
    let result = flow.do_transfer(request, None).await.unwrap();
    assert!(result.success, "{}", result.payload);
    assert_eq!(
        result.payload["items"][0]["state"], "completed",
        "{}",
        result.payload
    );
    assert_eq!(
        library_files(&root),
        vec!["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"]
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferhistory WHERE status").await,
        1
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferpending").await,
        0
    );
    // 源文件保留（复制）。
    assert!(temp.0.join("downloads/Movie.2026.1080p.mkv").exists());

    // 后台：准入入队后由 worker 执行。
    flow.start(1);
    let item = storage
        .get_item(&temp.0.join("downloads/Other.2025.1080p.mkv"))
        .await
        .unwrap()
        .unwrap();
    let mut request = TransferRequest::new(item);
    request.report_results = true;
    let result = flow.do_transfer(request, None).await;
    let settled = wait_until_settled(&pool, 2).await;
    flow.close().await;
    let result = result.unwrap();
    assert!(result.success, "{}", result.payload);
    assert_eq!(result.payload["items"][0]["state"], "accepted");
    settled.unwrap();
    assert!(
        library_files(&root)
            .contains(&"<root>/library/电影/Other (2025)/Other (2025) - 1080p.mkv".to_owned())
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferhistory WHERE status").await,
        2
    );
    assert_eq!(flow.jobs().pending_total(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_replays_pending_into_queue() {
    let temp = TempDir::new("mp-transfer-flow-replay-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t50_replay").await;

    // 上一进程：任务已持久准入，但在入队执行前退出（租约释放，登记保留）。
    let previous = flow(&pool, &root, &temp.0.join("config"), "owner-old");
    let item = local_storage()
        .get_item(&temp.0.join("downloads/Replay.2024.1080p.mkv"))
        .await
        .unwrap()
        .unwrap();
    let env = Env {
        root: root.clone(),
        settings: settings(&temp.0.join("config")),
    };
    let options = env.load().await.unwrap().parse_options;
    let mut task = TransferTask::new(item.clone());
    task.meta = Some(parse_metainfo_path(
        &format!("{root}/downloads/Replay.2024.1080p.mkv"),
        None,
        &options,
    ));
    // 与 `do_transfer` 构造的任务相同：未指定的子目录开关保持 `None`，由目录配置决定。
    task.library_type_folder = None;
    task.library_category_folder = None;
    task.background = Some(true);
    task.manual = Some(false);
    task.downloader = Some("qb".into());
    task.download_hash = Some("hash-r".into());
    previous
        .leases()
        .admit_transfer(&mut task, None, |t| build_planning_input(t, None))
        .await
        .unwrap();
    previous.leases().release_task(&task, None).await;
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferpending").await,
        1
    );
    // 有未结算的任务时，这个种子不能算整理完成；其他种子、其他下载器不受影响。
    let unsettled = |hash: &'static str, downloader: Option<&'static str>| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            mp_history::pending::has_torrent_tasks(&mut conn, hash, downloader)
                .await
                .unwrap()
        }
    };
    assert!(unsettled("hash-r", Some("qb")).await);
    assert!(unsettled("hash-r", None).await);
    assert!(!unsettled("hash-r", Some("tr")).await);
    assert!(!unsettled("hash-x", Some("qb")).await);
    drop(previous);

    // 新进程启动：恢复调度认领遗留任务并送入整理队列执行。
    let current = flow(&pool, &root, &temp.0.join("config"), "owner-new");
    current.start(1);
    let settled = wait_until_settled(&pool, 1).await;
    current.close().await;
    settled.unwrap();
    assert_eq!(
        library_files(&root),
        vec!["<root>/library/电影/Replay (2024)/Replay (2024) - 1080p.mkv"]
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferhistory WHERE status").await,
        1
    );
    assert!(!unsettled("hash-r", Some("qb")).await);
}

/// 没有识别信息的旧登记经整理入口重新入队。worker 取走任务后，恢复扫描才核对它有没有入队：
/// 这时仍要算已入队，否则刚开始的整理会被释放租约，每轮扫描都重来、永远做不完。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_task_keeps_its_lease_after_a_worker_takes_it() {
    let temp = TempDir::new("mp-transfer-flow-taken-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t110_taken").await;
    let previous = flow(&pool, &root, &temp.0.join("config"), "owner-old");
    let item = local_storage()
        .get_item(&temp.0.join("downloads/Replay.2024.1080p.mkv"))
        .await
        .unwrap()
        .unwrap();
    let mut task = TransferTask::new(item);
    task.background = Some(true);
    task.manual = Some(false);
    let admission = previous
        .leases()
        .admit_transfer(&mut task, None, |t| build_planning_input(t, None))
        .await
        .unwrap();
    previous.leases().release_task(&task, None).await;
    drop(previous);

    let env = Env {
        root: root.clone(),
        settings: settings(&temp.0.join("config")),
    };
    let rules = env.rules();
    let gate = Arc::new(WorkerGate {
        env,
        loads: AtomicUsize::new(0),
        arrived: Notify::new(),
        open: Semaphore::new(0),
    });
    let current = flow_with(&pool, "owner-new", rules, gate.clone());
    current.start(1);
    let arrived = tokio::time::timeout(Duration::from_mins(1), gate.arrived.notified()).await;
    let enqueued = current
        .leases()
        .owned_token(&admission.task_id)
        .is_some_and(|token| current.leases().is_enqueued(&admission.task_id, &token));
    gate.open.add_permits(1);
    let settled = wait_until_settled(&pool, 1).await;
    current.close().await;
    arrived.unwrap();
    assert!(enqueued, "取走后不再算已入队");
    settled.unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferhistory WHERE status").await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn monitor_intake_queues_and_settles() {
    let temp = TempDir::new("mp-transfer-flow-intake-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t50_intake").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-intake");
    flow.start(1);
    let item = local_storage()
        .get_item(&temp.0.join("downloads/Intake.2023.1080p.mkv"))
        .await
        .unwrap()
        .unwrap();
    // 目录监控的提交：`do_transfer(fileitem=…, mtype=…)` 的缺省参数（后台入队）。
    let submitted = FlowIntake::new(flow.clone())
        .submit(TransferSubmission {
            fileitem: item,
            mtype: Some(mp_meta::MediaType::Movie),
        })
        .await;
    let settled = wait_until_settled(&pool, 1).await;
    flow.close().await;
    submitted.unwrap();
    settled.unwrap();
    assert_eq!(
        library_files(&root),
        vec!["<root>/library/电影/Intake (2023)/Intake (2023) - 1080p.mkv"]
    );
    let (items, total) = flow.queue_page(1, 100, 120).unwrap();
    assert_eq!((items.len(), total), (0, 0), "{items:?}");
    assert_eq!(flow.jobs().pending_total(), 0);
}

/// 旧下载记录没有识别词快照：按来源反查订阅，文件按改写后的名称识别入库（工单 #80）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_download_uses_subscription_words() {
    let temp = TempDir::new("mp-transfer-flow-words-");
    let root = temp.root();
    let tree = [json!({"path": "downloads/Obscure.2026.1080p.mkv", "size": 2 * MB})];
    build_sized_tree(&temp.0, &tree, 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t80_legacy_words").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-words");
    let path = temp.0.join("downloads/Obscure.2026.1080p.mkv");
    sqlx::query(
        "INSERT INTO subscribe (name, year, type, media_source, media_id, state, custom_words) \
         VALUES ('Movie', '2026', '电影', 'themoviedb', '550', 'R', 'Obscure => Movie')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let keyword = json!({"type": "电影", "media_source": "themoviedb", "media_id": "550"});
    let note = json!({"source": format!("Subscribe|{keyword}")});
    sqlx::query(
        "INSERT INTO downloadhistory (path, type, title, download_hash, note) \
         VALUES ($1, '电影', 'Movie', 'h1', $2::json)",
    )
    .bind(path.to_string_lossy().into_owned())
    .bind(note.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let item = local_storage().get_item(&path).await.unwrap().unwrap();
    let mut request = TransferRequest::new(item);
    request.background = false;
    request.report_results = true;
    request.download_hash = Some("h1".into());
    let result = flow.do_transfer(request, None).await.unwrap();
    assert!(result.success, "{}", result.payload);
    assert_eq!(
        library_files(&root),
        vec!["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"]
    );
}

/// 按历史重新整理（`/redo`）：指定身份时放弃旧任务、删除旧目标后重新规划；旧历史（没有持久任务）按路径识别。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redo_replaces_the_previous_result() {
    let temp = TempDir::new("mp-transfer-flow-redo-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t88_redo").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-r");
    let source = temp.0.join("downloads/Movie.2026.1080p.mkv");
    let item = local_storage().get_item(&source).await.unwrap().unwrap();
    let mut request = TransferRequest::new(item);
    request.background = false;
    assert!(flow.do_transfer(request, None).await.unwrap().success);
    let last = || async {
        sqlx::query_scalar::<_, i32>("SELECT max(id) FROM transferhistory")
            .fetch_one(&pool)
            .await
            .map(i64::from)
            .unwrap()
    };
    let identity = |media_id: &str| RedoIdentity {
        source: "themoviedb".into(),
        media_id: media_id.into(),
        mtype: Some(MediaType::Movie),
    };
    let first = last().await;

    let missing = flow.redo(first + 100, None, false).await.unwrap();
    assert_eq!(missing, (false, "整理记录不存在".to_owned()));
    // 识别不到时不动旧文件和历史。
    let unknown = flow.redo(first, Some(identity("1")), false).await.unwrap();
    assert_eq!(
        unknown,
        (
            false,
            "未识别到媒体信息，请检查媒体来源和媒体 ID 后重试".to_owned()
        )
    );
    let library = vec!["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"];
    assert_eq!(library_files(&root), library);

    let redone = flow
        .redo(first, Some(identity("560")), false)
        .await
        .unwrap();
    assert_eq!(redone, (true, String::new()));
    let library = vec!["<root>/library/电影/Redone (2022)/Redone (2022) - 1080p.mkv"];
    assert_eq!(library_files(&root), library);
    let total = "SELECT count(*) FROM transferhistory";
    assert_eq!(count(&pool, total).await, 1);

    // 历史没有媒体身份时按源路径重新识别。
    sqlx::query("UPDATE transferhistory SET media_source = NULL, media_id = NULL")
        .execute(&pool)
        .await
        .unwrap();
    let redone = flow.redo(last().await, None, false).await.unwrap();
    assert_eq!(redone, (true, String::new()));
    let library = vec!["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"];
    assert_eq!(library_files(&root), library);

    // 源文件数据缺失或损坏时无法重新整理，不能先删掉媒体库里的文件。
    let saved: Value = sqlx::query_scalar("SELECT src_fileitem FROM transferhistory")
        .fetch_one(&pool)
        .await
        .unwrap();
    for broken in [None, Some(json!({})), Some(json!({"path": 1}))] {
        sqlx::query("UPDATE transferhistory SET src_fileitem = $1")
            .bind(&broken)
            .execute(&pool)
            .await
            .unwrap();
        let refused = flow
            .redo(last().await, Some(identity("560")), false)
            .await
            .unwrap();
        assert_eq!(
            refused,
            (false, "源文件历史数据无效".to_owned()),
            "{broken:?}"
        );
        assert_eq!(library_files(&root), library, "{broken:?}");
        assert_eq!(count(&pool, total).await, 1);
    }
    sqlx::query("UPDATE transferhistory SET src_fileitem = $1")
        .bind(saved)
        .execute(&pool)
        .await
        .unwrap();

    // 带持久任务的历史只登记重试；任务已不存在时说明无法重试。
    sqlx::query("UPDATE transferhistory SET transfer_task_id = 'gone'")
        .execute(&pool)
        .await
        .unwrap();
    let durable = flow.redo(last().await, None, false).await.unwrap();
    assert_eq!(
        durable,
        (false, "整理任务暂时无法重试，请稍后重试".to_owned())
    );
    std::fs::remove_file(&source).unwrap();
    let gone = flow
        .redo(last().await, Some(identity("560")), false)
        .await
        .unwrap();
    assert_eq!(gone, (false, format!("源目录不存在：{}", source.display())));
}

/// 媒体库里已有同名文件、按“不覆盖”失败的记录：不管怎样重试，都不能删掉那个不是自己写入的文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retrying_a_refused_overwrite_keeps_the_existing_file() {
    let temp = TempDir::new("mp-transfer-flow-refused-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let existing = temp
        .0
        .join("library/电影/Movie (2026)/Movie (2026) - 1080p.mkv");
    std::fs::create_dir_all(existing.parent().unwrap()).unwrap();
    std::fs::write(&existing, "already here").unwrap();
    let (_db, pool) = fresh_db("refused_overwrite").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-k");
    let source = temp.0.join("downloads/Movie.2026.1080p.mkv");
    let identity = || RedoIdentity {
        source: "themoviedb".into(),
        media_id: "560".into(),
        mtype: Some(MediaType::Movie),
    };
    let redone = temp
        .0
        .join("library/电影/Redone (2022)/Redone (2022) - 1080p.mkv");

    for retry in ["redo", "redo-with-identity", "manual"] {
        for table in ["transferhistory", "transferpending"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&pool)
                .await
                .unwrap();
        }
        let _ = std::fs::remove_file(&redone);
        let item = local_storage().get_item(&source).await.unwrap().unwrap();
        let mut request = TransferRequest::new(item);
        request.background = false;
        let failed = flow.do_transfer(request.clone(), None).await.unwrap();
        assert!(!failed.success, "{retry}: {}", failed.payload);
        let (id, message): (i32, String) = sqlx::query_as(
            "SELECT id, errmsg FROM transferhistory WHERE NOT status AND dest_fileitem IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(message.contains("媒体库存在同名文件"), "{message}");

        match retry {
            // 重新生成计划：目标没变，仍然拒绝覆盖。没有媒体身份时按源路径识别。
            "redo" => {
                sqlx::query("UPDATE transferhistory SET media_source = NULL, media_id = NULL")
                    .execute(&pool)
                    .await
                    .unwrap();
                let (success, message) = flow.redo(id.into(), None, true).await.unwrap();
                assert!(!success);
                assert!(message.contains("媒体库存在同名文件"), "{message}");
            }
            "redo-with-identity" => {
                let result = flow.redo(id.into(), Some(identity()), false).await.unwrap();
                assert_eq!(result, (true, String::new()));
                assert!(redone.exists());
            }
            _ => {
                request.manual = true;
                request.media_source = Some("themoviedb".into());
                request.media_id = Some("560".into());
                request.mtype = Some(MediaType::Movie);
                let result = flow.do_transfer(request, None).await.unwrap();
                assert!(result.success, "{}", result.payload);
                assert!(redone.exists());
            }
        }
        assert!(
            std::fs::read(&existing).is_ok_and(|content| content == b"already here"),
            "{retry}"
        );
    }
}

/// 洗版前后两条记录指向同一路径：重新整理旧的那条，不能删掉后来覆盖上去的文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redoing_an_overwritten_record_keeps_the_newer_file() {
    let temp = TempDir::new("mp-transfer-flow-superseded-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("superseded_redo").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-s");
    let source = temp.0.join("downloads/Movie.2026.1080p.mkv");
    let target = temp
        .0
        .join("library/电影/Movie (2026)/Movie (2026) - 1080p.mkv");
    let task = "UPDATE transferhistory SET transfer_task_id = NULL, \
         transfer_settlement_revision = NULL WHERE transfer_task_id IS NOT NULL";
    for durable in [true, false] {
        sqlx::query("DELETE FROM transferhistory")
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(temp.0.join("library"));
        let item = local_storage().get_item(&source).await.unwrap().unwrap();
        let mut request = TransferRequest::new(item);
        request.background = false;
        assert!(
            flow.do_transfer(request.clone(), None)
                .await
                .unwrap()
                .success
        );
        if !durable {
            sqlx::query(task).execute(&pool).await.unwrap();
        }
        let old: i32 = sqlx::query_scalar(
            "INSERT INTO transferhistory (src, src_storage, dest, dest_storage, dest_fileitem, status, \
             mode, date, auto_paused) SELECT '/downloads/newer.mkv', 'local', dest, dest_storage, \
             dest_fileitem, true, mode, '2099-01-01 00:00:00', false FROM transferhistory \
             RETURNING id - 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, "newer").unwrap();
        let identity = RedoIdentity {
            source: "themoviedb".into(),
            media_id: "560".into(),
            mtype: Some(MediaType::Movie),
        };
        let result = flow.redo(old.into(), Some(identity), false).await.unwrap();
        assert_eq!(result, (true, String::new()), "{durable}");
        assert!(
            std::fs::read(&target).is_ok_and(|content| content == b"newer"),
            "{durable}"
        );
    }
}

/// 某个文件触发程序异常：这个文件的租约释放、留待重试，队列继续处理后面的文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panicking_task_does_not_stop_the_queue() {
    let temp = TempDir::new("mp-transfer-flow-panic-");
    let root = temp.root();
    let mut files = tree();
    files.push(json!({"path": "downloads/Panic.2020.1080p.mkv", "size": 2 * MB}));
    build_sized_tree(&temp.0, &files, 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("queue_panic").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-p");
    flow.start(1);
    assert!(submit(&flow, item(&temp, "Panic.2020.1080p.mkv").await).await);
    assert!(submit(&flow, item(&temp, "Movie.2026.1080p.mkv").await).await);
    let idle = wait_until_idle(&flow).await;
    let jobs = flow.queue_list(0).len();
    let rows: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT src_path, lease_token, last_error FROM transferpending")
            .fetch_all(&pool)
            .await
            .unwrap();
    flow.close().await;
    assert!(idle, "{rows:?}");
    assert_eq!(
        library_files(&root),
        ["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"]
    );
    assert_eq!(jobs, 0);
    let [(path, lease, error)] = &rows[..] else {
        panic!("{rows:?}");
    };
    assert!(path.ends_with("Panic.2020.1080p.mkv"));
    assert_eq!(*lease, None);
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("识别时程序异常"))
    );
}

/// 数据源连不上：不写失败记录、不计失败次数，登记保留；恢复后再处理同一登记就能入库。真的查无此片仍记失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_source_defers_the_task() {
    let temp = TempDir::new("mp-transfer-flow-offline-");
    let root = temp.root();
    let files = [
        json!({"path": "downloads/Flaky.2019.1080p.mkv", "size": 2 * MB}),
        json!({"path": "downloads/Nothing.2018.1080p.mkv", "size": 2 * MB}),
    ];
    build_sized_tree(&temp.0, &files, 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("source_offline").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-o");
    let run = async |name: &str| {
        let mut request = TransferRequest::new(item(&temp, name).await);
        request.background = false;
        let result = flow.do_transfer(request, None).await.unwrap();
        (result.success, result.payload.to_string())
    };
    let (success, message) = run("Flaky.2019.1080p.mkv").await;
    assert!(
        !success && message.contains("连接不上媒体数据源"),
        "{message}"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferhistory").await,
        0
    );
    let (lease, error): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT lease_token, last_error FROM transferpending")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(lease, None);
    assert!(error.is_some_and(|e| e.contains("连接不上媒体数据源")));

    // 本进程要过几分钟才再试；新启动的流程立即回放。
    let restarted = self::flow(&pool, &root, &temp.0.join("config"), "owner-n");
    restarted.start(1);
    let settled = wait_until_settled(&pool, 1).await;
    restarted.close().await;
    settled.unwrap();
    assert_eq!(
        library_files(&root),
        ["<root>/library/电影/Flaky (2019)/Flaky (2019) - 1080p.mkv"]
    );
    let failed = "SELECT count(*) FROM transferhistory WHERE NOT status";
    assert_eq!(count(&pool, failed).await, 0);
    assert!(!run("Nothing.2018.1080p.mkv").await.0);
    assert_eq!(count(&pool, failed).await, 1);
}

/// 本轮有文件没登记成功（目录读不出来、入队失败）时丢掉扫描记录，种子因此不会打上“已整理”；全部登记时保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_scans_leave_the_torrent_for_the_next_round() {
    let temp = TempDir::new("mp-transfer-flow-scan-");
    let root = temp.root();
    let config = temp.0.join("config");
    std::fs::create_dir_all(&config).unwrap();
    for name in [
        "downloads/Pack/Movie.2026.1080p.mkv",
        "downloads/Pack/Extra/Other.2025.1080p.mkv",
    ] {
        build_sized_tree(
            &temp.0,
            &[json!({"path": name, "size": 2 * MB})],
            1_767_225_600.0,
        );
    }
    let (_db, pool) = fresh_db("incomplete_scan").await;
    // 剩余正常的磁盘操作次数，用完后的那一次失败。
    let left = Arc::new(AtomicUsize::new(usize::MAX));
    let calls = Arc::clone(&left);
    let storage = storage_with(Arc::new(move || mp_fsworker::FsProxySettings {
        enabled: calls.fetch_sub(1, Ordering::SeqCst) == 0,
        ..mp_fsworker::FsProxySettings::default()
    }));
    let env = Env {
        root: root.clone(),
        settings: settings(&config),
    };
    let flow = flow_on(storage, &pool, "owner-c", env.rules(), Arc::new(env));
    let pack = item(&temp, "Pack").await;
    let scan = async |fail_after: usize| {
        flow.set_transfer_scan_size(Some("qb".into()), "hash".into(), Some(1.0));
        let mut request = TransferRequest::new(pack.clone());
        request.downloader = Some("qb".into());
        request.download_hash = Some("hash".into());
        left.store(fail_after, Ordering::SeqCst);
        flow.do_transfer(request, None).await.unwrap();
        left.store(usize::MAX, Ordering::SeqCst);
        flow.transfer_scan_sizes().len()
    };
    // 队列还没启动，入队失败。
    assert_eq!(scan(usize::MAX).await, 0);
    flow.start(1);
    // 前两次操作核对根目录；之后五次列出根目录与子目录，任何一次失败都是扫描不完整。
    let mut forgotten = Vec::new();
    for fail_after in 2..=6 {
        forgotten.push(scan(fail_after).await);
    }
    let complete = scan(usize::MAX).await;
    let idle = wait_until_idle(&flow).await;
    flow.close().await;
    assert!(idle);
    assert_eq!((forgotten, complete), (vec![0; 5], 1));
    assert_eq!(library_files(&root).len(), 2);
}

/// 停在 worker 刚取走 `Movie` 的时刻，`Other` 在队列里等待。
struct Busy {
    temp: TempDir,
    root: String,
    _db: support::TestDb,
    pool: PgPool,
    gate: Arc<WorkerGate>,
    flow: Arc<TransferFlow>,
}

async fn item(temp: &TempDir, name: &str) -> mp_storage::FileItem {
    let path = temp.0.join("downloads").join(name);
    local_storage().get_item(&path).await.unwrap().unwrap()
}

async fn submit(flow: &Arc<TransferFlow>, item: mp_storage::FileItem) -> bool {
    let request = TransferRequest::new(item);
    flow.do_transfer(request, None).await.unwrap().success
}

/// 直接登记一条由 `flow` 持有、尚未入队的任务，随后释放租约。
async fn admit_only(flow: &TransferFlow, item: mp_storage::FileItem) -> String {
    let mut task = TransferTask::new(item);
    task.background = Some(true);
    let admission = flow
        .leases()
        .admit_transfer(&mut task, None, |t| build_planning_input(t, None))
        .await
        .unwrap();
    flow.leases().release_task(&task, None).await;
    admission.task_id
}

async fn busy(label: &str) -> Busy {
    let temp = TempDir::new("mp-transfer-flow-stop-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (db, pool) = fresh_db(label).await;
    let env = Env {
        root: root.clone(),
        settings: settings(&temp.0.join("config")),
    };
    let rules = env.rules();
    let gate = Arc::new(WorkerGate {
        env,
        loads: AtomicUsize::new(0),
        arrived: Notify::new(),
        open: Semaphore::new(0),
    });
    let flow = flow_with(&pool, "owner-stop", rules, gate.clone());
    flow.start(1);
    assert!(submit(&flow, item(&temp, "Movie.2026.1080p.mkv").await).await);
    tokio::time::timeout(Duration::from_mins(1), gate.arrived.notified())
        .await
        .unwrap();
    // 整理入口也要读配置，会停在同一处，所以直接入队。
    let mut task = TransferTask::new(item(&temp, "Other.2025.1080p.mkv").await);
    task.background = Some(true);
    let queued = mp_transfer_flow::workflow::FlowTask {
        task,
        download_history: None,
        transfer_batch_id: None,
        meta_restored: false,
        terminal_settled: false,
    };
    assert!(Box::pin(flow.put_to_queue(queued)).await.unwrap());
    assert_eq!(flow.queued_count(), 2);
    Busy {
        temp,
        root,
        _db: db,
        pool,
        gate,
        flow,
    }
}

/// 等待队列里的任务全部结束（最多 30 秒）。
async fn wait_until_idle(flow: &TransferFlow) -> bool {
    for _ in 0..300 {
        if flow.queued_count() == 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// 停止整个队列：等待中、等待恢复与刚取走还没动文件的任务都取消，人工复核与其他进程的任务保留；
/// 之后同一文件可以重新整理。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_the_queue_cancels_everything_not_started() {
    let busy = busy("t124_clear").await;
    let flow = &busy.flow;
    // 重启后等待恢复的登记；唯一的 worker 已占满，恢复扫描不会认领。
    let waiting = admit_only(flow, item(&busy.temp, "Replay.2024.1080p.mkv").await).await;
    let review = admit_only(flow, item(&busy.temp, "Intake.2023.1080p.mkv").await).await;
    sqlx::query("UPDATE transferpending SET execution_state = 'manual_review' WHERE task_id = $1")
        .bind(&review)
        .execute(&busy.pool)
        .await
        .unwrap();
    // 另一个进程正在处理的任务。
    std::fs::write(busy.temp.0.join("downloads/Foreign.2022.mkv"), b"x").unwrap();
    let foreign = admit_only(flow, item(&busy.temp, "Foreign.2022.mkv").await).await;
    sqlx::query(
        "UPDATE transferpending SET lease_owner = 'someone-else', lease_token = 'token', \
         lease_expires_at = '9999-01-01 00:00:00.000000' WHERE task_id = $1",
    )
    .bind(&foreign)
    .execute(&busy.pool)
    .await
    .unwrap();
    let unclaimed = flow.unclaimed_pending().await;
    let cleared = flow.clear_queue().await;
    let left: Vec<String> = sqlx::query_scalar("SELECT task_id FROM transferpending")
        .fetch_all(&busy.pool)
        .await
        .unwrap();
    let (after, shown, queued) = (
        flow.unclaimed_pending().await,
        flow.jobs().total(),
        flow.queued_count(),
    );
    busy.gate.open.add_permits(1);
    let idle = wait_until_idle(flow).await;
    let files = library_files(&busy.root);
    let histories = count(&busy.pool, "SELECT count(*) FROM transferhistory").await;
    let stops = flow_stops(flow);
    let again = flow.clear_queue().await;
    // 同一文件重新整理，不受上次停止影响。
    let accepted = submit(flow, item(&busy.temp, "Movie.2026.1080p.mkv").await).await;
    let redone = idle && wait_until_idle(flow).await;
    flow.close().await;

    assert!(!waiting.is_empty());
    assert_eq!(unclaimed, 1);
    assert_eq!(
        cleared.unwrap(),
        ClearedQueue {
            cancelled: 2,
            stopping: 1
        }
    );
    assert_eq!(
        left.into_iter().collect::<std::collections::BTreeSet<_>>(),
        [review, foreign].into()
    );
    // 运行中的任务仍显示，直到它结束。
    assert_eq!((after, shown, queued), (0, 1, 1));
    assert!(idle, "运行中的任务没有结束");
    assert_eq!(files, Vec::<String>::new());
    assert_eq!(histories, 0);
    assert_eq!(stops, 0, "停止请求没有清掉");
    assert_eq!(again.unwrap(), ClearedQueue::default());
    assert!(accepted && redone);
    assert_eq!(
        library_files(&busy.root),
        vec!["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"]
    );
}

/// 残留的停止请求数。
fn flow_stops(flow: &TransferFlow) -> usize {
    flow.storage().stops().paths().len()
}

/// 删除单个任务：还在等待的真正撤下，不再执行，持久登记一并删除；正在执行的返回假，由调用方发停止请求。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_waiting_task_withdraws_it() {
    let busy = busy("t124_remove").await;
    let flow = &busy.flow;
    let other = flow
        .remove_from_queue(&item(&busy.temp, "Other.2025.1080p.mkv").await)
        .await;
    let left = count(&busy.pool, "SELECT count(*) FROM transferpending").await;
    let missing = flow
        .remove_from_queue(&item(&busy.temp, "Replay.2024.1080p.mkv").await)
        .await;
    busy.gate.open.add_permits(1);
    let settled = wait_until_settled(&busy.pool, 1).await;
    flow.close().await;
    assert!(other);
    assert!(!missing);
    assert_eq!(left, 1);
    settled.unwrap();
    assert_eq!(
        library_files(&busy.root),
        vec!["<root>/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"]
    );
}

/// 停止队列时正在逐个加入的大目录随即中止，已加入的也撤下。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_the_queue_interrupts_a_batch_being_added() {
    let temp = TempDir::new("mp-transfer-flow-batch-");
    let root = temp.root();
    build_sized_tree(&temp.0, &tree(), 1_767_225_600.0);
    std::fs::create_dir_all(temp.0.join("config")).unwrap();
    let (_db, pool) = fresh_db("t124_batch").await;
    let flow = flow(&pool, &root, &temp.0.join("config"), "owner-batch");
    let folder = local_storage()
        .get_item(&temp.0.join("downloads"))
        .await
        .unwrap()
        .unwrap();
    // 每加入一个文件前都会询问是否继续；第一个登记之后在另一个线程上停止队列。
    let (target, handle, database) = (
        flow.clone(),
        tokio::runtime::Handle::current(),
        pool.clone(),
    );
    let cleared = Arc::new(std::sync::Mutex::new(None));
    let slot = cleared.clone();
    let callback = move || {
        let (target, handle, database, slot) = (
            target.clone(),
            handle.clone(),
            database.clone(),
            slot.clone(),
        );
        std::thread::spawn(move || {
            handle.block_on(async {
                let queued = count(&database, "SELECT count(*) FROM transferpending").await;
                if queued > 0 && slot.lock().unwrap().is_none() {
                    let result = target.clear_queue().await.unwrap();
                    *slot.lock().unwrap() = Some(result);
                }
            });
        })
        .join()
        .unwrap();
        true
    };
    flow.start(1);
    let mut request = TransferRequest::new(folder);
    request.report_results = true;
    let result = flow.do_transfer(request, Some(Arc::new(callback))).await;
    let idle = wait_until_idle(&flow).await;
    flow.close().await;
    let result = result.unwrap();
    assert!(idle);
    assert!(cleared.lock().unwrap().is_some(), "没有停止过队列");
    assert!(!result.success, "{}", result.payload);
    assert!(
        result.payload.to_string().contains("已取消"),
        "{}",
        result.payload
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM transferpending").await,
        0
    );
    // 四个文件里最多第一个来得及整理。
    assert!(library_files(&root).len() <= 1);
}
