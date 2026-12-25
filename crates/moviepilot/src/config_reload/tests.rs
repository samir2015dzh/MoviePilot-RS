use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{PoisonError, RwLock};
use std::time::Duration;

use mp_config::{Environment, PyValue, Settings};
use mp_library::MediaServerRuntime;
use mp_runtime::clock::SystemClock;
use serde_json::json;

use super::*;
use crate::platform::Platform;
use crate::test_db::TestDb;

/// 自建的临时配置目录（删除时清理），不读取本机配置。
pub(crate) struct TempConfig(PathBuf);

impl TempConfig {
    pub(crate) fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mp85-reload-{}-{n}", std::process::id()));
        for dir in ["config", "secrets"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self(root)
    }

    pub(crate) fn environment(&self) -> Environment {
        let path = |name: &str| self.0.join(name).display().to_string();
        Environment::new([
            ("CONFIG_DIR".to_owned(), path("config")),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), path("secrets")),
            ("HOME".to_owned(), self.0.display().to_string()),
        ])
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 临时库上的认证服务与接口状态。
pub(crate) async fn open(label: &str, config: &TempConfig) -> (TestDb, AppState, Arc<AuthService>) {
    let db = TestDb::create(label).await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let settings = Settings::load_with(config.environment(), Vec::new()).unwrap();
    let auth = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
    let state = AppState::new(Arc::new(mp_api::Health::default()), "/api/v1");
    state.set_auth(Arc::clone(&auth));
    (db, state, auth)
}

pub(crate) async fn save(auth: &AuthService, key: &str, value: &Value) {
    sqlx::query(
        "INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json)) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .bind(value.to_string())
    .execute(auth.pool())
    .await
    .unwrap();
}

/// 拒绝一切请求的假下载器：只数连接。
async fn counting_server() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&count);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, count)
}

struct Fixture {
    state: AppState,
    auth: Arc<AuthService>,
    chain: ChainHandle,
    downloader: DownloaderRuntime,
    mediaserver: MediaServerRuntime,
    bus: EventBus,
    _db: TestDb,
    _config: TempConfig,
}

impl Fixture {
    /// 与启动流程相同的装配顺序，只登记这里的处理器。
    async fn new(label: &str) -> Self {
        let config = TempConfig::new();
        let (db, state, auth) = open(label, &config).await;
        let settings = auth.settings().clone();
        let options = mp_api::recognize::load_parse_options(auth.pool(), &settings)
            .await
            .unwrap();
        let chain = ChainHandle::from(mp_recognize::RecognitionChain::from_settings(
            &settings,
            mp_api::catalog::app_version(),
            Arc::clone(&options),
        ));
        state.set_recognizer(Arc::new(mp_api::recognize::ChainRecognizer::new(
            chain.clone(),
        )));
        let downloader = DownloaderRuntime::assemble(
            json!([]),
            Arc::new(String::new),
            options,
            mp_downloader::qbittorrent::ClientDeps::default(),
        )
        .await;
        state.set_downloader(downloader.clone());
        let bus = EventBus::new();
        bus.start();
        state.set_event_bus(bus.clone());
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        crate::messages::assemble(&state, &auth, &bus, &clock)
            .await
            .unwrap();
        crate::assemble_submitter(&state, &auth, &bus, &clock)
            .await
            .unwrap();
        let mediaserver = MediaServerRuntime::assemble(
            json!([]),
            Arc::new(|| None),
            mp_mediaserver::emby::ClientDeps::default(),
        )
        .await;
        ConfigReload {
            state: state.clone(),
            auth: Arc::clone(&auth),
            bus: bus.clone(),
            clock,
            chain: chain.clone(),
            downloader: downloader.clone(),
            mediaserver: MediaServerJob::new(mediaserver.clone(), Arc::clone(&auth)),
        }
        .register(RetryIntervals {
            first: Duration::from_millis(50),
            max: Duration::from_millis(200),
        });
        Self {
            state,
            auth,
            chain,
            downloader,
            mediaserver,
            bus,
            _db: db,
            _config: config,
        }
    }

    async fn publish(&self, key: &str, value: Value) {
        self.state
            .publish_config_changed([key], value)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
    }

    /// 重新保存了相同的配置。
    async fn recover(&self, key: &str) {
        self.bus
            .send_event_strict_skip_missing(
                EventType::ConfigChanged,
                Some(json!({"key": [key], "value": null, "change_type": "recover"})),
                None,
                Some(MODULE_CONFIG_HANDLER_ID),
            )
            .await
            .unwrap();
    }

    fn set(&self, key: &str, value: &PyValue) {
        let handle = Arc::clone(self.auth.settings_handle());
        let result = handle
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .update_setting(key, value);
        assert_eq!(result.success, Some(true), "{}", result.message);
    }

