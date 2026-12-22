//! 完整流程：新增订阅 → 搜索或刷新匹配 → 提交下载 → 待确认核对 → 整理入库 → 完成。

use super::*;

/// 触发一轮的入口。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// 手动搜索接口写入队列，由队列任务执行
    Search,
    /// 站点出新种子后由刷新任务匹配
    Refresh,
}

async fn trigger(app: &App, entry: Entry, token: &str, id: i64) {
    match entry {
        Entry::Search => {
            let path = format!("/subscribe/search/{id}");
            let reply = app.http("POST", &path, token, "{}").await;
            assert_eq!(reply["success"], true, "{reply}");
            // 接口已在后台启动一次执行，这里接着执行到结束
            app.search().await;
        }
        Entry::Refresh => app.run("subscribe_refresh").await,
    }
}

/// 下载完成后整理入库，直到媒体库里有这些集。
async fn transfer(app: &App, world: &World, episodes: &[i64]) {
    world.stand.finish();
    app.run("transfer").await;
    let done = format!(
        "SELECT count(*) = {} FROM transferhistory WHERE status",
        episodes.len()
    );
    app.wait("整理入库", &done).await;
    assert_eq!(world.stand.episodes(), episodes);
    app.run("outbox_dispatch").await;
}

async fn whole_flow(entry: Entry) {
    let label = match entry {
        Entry::Search => "acceptance_search",
        Entry::Refresh => "acceptance_refresh",
    };
    let world = World::new(label).await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    let id = app.subscribe(&token).await;
    assert_eq!(app.subscription().await, Some(("N".to_owned(), 2)));
    // 新增之后按正式装配写入队列，编辑时间内不搜索
    assert_eq!(
        app.task().await,
        ("queued".to_owned(), "scheduled".to_owned())
    );
    app.run("subscribe_search_queue").await;
    assert!(world.stand.visits().is_empty());

    // 第一集：下载器接受了任务，但还没有列出来
    world.stand.publish(FIRST);
    world.stand.hide_new(true);
    app.advance(61);
    if entry == Entry::Search {
        app.search().await;
    } else {
        // 只验证刷新：取消新增时安排的搜索
        let batch = "SELECT batch_id FROM subscriptionsearchbatch";
        let batch = app.text(batch).await.unwrap();
        let path = format!("/subscribe/execution/batches/{batch}/cancel");
        app.http("PUT", &path, &token, "").await;
        let path = format!("/subscribe/status/{id}?state=R");
        app.http("PUT", &path, &token, "").await;
        app.run("subscribe_refresh").await;
    }
    assert_eq!(world.stand.added(), [FIRST]);
    assert_eq!(app.count("downloadpending").await, 1);
    assert_eq!(
        app.subscription().await,
        Some(("R".to_owned(), 2)),
        "未确认的下载不算完成"
    );

    // 等待确认期间再次触发，不重复添加
    app.advance(60);
    trigger(&app, entry, &token, id).await;
    assert_eq!(world.stand.added(), [FIRST]);

    // 整理前先核对待确认的下载，结算到订阅，再整理入库
    transfer(&app, &world, &[1]).await;
    assert_eq!(app.count("downloadpending").await, 0);
    assert_eq!(app.subscription().await, Some(("R".to_owned(), 1)));
    assert_eq!(app.count("subscribehistory").await, 0);

    // 第二集：站点出了新种子，第一集仍在列表里
    world.stand.publish(SECOND);
    app.advance(60);
    trigger(&app, entry, &token, id).await;
    assert_eq!(world.stand.added(), [FIRST, SECOND], "只补下缺少的一集");
    transfer(&app, &world, &[1, 2]).await;
    assert_eq!(app.subscription().await, None, "两集入库后订阅完成");
    assert_eq!(app.count("subscribehistory").await, 1);
    assert_eq!(app.count("downloadpending").await, 0);

    // 完成之后再触发，没有新的下载
    app.advance(60);
    app.run("subscribe_refresh").await;
    app.search().await;
    assert_eq!(world.stand.added().len(), 2);
    assert_eq!(world.stand.tasks(), 2);
    app.assert_no_secrets().await;
    app.stop().await;
}

/// 搜索路径。
#[test]
fn searched_downloads_complete_the_subscription() {
    accept(whole_flow(Entry::Search));
}

/// 刷新路径。
#[test]
fn refreshed_downloads_complete_the_subscription() {
    accept(whole_flow(Entry::Refresh));
}
