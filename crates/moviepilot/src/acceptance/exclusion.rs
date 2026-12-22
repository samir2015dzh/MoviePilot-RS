//! 同一订阅的刷新匹配与搜索互斥，以及获取种子期间订阅或任务发生变化时不添加下载。
//!
//! 两边都从各自的入口启动（刷新任务、搜索接口与队列任务），一边停在获取种子的请求上，另一边照常执行。

use mp_subscribe_queue::SearchQueue;

use super::*;

/// 新增订阅并转为订阅中，取消新增时安排的搜索；站点有第一集。
async fn subscribed(app: &App, world: &World) -> (String, i64) {
    let token = app.admin().await;
    let id = app.subscribe(&token).await;
    cancel(app, &token).await;
    let path = format!("/subscribe/status/{id}?state=R");
    app.http("PUT", &path, &token, "").await;
    world.stand.publish(FIRST);
    (token, id)
}

/// 取消最近一批搜索。
async fn cancel(app: &App, token: &str) {
    let batch = "SELECT batch_id FROM subscriptionsearchbatch ORDER BY id DESC LIMIT 1";
    let batch = app.text(batch).await.unwrap();
    let path = format!("/subscribe/execution/batches/{batch}/cancel");
    let reply = app.http("PUT", &path, token, "").await;
    assert_eq!(reply["success"], true, "{reply}");
}

async fn request(app: &App, token: &str, id: i64) {
    let path = format!("/subscribe/search/{id}");
    let reply = app.http("POST", &path, token, "").await;
    assert_eq!(reply["success"], true, "{reply}");
}

/// 站点列表页的访问次数。
fn listed(visits: &[String]) -> usize {
    visits
        .iter()
        .filter(|visit| visit.starts_with("/torrents.php"))
        .count()
}

/// 匹配正在取种子时手动搜索同一订阅：搜索等待，不访问站点；匹配结束后继续，不重复添加。
#[test]
fn a_running_match_keeps_the_search_waiting() {
    accept(async {
        let world = World::new("exclusion_match").await;
        let app = world.boot(start()).await;
        let (token, id) = subscribed(&app, &world).await;
        let gate = world.stand.gate("/download.php");
        let search = async {
            gate.arrived().await;
            world.stand.visits();
            request(&app, &token, id).await;
            app.run("subscribe_search_queue").await;
            let waiting = ("queued".to_owned(), "waiting_subscription".to_owned());
            assert_eq!(app.task().await, waiting);
            // 到了重试时间仍要等
            app.advance(6);
            app.run("subscribe_search_queue").await;
            assert_eq!(app.task().await, waiting);
            assert_eq!(world.stand.visits(), Vec::<String>::new());
            assert_eq!(world.stand.added(), Vec::<String>::new());
            gate.open();
        };
        tokio::join!(app.run("subscribe_refresh"), search);
        assert_eq!(world.stand.added(), [FIRST]);
        assert_eq!(app.subscription().await, Some(("R".to_owned(), 1)));
        app.search().await;
        assert!(listed(&world.stand.visits()) > 0, "匹配结束后搜索继续");
        assert_eq!(world.stand.added(), [FIRST]);
        app.stop().await;
    });
}

/// 搜索正在取种子时刷新匹配同一订阅：匹配跳过它，留到下一轮；不重复添加。
#[test]
fn a_running_search_is_skipped_by_the_match() {
    accept(async {
        let world = World::new("exclusion_search").await;
        let app = world.boot(start()).await;
        let (token, id) = subscribed(&app, &world).await;
        let gate = world.stand.gate("/download.php");
        let refresh = async {
            gate.arrived().await;
            assert_eq!(app.task().await.0, "running");
            world.stand.visits();
            app.run("subscribe_refresh").await;
            // 站点照常刷新，匹配没有去取种子，也没有留下处理记录
            let visits = world.stand.visits();
            assert!(!visits.is_empty());
            assert_eq!(visits.len(), listed(&visits), "{visits:?}");
            let matched = "SELECT count(*) FROM subscribeactivity WHERE kind = 'refresh'";
            assert_eq!(app.text(matched).await.unwrap(), "0");
            assert_eq!(world.stand.added(), Vec::<String>::new());
            assert_eq!(app.task().await.0, "running");
            gate.open();
        };
        let search = async {
            request(&app, &token, id).await;
            app.search().await;
        };
        tokio::join!(search, refresh);
        assert_eq!(world.stand.added(), [FIRST]);
        app.run("subscribe_refresh").await;
        assert_eq!(world.stand.added(), [FIRST]);
        assert_eq!(app.subscription().await, Some(("R".to_owned(), 1)));
        app.stop().await;
    });
}

/// 获取种子期间发生的变化。
#[derive(Debug, Clone, Copy)]
enum Change {
    Delete,
    Pause,
    Cancel,
    /// 改了筛选条件
    Edit,
    /// 租约过期，任务由另一个执行者认领
    TakenOver,
}

async fn change(app: &App, token: &str, id: i64, change: Change) {
    match change {
        Change::Delete => {
            let path = format!("/subscribe/{id}");
            app.http("DELETE", &path, token, "").await;
        }
        Change::Pause => {
            let path = format!("/subscribe/status/{id}?state=S");
            app.http("PUT", &path, token, "").await;
        }
        Change::Cancel => cancel(app, token).await,
        Change::Edit => {
            sqlx::query("UPDATE subscribe SET include = '2160p'")
                .execute(&app.pool)
                .await
                .unwrap();
        }
        Change::TakenOver => {
            app.advance(901);
            let queue = SearchQueue::new(app.pool.clone(), app.clock.clone());
            let claimed = queue.claim_next("另一个进程", 900).await.unwrap();
            assert!(claimed.unwrap().attempt_count > 1);
        }
    }
}

/// 种子已经取到、尚未交给下载器时订阅被删除、暂停、修改，搜索被取消，或任务被别处接手：都不添加下载。
#[test]
fn changes_while_fetching_the_torrent_prevent_the_download() {
    accept(async {
        for (what, manual) in [
            (Change::Delete, true),
            (Change::Cancel, true),
            (Change::Edit, true),
            (Change::TakenOver, true),
            (Change::Pause, false),
        ] {
            let world = World::new("exclusion_change").await;
            let app = world.boot(start()).await;
            let (token, id) = subscribed(&app, &world).await;
            let gate = world.stand.gate("/download.php");
            let search = async {
                if manual {
                    request(&app, &token, id).await;
                } else {
                    // 到了检查周期；整批随机推迟不超过一分钟
                    app.advance(25 * 3600);
                    app.run("subscribe_search").await;
                    app.advance(61);
                }
                app.run("subscribe_search_queue").await;
                for _ in 0..5 {
                    app.advance(12);
                    app.run("subscribe_search_queue").await;
                }
            };
            let changed = async {
                gate.arrived().await;
                change(&app, &token, id, what).await;
                gate.open();
            };
            tokio::join!(search, changed);
            assert_eq!(world.stand.added(), Vec::<String>::new(), "{what:?}");
            assert_eq!(app.count("downloadpending").await, 0, "{what:?}");
            assert_eq!(app.count("downloadhistory").await, 0, "{what:?}");
            if matches!(what, Change::TakenOver) {
                assert_eq!(app.task().await.0, "running", "接手者的任务不受影响");
            }
            app.stop().await;
        }
    });
}