    fn cache(&self) -> Arc<mp_recognize::TmdbCache> {
        Arc::clone(self.chain.current().tmdb().unwrap().cache())
    }
}

/// 监听的键都是真实存在的配置项，拼错会让热重载悄悄失效。
#[test]
fn watched_keys_exist() {
    let system: Vec<&str> = mp_api::catalog::system_config_keys()
        .iter()
        .filter_map(|item| item[1].as_str())
        .collect();
    for key in RECOGNITION_KEYS
        .iter()
        .chain(LOG_KEYS)
        .chain(&[
            DOWNLOADERS_KEY,
            MEDIASERVERS_KEY,
            RULE_GROUPS_KEY,
            NOTIFICATIONS_KEY,
            SEND_TIME_KEY,
        ])
        .chain(CLIENT_SETTINGS)
    {
        assert!(
            mp_config::field(key).is_some() || system.contains(key),
            "{key}"
        );
    }
}

/// 识别词保存后，识别、下载提交与通用接口都立即按新词识别；TMDB 识别缓存沿用。
#[tokio::test(flavor = "multi_thread")]
async fn identifiers_apply_to_every_recognition_consumer() {
    let fixture = Fixture::new("reload_words").await;
    let title = "Foo.Show.S01E02.1080p.WEB-DL.mkv";
    let name = |options: &mp_meta::ParseOptions| {
        mp_meta::parse_metainfo(title, None, None, options)
            .name()
            .clone()
    };
    let submit = async || {
        let submitter = fixture
            .state
            .download_submitter(&fixture.auth)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        name(&submitter.settings().parse_options)
    };
    let cache = fixture.cache();
    let subscription = fixture.state.chain_media(fixture.chain.clone());
    let old_chain = fixture.chain.current();
    assert_eq!(submit().await, "Foo Show");
    assert_eq!(name(&subscription.parse_options()), "Foo Show");

    save(&fixture.auth, "CustomIdentifiers", &json!(["Foo => Bar"])).await;
    // 与识别无关的键不重建。
    fixture.publish("UserSiteAuthParams", Value::Null).await;
    assert!(Arc::ptr_eq(&old_chain, &fixture.chain.current()));
    fixture.publish("CustomIdentifiers", Value::Null).await;

    assert_eq!(name(fixture.chain.current().parse_options()), "Bar Show");
    assert_eq!(
        name(&fixture.state.recognizer(&fixture.auth).parse_options()),
        "Bar Show"
    );
    assert_eq!(submit().await, "Bar Show");
    assert_eq!(name(&subscription.parse_options()), "Bar Show");
    // 已经取走的旧链不受影响。
    assert_eq!(name(old_chain.parse_options()), "Foo Show");
    assert!(Arc::ptr_eq(&cache, &fixture.cache()), "识别缓存应沿用");

    fixture.set("TMDB_LOCALE", &PyValue::str("en"));
    fixture.publish("TMDB_LOCALE", Value::Null).await;
    assert!(!Arc::ptr_eq(&cache, &fixture.cache()));
    assert_eq!(fixture.cache().config().locale, "en");
    fixture.bus.stop().await;
}

/// 下载器配置保存后重建实例；重新保存相同的配置时，只有存在初始化失败的实例才重建。
#[tokio::test(flavor = "multi_thread")]
async fn downloader_reloads_and_recovers() {
    let fixture = Fixture::new("reload_downloader").await;
    let (port, hits) = counting_server().await;
    fixture.recover(DOWNLOADERS_KEY).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let configs = json!([{"name": "qb", "type": "qbittorrent", "enabled": true, "default": true,
                          "config": {"host": format!("http://127.0.0.1:{port}"), "username": "u",
                                     "password": "p"}}]);
    save(&fixture.auth, DOWNLOADERS_KEY, &configs).await;
    fixture.publish(DOWNLOADERS_KEY, configs.clone()).await;
    assert_eq!(
        fixture.downloader.downloader_kind("qb").as_deref(),
        Some("qbittorrent")
    );
    let first = hits.load(Ordering::SeqCst);
    assert!(first > 0, "应尝试登录新配置的下载器");

    // 登录失败不算初始化失败（与 Python 相同），由巡检重连；重新保存相同的配置不动它。
    assert!(!fixture.downloader.has_init_errors());
    fixture.recover(DOWNLOADERS_KEY).await;
    assert_eq!(hits.load(Ordering::SeqCst), first);

    // 有实例的配置无效时，重新保存相同的配置会重建。
    let mut broken = configs;
    broken
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "坏", "type": "qbittorrent", "enabled": true, "config": {"host": 7}}));
    save(&fixture.auth, DOWNLOADERS_KEY, &broken).await;
    fixture.publish(DOWNLOADERS_KEY, broken).await;
    assert!(fixture.downloader.has_init_errors());
    let second = hits.load(Ordering::SeqCst);
    fixture.recover(DOWNLOADERS_KEY).await;
    assert!(hits.load(Ordering::SeqCst) > second, "失败的模块应重试");

    save(&fixture.auth, DOWNLOADERS_KEY, &json!([])).await;
    fixture.publish(DOWNLOADERS_KEY, json!([])).await;
    assert_eq!(fixture.downloader.downloader_kind("qb"), None);
    let last = hits.load(Ordering::SeqCst);
    fixture.recover(DOWNLOADERS_KEY).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(hits.load(Ordering::SeqCst), last);
    fixture.bus.stop().await;
}

