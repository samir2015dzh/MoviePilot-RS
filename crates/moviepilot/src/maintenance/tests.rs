//! 任务的默认开关、时间与热重载，以及在一次性库上经定时服务执行备份与清理。

use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

use mp_api::Health;
use mp_config::{Environment, SettingValues, Settings};
use mp_runtime::clock::SystemClock;
use mp_runtime::event::{EventBus, EventType};
use mp_runtime::progress::ProgressStore;
use serde_json::json;
use sqlx::PgPool;

use super::*;
use crate::test_db::{TestDb, admin_options};

fn settings(change: impl FnOnce(&mut SettingValues)) -> Settings {
    // 指向不存在的目录，不读取本机配置。
    let env = Environment::new([(
        "CONFIG_DIR".to_owned(),
        "/nonexistent/moviepilot-test".to_owned(),
    )]);
    let mut values = SettingValues::defaults(&env);
    values.config_dir = Some("/nonexistent/moviepilot-test".to_owned());
    change(&mut values);
    Settings::from_values(env, values)
}

struct Harness {
    auth: Arc<AuthService>,
    state: AppState,
    jobs: MaintenanceJobs,
    scheduler: Scheduler,
}

impl Harness {
    async fn new(pool: PgPool, settings: Settings) -> Self {
        let config = SchedulerConfig::from_settings(&settings);
        let auth = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::new());
        let jobs = MaintenanceJobs::new(state.clone(), Arc::clone(&auth));
        jobs.register(&scheduler);
        scheduler.init().await.unwrap();
        Self {
            auth,
            state,
            jobs,
            scheduler,
        }
    }

    fn set(&self, change: impl FnOnce(&mut SettingValues)) {
        let mut current = self.auth.settings_handle().write().unwrap();
        let mut values = current.values().clone();
        change(&mut values);
        *current = Settings::from_values(current.environment().clone(), values);
    }

    /// 列表里的任务名，按名称排序（没有计划的只有手动任务会列出）。
    fn planned(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .scheduler
            .list()
            .into_iter()
            .filter_map(|job| job.name)
            .collect();
        names.sort();
        names
    }

    /// 手动启动一次，返回状态与错误。
    async fn start(&self, id: &str) -> (Option<String>, Option<String>) {
        if !self.scheduler.start(id, None).await {
            return (None, None);
        }
        let progress = self.scheduler.get_progress(id).unwrap();
        (progress.status, progress.error)
    }
}

fn lazy_pool() -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy("postgresql://nobody@127.0.0.1:1/none")
        .unwrap()
}

/// 任务的下一次执行时刻（时区内）。
fn fires(harness: &Harness, id: &str) -> Vec<(i8, i8)> {
    let config = harness.scheduler.config();
    let entry = harness
        .jobs
        .entries(&config)
        .into_iter()
        .find(|entry| entry.spec.job_id == id);
    let Some(Some(JobSchedule::Cron(trigger))) = entry.map(|entry| entry.schedule) else {
        return Vec::new();
    };
    let mut previous = None;
    let mut now = Timestamp::now();
    (0..3)
        .map(|_| {
            let next = trigger.next_fire_time(previous, now).unwrap();
            previous = Some(next);
            now = next;
            let local = next.to_zoned_datetime(config.timezone.clone());
            (local.hour(), local.minute())
        })
        .collect()
}

