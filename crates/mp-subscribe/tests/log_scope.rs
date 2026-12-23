//! 单个订阅的日志作用域：归集到自己的文件、互不混写、限流后汇总，以及重置只写订阅自己的日志。
//!
//! 重置部分需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mp_log::{DEFAULT_CONSOLE_FORMAT, DEFAULT_FILE_FORMAT, LogBuilder, LogConfig, LogHandle};
use mp_subscribe::scope::subscription_log_scope;
use mp_subscribe::{SubscriptionActor, SubscriptionService};
use support::TestDb;
use tracing_subscriber::layer::SubscriberExt as _;

/// 本产品的日志目标；测试程序自己的目标会被当作第三方日志。
const PRODUCT: &str = "mp_subscribe";

struct Logs {
    dir: PathBuf,
    handle: LogHandle,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Logs {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mp-subscribe-log-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (layer, handle) = LogBuilder::new().console(std::io::sink()).build();
        handle.configure(&LogConfig {
            debug: false,
            log_level: "INFO".into(),
            max_file_size_bytes: 5 * 1024 * 1024,
            backup_count: 3,
            console_format: DEFAULT_CONSOLE_FORMAT.into(),
            file_format: DEFAULT_FILE_FORMAT.into(),
            queue_size: 1000,
            log_path: dir.clone(),
        });
        // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        Self {
            dir,
            handle,
            _guard: guard,
        }
    }

    fn lines(&self, name: impl AsRef<Path>) -> Vec<String> {
        assert!(self.handle.flush(Duration::from_secs(5)));
        let text = std::fs::read_to_string(self.dir.join(name)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }
}

impl Drop for Logs {
    fn drop(&mut self) {
        self.handle.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 不同订阅交错执行、嵌套与出错都各写各的文件；主日志只收原等级以上且非专属的内容。
#[tokio::test]
async fn each_subscription_writes_its_own_file() {
    let logs = Logs::new("isolation");
    let one = |id: i64| {
        let run = format!("run-{id}");
        async move {
            subscription_log_scope(id, "manual", Some(&run), async {
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                    tracing::debug!(target: PRODUCT, "订阅 {id} 的诊断");
                }
                tracing::info!(target: PRODUCT, scope_only = true, "订阅 {id} 的专属说明");
                tracing::info!(target: PRODUCT, "订阅 {id} 的业务日志");
            })
            .await;
        }
    };
    tokio::join!(one(3), one(4), one(30));
    let failed: Result<(), &str> = subscription_log_scope(5, "rss", Some("outer"), async {
        subscription_log_scope(5, "inline", Some("ignored"), async {
            tracing::debug!(target: PRODUCT, "内层沿用外层轮次");
        })
        .await;
        subscription_log_scope(6, "manual", Some("inner"), async {
            tracing::debug!(target: PRODUCT, "另一个订阅");
        })
        .await;
        tracing::debug!(target: PRODUCT, "回到外层");
        Err("出错")
    })
    .await;
    assert!(failed.is_err());
    tracing::info!(target: PRODUCT, "作用域之外");
    for id in [3, 4, 30] {
        let lines = logs.lines(format!("subscriptions/{id}.log"));
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert!(
            lines
                .iter()
                .all(|line| line.contains(&format!("订阅 {id} 的"))
                    && line.contains(&format!("run-{id}"))),
            "{lines:?}"
        );
    }
    let outer = logs.lines("subscriptions/5.log");
    assert_eq!(outer.len(), 2, "{outer:?}");
    assert!(outer.iter().all(|line| line.contains("outer")));
    assert_eq!(logs.lines("subscriptions/6.log").len(), 1);
    let main = logs.lines("moviepilot.log");
    assert_eq!(main.len(), 4, "{main:?}");
    assert!(main.iter().all(|line| !line.contains("专属说明")));
}

/// 诊断明细有上限，被省略的条数在离开时汇总一次；错误始终保留。没有省略就没有汇总。
#[tokio::test]
async fn suppressed_details_are_summarized_on_exit() {
    let logs = Logs::new("suppressed");
    subscription_log_scope(1, "rss", None, async {
        subscription_log_scope(1, "inline", None, async {
            for _ in 0..10 {
                tracing::debug!(target: PRODUCT, "重复原因");
            }
            for index in 0..400 {
                tracing::debug!(target: PRODUCT, "资源 {index} 不满足规则");
            }
        })
        .await;
        tracing::error!(target: PRODUCT, "下载失败");
    })
    .await;
    let lines = logs.lines("subscriptions/1.log");
    assert_eq!(lines.len(), 302);
    assert!(lines[300].ends_with("下载失败"));
    assert!(lines[301].ends_with("本轮合并或省略重复诊断详情 110 条"));
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.ends_with("重复原因"))
            .count(),
        3
    );
    let quiet = async { tracing::debug!(target: PRODUCT, "一条") };
    subscription_log_scope(2, "rss", None, quiet).await;
    assert_eq!(logs.lines("subscriptions/2.log").len(), 1);
}

/// 重置成功只写进该订阅的日志；无权与不存在时不写。
#[tokio::test]
async fn reset_is_logged_for_the_subscription_only() {
    let logs = Logs::new("reset");
    let db = TestDb::create("log_scope_reset").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO subscribe (name, type, state, username) VALUES ('示例剧', '电视剧', 'R', 'alice')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let service = SubscriptionService::new(
        pool,
        Arc::new(mp_runtime::clock::SystemClock),
        Arc::new(|_, _| Ok(())),
        Arc::new(|| None),
    );
    let actor = |name: &str| SubscriptionActor {
        name: name.to_owned(),
        is_superuser: false,
    };
    assert!(service.reset(1, &actor("bob")).await.unwrap().is_none());
    assert!(service.reset(9, &actor("bob")).await.unwrap().is_none());
    assert!(!logs.dir.join("subscriptions/9.log").exists());
    assert!(logs.lines("subscriptions/1.log").is_empty());
    assert!(service.reset(1, &actor("alice")).await.unwrap().is_some());
    let lines = logs.lines("subscriptions/1.log");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].ends_with("订阅进度已重置，下次搜索将重新检查缺失内容"));
    assert!(
        logs.lines("moviepilot.log")
            .iter()
            .all(|line| !line.contains("重置"))
    );
}