/// 媒体服务器存在初始化失败的实例时，重新保存相同的配置会重建；其他键不影响它。
#[tokio::test(flavor = "multi_thread")]
async fn media_servers_recover_from_failed_initialization() {
    let fixture = Fixture::new("reload_mediaserver").await;
    fixture
        .mediaserver
        .reload(json!([{"name": "坏", "type": "emby", "enabled": true, "config": null}]))
        .await;
    let errors = || fixture.mediaserver.module().get_init_errors().len();
    assert_eq!(errors(), 1);
    save(&fixture.auth, MEDIASERVERS_KEY, &json!([])).await;
    fixture.recover(DOWNLOADERS_KEY).await;
    assert_eq!(errors(), 1);
    fixture.recover(MEDIASERVERS_KEY).await;
    assert_eq!(errors(), 0);
    fixture.bus.stop().await;
}

/// 通知渠道、代理与访问域名、发送时段保存后立即生效；初始化失败的渠道在重新保存相同配置时重试。
#[tokio::test(flavor = "multi_thread")]
async fn notification_channels_and_schedule_reload() {
    let fixture = Fixture::new("reload_message").await;
    let messages = fixture.state.messenger().unwrap().service().clone();
    let names = || -> Vec<String> {
        let channels = messages.channels();
        channels.iter().map(|item| item.name().to_owned()).collect()
    };
    let bot = |name: &str, config: Value| json!({"id": name, "name": name, "type": "wechatclawbot", "enabled": true, "switchs": [], "config": config});
    assert_eq!(names(), [""; 0]);
    save(
        &fixture.auth,
        NOTIFICATIONS_KEY,
        &json!([bot("甲", json!({}))]),
    )
    .await;
    fixture.publish(SEND_TIME_KEY, Value::Null).await;
    assert_eq!(names(), [""; 0], "其他键不重建渠道");
    fixture.publish(NOTIFICATIONS_KEY, Value::Null).await;
    assert_eq!(names(), ["甲"]);

    assert_eq!(messages.client_deps().env.app_domain, None);
    fixture.set("APP_DOMAIN", &PyValue::str("mp.example.invalid"));
    fixture.publish("APP_DOMAIN", Value::Null).await;
    let domain = messages.client_deps().env.app_domain;
    assert!(domain.is_some_and(|domain| domain.contains("mp.example.invalid")));

    // 没有失败的渠道时，重新保存相同的配置不重建。
    save(
        &fixture.auth,
        NOTIFICATIONS_KEY,
        &json!([bot("乙", json!({}))]),
    )
    .await;
    fixture.recover(NOTIFICATIONS_KEY).await;
    assert_eq!(names(), ["甲"]);
    save(
        &fixture.auth,
        NOTIFICATIONS_KEY,
        &json!([bot("乙", Value::Null)]),
    )
    .await;
    fixture.publish(NOTIFICATIONS_KEY, Value::Null).await;
    assert!(messages.has_init_errors());
    save(
        &fixture.auth,
        NOTIFICATIONS_KEY,
        &json!([bot("乙", json!({}))]),
    )
    .await;
    fixture.recover(NOTIFICATIONS_KEY).await;
    assert_eq!(names(), ["乙"]);
    assert!(!messages.has_init_errors());

    // 时段只含 12 小时之后的一分钟，当前一定在时段外。
    let later = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(12))
        .to_zoned_datetime(jiff::tz::TimeZone::system());
    let time = later.strftime("%H:%M").to_string();
    save(
        &fixture.auth,
        SEND_TIME_KEY,
        &json!([{"start": time, "end": time}]),
    )
    .await;
    fixture.publish(SEND_TIME_KEY, Value::Null).await;
    let messenger = fixture.state.messenger().unwrap();
    messenger
        .post_manual("排队".into(), "正文".into(), None)
        .await;
    assert_eq!(messages.queue().held(), 1);
    assert!(messages.stop().await);
    fixture.bus.stop().await;
}