/// 默认：三个任务都没有计划，备份任务不登记，缓存清理作为手动任务列出。
#[tokio::test(flavor = "multi_thread")]
async fn plans_are_off_by_default_and_follow_configuration() {
    let harness = Harness::new(lazy_pool(), settings(|_| {})).await;
    assert_eq!(harness.planned(), ["缓存清理"]);
    assert!(!harness.scheduler.start("database_backup", None).await);
    assert!(fires(&harness, "data_cleanup").is_empty());

    // 与 CookieCloud 任务共用的热重载入口。
    let bus = EventBus::new();
    bus.start();
    crate::cookiecloud::CookieCloudJob::new(
        harness.state.clone(),
        Arc::clone(&harness.auth),
        bus.clone(),
    )
    .register(&harness.scheduler);
    let changed = async |keys: serde_json::Value, expected: &[&str]| {
        bus.post(EventType::ConfigChanged, Some(json!({"key": keys})), None);
        for _ in 0..400 {
            if harness.planned() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("计划没有更新：{:?}，应为 {expected:?}", harness.planned());
    };
    harness.set(|values| values.db_backup_enable = true);
    changed(json!("DB_BACKUP_ENABLE"), &["数据库备份", "缓存清理"]).await;
    assert_eq!(fires(&harness, "database_backup"), [(3, 0); 3]);
    harness.set(|values| values.data_cleanup_enable = true);
    changed(
        json!(["DATA_CLEANUP_ENABLE"]),
        &["数据库备份", "数据表清理", "缓存清理"],
    )
    .await;
    assert_eq!(fires(&harness, "data_cleanup"), [(3, 30); 3]);
    harness.set(|values| values.db_backup_cron = "15 4 * * *".to_owned());
    assert_eq!(fires(&harness, "database_backup"), [(4, 15); 3]);
    // 周期留空或写错：只缺备份任务。
    for cron in ["  ", "not a cron", "0 3 * *"] {
        harness.set(|values| cron.clone_into(&mut values.db_backup_cron));
        changed(json!("DB_BACKUP_CRON"), &["数据表清理", "缓存清理"]).await;
        harness.set(|values| values.db_backup_cron = "0 3 * * *".to_owned());
        changed(
            json!("DB_BACKUP_CRON"),
            &["数据库备份", "数据表清理", "缓存清理"],
        )
        .await;
    }
    harness.set(|values| {
        values.db_backup_enable = false;
        values.data_cleanup_enable = false;
    });
    changed(
        json!(["DB_BACKUP_ENABLE", "DATA_CLEANUP_ENABLE"]),
        &["缓存清理"],
    )
    .await;
    bus.stop().await;
    harness.scheduler.stop().await;
}

struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 经定时服务执行：备份产出一个可用文件，清理按保留天数删除，停机后两者都不再开始。
#[tokio::test(flavor = "multi_thread")]
async fn jobs_back_up_and_clean_the_database() {
    let sandbox = Sandbox(std::env::temp_dir().join(format!("mp94-jobs-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&sandbox.0);
    let db = TestDb::create("dbjobs").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    for (title, days) in [("old", 91_i32), ("edge", 89), ("new", 0)] {
        sqlx::query(
            "INSERT INTO message (title, action, reg_time) \
             VALUES ($1, 1, to_char(now() - make_interval(days => $2), 'YYYY-MM-DD HH24:MI:SS'))",
        )
        .bind(title)
        .bind(days)
        .execute(&pool)
        .await
        .unwrap();
    }
    let options = admin_options();
    let settings = settings(|values| {
        options
            .get_host()
            .clone_into(&mut values.db_postgresql_host);
        if let Some(socket) = options.get_socket() {
            values.db_postgresql_host = socket.display().to_string();
        }
        values.db_postgresql_port = options.get_port().to_string();
        options
            .get_username()
            .clone_into(&mut values.db_postgresql_username);
        db.name().clone_into(&mut values.db_postgresql_database);
        values.db_backup_enable = true;
        values.db_backup_path = Some(sandbox.0.display().to_string());
    });
    let harness = Harness::new(pool.clone(), settings).await;
    let success = (Some("success".to_owned()), None);
    assert_eq!(harness.start("database_backup").await, success);
    let database = harness.state.database(&harness.auth);
    let backup = database.backup.latest_valid().await.unwrap().unwrap();
    assert_eq!(std::fs::read_dir(&sandbox.0).unwrap().count(), 1);

    // 总开关关闭时手动启动也不删数据。
    let titles = || async {
        sqlx::query_scalar::<_, String>("SELECT title FROM message ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    assert_eq!(harness.start("data_cleanup").await, success);
    assert_eq!(titles().await, ["old", "edge", "new"]);
    harness.set(|values| values.data_cleanup_enable = true);
    assert_eq!(harness.start("data_cleanup").await, success);
    assert_eq!(titles().await, ["edge", "new"]);

    database.stop();
    for id in ["database_backup", "data_cleanup"] {
        let (status, error) = harness.start(id).await;
        assert_eq!(status.as_deref(), Some("failed"), "{id}: {error:?}");
    }
    tokio::time::timeout(Duration::from_secs(30), database.idle())
        .await
        .unwrap();
    let entries: Vec<_> = std::fs::read_dir(&sandbox.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, [backup.artifact.name.as_str()]);
    harness.scheduler.stop().await;
    pool.close().await;
}

#[tokio::test]
async fn expired_temp_files_are_removed_but_logins_and_packages_stay() {
    let root = std::env::temp_dir().join(format!("mp-clear-temp-{}", std::process::id()));
    let create = |name: &str, days: u64| {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let age = std::time::Duration::from_secs(days * 86_400 + 60);
        std::fs::File::create(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    };
    create("torrents/old", 4);
    create("torrents/recent", 3);
    create("copy/DEFAULT/old", 30);
    create("DEFAULT/login", 30);
    create("site-resource-update/state.json", 30);
    super::clear_temp(root.clone(), 3).await;
    let left = |name: &str| root.join(name).exists();
    let kept = [
        left("torrents/old"),
        left("torrents/recent"),
        left("copy"),
        left("DEFAULT/login"),
        left("site-resource-update/state.json"),
    ];
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(kept, [false, true, false, true, true]);
}
