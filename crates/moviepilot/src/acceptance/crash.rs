//! 杀进程后的恢复：执行搜索的进程在提交下载前后被 `SIGKILL`，新进程在租约过期后接手并完成，同一资源只有一个下载任务。
//!
//! 正常停机则立即交还任务，不必等租约过期。
//!
//! 子进程是本测试二进制的 `crash_child`，由环境变量给出库名、替身端口与目录；替身留在父进程里。

use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Stdio};

use super::*;

const CHILD_ENV: &str = "MOVIEPILOT_ACCEPTANCE_CRASH_CHILD";
const SIGKILL: i32 = 9;
/// 子进程开始执行的时刻（距 [`start`] 的秒数），新订阅的编辑时间已过。
const CHILD_START: i64 = 61;

fn at(seconds: i64) -> Timestamp {
    start() + SignedDuration::from_secs(seconds)
}

/// 子进程入口；没有设置环境变量时直接返回。
#[test]
fn crash_child() {
    let Ok(spec) = std::env::var(CHILD_ENV) else {
        return;
    };
    let mut parts = spec.splitn(3, ':');
    let mut next = || parts.next().unwrap().to_owned();
    let (database, port, root) = (next(), next(), PathBuf::from(next()));
    accept(async move {
        let stand = Stand::remote(port.parse().unwrap(), root.join("library"));
        let options = crate::test_db::admin_options().database(&database);
        let app = App::start(options, &root, &stand, at(CHILD_START), Media::Library).await;
        for _ in 0..10 {
            app.run("subscribe_search_queue").await;
            app.advance(12);
        }
        // 父进程会在途中结束本进程
        std::process::exit(3);
    });
}

async fn killed_at(label: &str, path: &'static str) {
    let world = World::new(label).await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    app.subscribe(&token).await;
    app.stop().await;
    world.stand.publish(FIRST);

    let gate = world.stand.gate(path);
    let root = world.root.display();
    let spec = format!("{}:{}:{root}", world.db.name(), world.stand.port);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["acceptance::crash::crash_child", "--exact"])
        .env(CHILD_ENV, spec)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    gate.arrived().await;
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(SIGKILL));
    gate.open();
    let before = world.stand.added();

    // 租约未过期时不抢任务
    let app = world.boot(at(200)).await;
    assert_eq!(app.task().await.0, "running");
    app.run("subscribe_search_queue").await;
    assert_eq!(app.task().await.0, "running");
    assert_eq!(world.stand.added(), before);
    let sessions = app.count("searchsession").await;
    assert_eq!(sessions, 1, "检查点应保留");

    app.advance(901);
    app.search().await;
    let attempts = "SELECT attempt_count FROM subscriptionsearchtask";
    let attempts: i64 = app.text(attempts).await.unwrap().parse().unwrap();
    assert!(attempts > 1, "{attempts}");
    // 下载器已接受过的种子：再次请求时答复已存在，沿用原任务
    assert!(world.stand.added().iter().all(|name| name == FIRST));
    assert_eq!(world.stand.tasks(), 1, "同一资源只有一个下载任务");
    assert_eq!(app.subscription().await, Some(("R".to_owned(), 1)));
    assert_eq!(app.count("downloadhistory").await, 1);
    assert_eq!(app.count("searchsession").await, 0);
    app.stop().await;
}

/// 种子已请求、尚未交给下载器时被杀。
#[test]
fn killed_before_adding_the_download() {
    accept(killed_at("crash_before", "/download.php"));
}

/// 下载器已接受任务、回应尚未收到时被杀。
#[test]
fn killed_after_adding_the_download() {
    accept(killed_at("crash_after", "/api/v2/torrents/add"));
}

/// 站点还没有答复时停机：搜索立即结束并交还任务，检查点保留；下一个进程不必等租约过期就继续。
#[test]
fn a_stopping_process_returns_its_task() {
    accept(async {
        let world = World::new("crash_stop").await;
        let app = world.boot(start()).await;
        let token = app.admin().await;
        app.subscribe(&token).await;
        world.stand.publish(FIRST);
        let gate = world.stand.gate("/torrents.php");
        app.advance(CHILD_START);
        let stopping = async {
            gate.arrived().await;
            let begun = std::time::Instant::now();
            app.stop().await;
            assert!(
                begun.elapsed() < Duration::from_secs(10),
                "停机没有等站点答复"
            );
        };
        tokio::join!(
            app.scheduler.start("subscribe_search_queue", None),
            stopping
        );
        gate.open();
        let returned = "SELECT state = 'queued' AND lease_token IS NULL AND cancel_requested = 0 \
                        FROM subscriptionsearchtask";
        assert_eq!(app.text(returned).await.as_deref(), Some("true"));
        assert_eq!(world.stand.added(), Vec::<String>::new());

        let app = world.boot(at(CHILD_START + 1)).await;
        app.search().await;
        assert_eq!(world.stand.added(), [FIRST]);
        assert_eq!(app.subscription().await, Some(("R".to_owned(), 1)));
        app.stop().await;
    });
}