/// 渠道配置保存后，接收消息的渠道与命令菜单随之更新：新渠道立即可用，删除的渠道不再拉取（#88）。
#[tokio::test(flavor = "multi_thread")]
async fn incoming_channels_follow_the_configuration() {
    let fixture = Fixture::new("reload_receiver").await;
    let platform = Platform::start().await;
    let interaction = mp_api::interaction::compose(
        &fixture.state,
        &fixture.auth,
        fixture.bus.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let messages = fixture.state.messages().unwrap().clone();
    interaction.reload(&messages).await;
    let message = |id: i64| {
        json!({"update_id": id, "message": {
            "message_id": id, "text": "/version", "from": {"id": 7}, "chat": {"id": 7, "type": "private"},
        }})
    };
    platform.push_update(message(1));
    let channels = json!([platform.telegram("chat-admin")]);
    save(&fixture.auth, NOTIFICATIONS_KEY, &channels).await;
    fixture.publish(NOTIFICATIONS_KEY, Value::Null).await;
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while platform.pending_updates() > 0 {
        assert!(std::time::Instant::now() < until, "新渠道没有接收消息");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    interaction.receiver.in_flight().settle().await;
    interaction.running.settle().await;
    assert!(messages.settle(Duration::from_secs(20)).await);
    assert_eq!(platform.take_targets(), [("telegram", "7".to_owned())]);
    let calls = platform.take_calls();
    assert!(
        calls.iter().any(|(name, _)| name == "setMyCommands"),
        "{calls:?}"
    );

    save(&fixture.auth, NOTIFICATIONS_KEY, &json!([])).await;
    fixture.publish(NOTIFICATIONS_KEY, Value::Null).await;
    platform.push_update(message(2));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(platform.pending_updates(), 1);
    interaction.receiver.stop().await;
    assert!(interaction.drain(Duration::from_secs(20)).await);
    fixture.bus.stop().await;
}

/// 保存时连不上的渠道由后台任务自行接上，不用重新保存；菜单等依赖渠道的部分随之更新。
#[tokio::test(flavor = "multi_thread")]
async fn unreachable_channels_reconnect_in_the_background() {
    let fixture = Fixture::new("reload_retry").await;
    let platform = Platform::start().await;
    platform.fail("gettoken", usize::MAX);
    save(
        &fixture.auth,
        NOTIFICATIONS_KEY,
        &json!([platform.wechat()]),
    )
    .await;
    fixture.publish(NOTIFICATIONS_KEY, Value::Null).await;
    let messages = fixture.state.messages().unwrap().clone();
    assert!(messages.has_init_errors());
    platform.fail("gettoken", 0);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while messages.has_init_errors() {
        assert!(std::time::Instant::now() < until, "渠道没有自行恢复");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let channels = messages.channels();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].name(), "企微");
    fixture.bus.stop().await;
}

/// 规则组定义变更事件清理订阅里已不存在的名称。
#[tokio::test(flavor = "multi_thread")]
async fn removed_rule_groups_leave_subscriptions() {
    let fixture = Fixture::new("reload_groups").await;
    let groups = json!([{"name": "留", "rule_string": "4K"}]);
    save(&fixture.auth, RULE_GROUPS_KEY, &groups).await;
    sqlx::query(
        "INSERT INTO subscribe (name, type, state, filter_groups) \
         VALUES ('剧', '电视剧', 'R', CAST('[\"留\", \"删\"]' AS json))",
    )
    .execute(fixture.auth.pool())
    .await
    .unwrap();
    fixture.publish(RULE_GROUPS_KEY, groups).await;
    let left: String = sqlx::query_scalar("SELECT filter_groups::text FROM subscribe")
        .fetch_one(fixture.auth.pool())
        .await
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&left).unwrap(), json!(["留"]));
    fixture.bus.stop().await;
}

/// 分类补充总是用当前识别链的 TMDB 客户端；识别链装配前没有结果。
#[test]
fn enrichment_follows_the_current_chain() {
    let config = TempConfig::new();
    let settings = Settings::load_with(config.environment(), Vec::new()).unwrap();
    let options = Arc::new(mp_meta::ParseOptions::default());
    let chain = mp_recognize::RecognitionChain::from_settings(&settings, "v1", options);
    let cell = Arc::new(OnceLock::new());
    let live = LiveTmdbEnrichment::new(Arc::clone(&cell));
    assert!(live.provider().is_none());
    let _ = cell.set(ChainHandle::from(chain));
    let provider = live.provider().unwrap();
    assert_eq!(live.provider_id(), provider.provider_id());
    assert_eq!(live.provider_name(), provider.provider_name());
    assert_eq!(live.media_sources(), provider.media_sources());
}
