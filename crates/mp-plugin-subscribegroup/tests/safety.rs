//! 不覆盖用户自己填的规则、不重复处理、只改数据。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mp_runtime::event::{EventHandler, EventType};
use serde_json::{Value, json};
use support::{FIELDS, Harness, Setup};

const RULE: &str = "category:日番#include:规则包含#exclude:规则排除#sites:观众,没有的站#filter_groups: 组一 ,没有的组\
                    #resolution:1080p#quality:WEB-DL#effect:HDR#savepath:/媒体/{name}\n\
                    category:电影分类#quality:Remux";

/// 分类规则写进订阅后的样子。
fn filled() -> Value {
    json!({
        "include": "规则包含", "exclude": "规则排除", "sites": [1], "filter_groups": ["组一"],
        "resolution": "1080[pi]|x1080", "quality": "WEB-?DL|WEB-?RIP", "effect": "HDR", "save_path": "/媒体/合成剧 (2024)",
    })
}

/// 用户自己填的。
fn mine() -> Value {
    json!({
        "include": "我的", "exclude": "不要", "sites": [2], "filter_groups": ["组二"],
        "resolution": "720p", "quality": "HDTV", "effect": "SDR", "save_path": "/我的",
    })
}

fn subscribe(id: i64, fields: &Value) -> Value {
    let mut record = json!({
        "id": id, "name": "合成剧", "year": "2024", "type": "电视剧", "season": id, "media_source": "themoviedb",
        "media_id": "101", "state": "R",
    });
    let record_fields = record.as_object_mut().expect("记录");
    record_fields.extend(fields.as_object().cloned().unwrap_or_default());
    record
}

fn download() -> Value {
    json!({
        "path": "/downloads", "type": "电视剧", "title": "合成剧", "media_source": "themoviedb", "media_id": "101",
        "seasons": "S01", "download_hash": "a1", "date": "2026-01-01 00:00:00",
    })
}

fn scenario(subscribes: &[Value]) -> Value {
    json!({
        "config": {
            "enabled": true, "category": true, "update_confs": RULE,
            "update_details": ["资源质量", "分辨率", "特效", "制作组", "站点"],
        },
        "subscribes": subscribes,
        "downloads": [download()],
        "system": {"RssSites": [1, 2]},
    })
}

async fn harness(label: &str, scenario: &Value) -> Harness {
    let sites = json!([
        {"id": 1, "name": "观众", "domain": "alpha.example", "url": "https://alpha.example/", "is_active": true},
        {"id": 2, "name": "红叶PT", "domain": "beta.example", "url": "https://beta.example/", "is_active": true},
    ]);
    let setup = Setup {
        label,
        sites: &sites,
        groups: &json!([{"name": "组一"}, {"name": "组二"}]),
        scenario,
    };
    Harness::new(setup).await
}

/// 新增订阅事件；`created` 是从 Outbox 恢复时媒体信息里带的新增时的各列。
fn added(id: i64, key: &str, created: &Value) -> Value {
    let mut media = json!({
        "type": "电视剧", "media_source": "themoviedb", "media_id": "101", "category": "日番",
    });
    let fields = media.as_object_mut().expect("媒体");
    fields.extend(created.as_object().cloned().unwrap_or_default());
    json!({"subscribe_id": id, "mediainfo": media, "idempotency_key": key})
}

fn downloaded(title: &str, meta: &Value) -> Value {
    json!({
        "hash": "a1",
        "context": {"meta_info": meta, "torrent_info": {"site": 1, "title": title}},
    })
}

fn web() -> Value {
    downloaded(
        "Show.S01E01.1080p.WEB-DL-Team",
        &json!({"resource_pix": "1080p", "resource_type": "WEB-DL", "resource_team": "Team"}),
    )
}

async fn fields(harness: &Harness, id: i64) -> Value {
    let rows = harness.subscribes().await;
    let mut rows = rows.as_array().cloned().unwrap_or_default().into_iter();
    let mut row = rows.find(|row| row["id"] == id).expect("订阅");
    row.as_object_mut().expect("订阅").remove("id");
    row
}

async fn count(harness: &Harness, table: &str) -> i64 {
    let sql = sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"));
    let found = sqlx::query_scalar(sql).fetch_one(&harness.pool).await;
    found.expect("计数")
}

/// 八个字段轮流由用户填写：填了的保留，其余照规则写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_field_filled_by_the_user_is_kept() {
    let rows: Vec<Value> = (1..)
        .zip(FIELDS)
        .map(|(id, field)| subscribe(id, &json!({field: mine()[field]})))
        .collect();
    let harness = harness("sgeach", &scenario(&rows)).await;
    for (id, field) in (1..).zip(FIELDS) {
        let event = added(id, &format!("k{id}"), &json!({}));
        harness
            .send(EventType::SubscribeAdded, &event)
            .await
            .expect("事件");
        let mut wanted = filled();
        wanted[field] = mine()[field].clone();
        assert_eq!(fields(&harness, id).await, wanted, "用户填了 {field}");
        let history = harness.data("history").await;
        let content = history[usize::try_from(id - 1).expect("序号")]["content"].clone();
        let content: Value = serde_json::from_str(content.as_str().expect("内容")).expect("内容");
        assert_eq!(content[field], Value::Null, "历史只记写进去的");
        assert_eq!(content.as_object().map(serde_json::Map::len), Some(7));
    }
    harness.finish().await;
}

/// 默认订阅设置带来的值换掉，按订阅的类型取对应的那一份。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_from_the_default_settings_are_replaced() {
    let tv = json!({"quality": "HDTV", "sites": [2]});
    let movie = json!({"quality": "MiniBD"});
    let mut film = subscribe(
        2,
        &json!({"type": "电影", "season": null, "media_id": "7", "quality": "HDTV"}),
    );
    let mut scenario = scenario(&[subscribe(1, &tv), film.clone()]);
    film["id"] = json!(3);
    film["media_id"] = json!("8");
    film["quality"] = json!("MiniBD");
    scenario["subscribes"]
        .as_array_mut()
        .expect("订阅")
        .push(film);
    scenario["system"]["DefaultTvSubscribeConfig"] = tv;
    scenario["system"]["DefaultMovieSubscribeConfig"] = movie;
    let harness = harness("sgdef", &scenario).await;
    for id in 1..=3 {
        let mut event = added(id, &format!("k{id}"), &json!({}));
        if id > 1 {
            event["mediainfo"]["category"] = json!("电影分类");
        }
        harness
            .send(EventType::SubscribeAdded, &event)
            .await
            .expect("事件");
    }
    assert_eq!(fields(&harness, 1).await, filled());
    assert_eq!(
        harness.field(2, "quality").await,
        "HDTV",
        "剧集的默认值不是电影的"
    );
    assert_eq!(harness.field(3, "quality").await, "Remux");
    harness.finish().await;
}

/// 重复投递：不再写一遍、不再记历史，期间用户的修改（包括清空）保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_subscribe_event_changes_nothing() {
    let harness = harness(
        "sgrep",
        &scenario(&[subscribe(1, &json!({})), subscribe(2, &json!({}))]),
    )
    .await;
    let event = added(1, "once", &json!({}));
    harness
        .send(EventType::SubscribeAdded, &event)
        .await
        .expect("事件");
    assert_eq!(fields(&harness, 1).await, filled());
    harness
        .send(EventType::SubscribeAdded, &event)
        .await
        .expect("事件");
    assert_eq!(fields(&harness, 1).await, filled(), "没有拼接两遍");

    harness.edit(1, "include", Some("改过")).await;
    harness.edit(1, "quality", None).await;
    harness
        .send(EventType::SubscribeAdded, &event)
        .await
        .expect("事件");
    assert_eq!(harness.field(1, "include").await, "改过");
    assert_eq!(
        harness.field(1, "quality").await,
        Value::Null,
        "清空的不再填回去"
    );
    assert_eq!(
        harness.data("history").await.as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(harness.data("subscribe_handle").await, json!(["once"]));

    // 别的订阅照常处理。
    let other = added(2, "other", &json!({}));
    harness
        .send(EventType::SubscribeAdded, &other)
        .await
        .expect("事件");
    assert_eq!(harness.field(2, "include").await, "规则包含");
    harness.finish().await;
}

/// Python 版写完订阅就停了，事件留到切换后再投递：值不变，只补记一条历史；用户在中间改过的保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_left_over_from_python_is_safe() {
    let harness = harness("sgcut", &scenario(&[subscribe(1, &filled())])).await;
    harness.edit(1, "effect", Some("DOVI")).await;
    harness.edit(1, "exclude", None).await;
    // 恢复的事件带着新增时的各列：排除当时有默认值，用户后来清空了。
    let created = json!({"include": null, "effect": null, "exclude": "默认排除"});
    let event = added(1, "cut", &created);
    for _ in 0..2 {
        harness
            .send(EventType::SubscribeAdded, &event)
            .await
            .expect("事件");
        let mut wanted = filled();
        wanted["effect"] = json!("DOVI");
        wanted["exclude"] = Value::Null;
        assert_eq!(fields(&harness, 1).await, wanted);
    }
    assert_eq!(
        harness.data("history").await.as_array().map(Vec::len),
        Some(1)
    );
    harness.finish().await;
}

/// 订阅、标记与历史一起提交：历史存不进去时订阅也不改，重新投递后各写一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_leaves_nothing_half_done() {
    let harness = harness("sgatom", &scenario(&[subscribe(1, &json!({}))])).await;
    let run = async |sql: &'static str| {
        sqlx::query(sql).execute(&harness.pool).await.expect("约束");
    };
    let subscribed = added(1, "atom", &json!({}));
    let web = web();
    for (event, data, field) in [
        (EventType::DownloadAdded, &web, "include"),
        (EventType::SubscribeAdded, &subscribed, "exclude"),
    ] {
        let before = harness.data("history").await;
        run("ALTER TABLE plugindata ADD CONSTRAINT broken CHECK (key <> 'history') NOT VALID")
            .await;
        assert!(harness.send(event, data).await.is_err());
        assert_eq!(harness.field(1, field).await, Value::Null, "{field}");
        run("ALTER TABLE plugindata DROP CONSTRAINT broken").await;
        assert_eq!(harness.data("history").await, before);
        for _ in 0..2 {
            harness.send(event, data).await.expect("事件");
        }
        assert_ne!(harness.field(1, field).await, Value::Null, "{field}");
        let count = |value: &Value| value.as_array().map_or(0, Vec::len);
        assert_eq!(count(&harness.data("history").await), count(&before) + 1);
    }
    harness.finish().await;
}

/// 同一事件同时投递多份，以及两种事件交错：历史各一条，字段不拼接。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_deliveries_are_handled_once() {
    let mut scenario = scenario(&[subscribe(1, &json!({}))]);
    scenario["config"]["update_confs"] = json!("category:日番#exclude:规则排除");
    let harness = harness("sgsim", &scenario).await;
    let (subscribed, web) = (added(1, "same", &json!({})), web());
    let one = || harness.send(EventType::SubscribeAdded, &subscribed);
    let two = || harness.send(EventType::DownloadAdded, &web);
    let results = tokio::join!(one(), two(), one(), two(), one(), two());
    for result in [
        results.0, results.1, results.2, results.3, results.4, results.5,
    ] {
        result.expect("事件");
    }
    let row = fields(&harness, 1).await;
    assert_eq!(row["exclude"], "规则排除");
    assert_eq!(row["include"], "Team");
    assert_eq!(row["quality"], "WEB-?DL|WEB-?RIP");
    assert_eq!(
        harness.data("history").await.as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(
        harness.data("history_handle").await,
        json!(["电视剧:tmdb:101"])
    );
    harness.finish().await;
}

/// 等到有连接在等行锁。
async fn wait_for_lock(harness: &Harness) {
    // 连接池只有两条连接，都在用。
    let mut conn = harness.db.connect().await;
    let waiting = async {
        loop {
            let found: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&mut conn)
            .await
            .expect("等待");
            if found > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(support::LIMIT, waiting)
        .await
        .expect("没有等锁");
}

/// 用户正在保存订阅时，等他保存完再按保存后的内容判断。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_in_progress_wins() {
    let harness = harness("sgedit", &scenario(&[subscribe(1, &json!({}))])).await;
    for event in [EventType::SubscribeAdded, EventType::DownloadAdded] {
        let (field, value, data) = match event {
            EventType::SubscribeAdded => ("include", "我的", added(1, "edit", &json!({}))),
            _ => ("resolution", "720p", web()),
        };
        harness.edit(1, "resolution", None).await;
        let mut tx = harness.pool.begin().await.expect("事务");
        let sql = format!("UPDATE subscribe SET {field} = $1 WHERE id = 1");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(value)
            .execute(&mut *tx)
            .await
            .expect("修改");
        let save = async {
            wait_for_lock(&harness).await;
            tx.commit().await.expect("提交");
        };
        let (sent, ()) = tokio::join!(harness.send(event, &data), save);
        sent.expect("事件");
        assert_eq!(harness.field(1, field).await, value);
    }
    harness.finish().await;
}

/// 等锁期间订阅被删除：不报错，不留标记与历史。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_deleted_meanwhile_is_skipped() {
    let harness = harness("sgdel", &scenario(&[subscribe(1, &json!({}))])).await;
    let mut tx = harness.pool.begin().await.expect("事务");
    sqlx::query("DELETE FROM subscribe")
        .execute(&mut *tx)
        .await
        .expect("删除");
    let delete = async {
        wait_for_lock(&harness).await;
        tx.commit().await.expect("提交");
    };
    let event = web();
    let (sent, ()) = tokio::join!(harness.send(EventType::DownloadAdded, &event), delete);
    sent.expect("事件");
    for key in ["history", "history_handle"] {
        assert_eq!(harness.data(key).await, json!([]), "{key}");
    }
    harness.finish().await;
}

/// 写回只改数据：不发任何事件，也不留待投递的消息；没有动别的列。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writing_back_emits_no_event() {
    let harness = harness(
        "sgquiet",
        &scenario(&[subscribe(1, &json!({"keyword": "关键字"}))]),
    )
    .await;
    let others = "SELECT (to_jsonb(s) - $1::text[])::text FROM subscribe s";
    let before: String = sqlx::query_scalar(others)
        .bind(FIELDS.map(str::to_owned).to_vec())
        .fetch_one(&harness.pool)
        .await
        .expect("订阅");
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let handler = EventHandler::blocking("test", move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    harness.bus.add_listener_all_broadcast(&handler);
    let event = added(1, "quiet", &json!({}));
    harness
        .send(EventType::SubscribeAdded, &event)
        .await
        .expect("事件");
    harness.edit(1, "include", None).await;
    harness
        .send(EventType::DownloadAdded, &web())
        .await
        .expect("事件");
    assert_eq!(harness.field(1, "include").await, "Team");
    // 队列里没有别的事件：自己发的一个标记事件处理完时，收到的只有两个原事件与它。
    harness
        .send(EventType::SiteUpdated, &json!({}))
        .await
        .expect("事件");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(seen.load(Ordering::SeqCst), 3);
    assert_eq!(count(&harness, "outboxmessage").await, 0);
    let after: String = sqlx::query_scalar(others)
        .bind(FIELDS.map(str::to_owned).to_vec())
        .fetch_one(&harness.pool)
        .await
        .expect("订阅");
    assert_eq!(before, after);
    harness.finish().await;
}

/// 原插件 2.x 只按 TMDB 编号记的，也算处理过。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marks_from_the_old_version_count() {
    let mut scenario = scenario(&[subscribe(1, &json!({}))]);
    scenario["data"] = json!({"history_handle": ["电视剧:101"]});
    let harness = harness("sgold", &scenario).await;
    harness
        .send(EventType::DownloadAdded, &web())
        .await
        .expect("事件");
    assert_eq!(harness.field(1, "include").await, Value::Null);
    harness.finish().await;
}

/// 识别不到媒体时报错、不记标记，重新投递时能补上；识别不到时不影响别的订阅。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_recognition_can_be_retried() {
    let harness = harness("sgrec", &scenario(&[subscribe(1, &json!({}))])).await;
    let mut event = added(1, "retry", &json!({}));
    event["mediainfo"]["category"] = Value::Null;
    let error = harness.send(EventType::SubscribeAdded, &event).await;
    assert!(error.is_err(), "识别不到应当报错");
    assert_eq!(harness.data("subscribe_handle").await, json!([]));
    *harness.categories.answers.lock().expect("锁") = json!({"101": "日番"});
    harness
        .send(EventType::SubscribeAdded, &event)
        .await
        .expect("事件");
    assert_eq!(fields(&harness, 1).await, filled());
    harness.finish().await;
}

/// 怎么写都匹配不到种子的内容不填；什么都没填时不算处理过，下一个种子还能填。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_that_cannot_match_are_not_written() {
    let harness = harness("sgmiss", &scenario(&[subscribe(1, &json!({"sites": [2]}))])).await;
    let meta = json!({"resource_effect": "3D", "resource_team": "Ghost", "resource_type": "DVDRip", "resource_pix": "480p"});
    let event = downloaded("Show.S01E01-Other", &meta);
    harness
        .send(EventType::DownloadAdded, &event)
        .await
        .expect("事件");
    let row = fields(&harness, 1).await;
    for field in ["include", "effect", "quality", "resolution"] {
        assert_eq!(row[field], Value::Null, "{field}");
    }
    assert_eq!(harness.data("history_handle").await, json!([]));
    harness
        .send(EventType::DownloadAdded, &web())
        .await
        .expect("事件");
    assert_eq!(harness.field(1, "include").await, "Team");
    assert_eq!(harness.field(1, "sites").await, json!([2]));
    harness.finish().await;
}

/// 改了配置马上生效；停用后不再处理；标记只留最近的一批。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_changes_apply_at_once() {
    let mut scenario = scenario(&[subscribe(1, &json!({})), subscribe(2, &json!({}))]);
    let marks: Vec<String> = (0..500).map(|index| format!("old{index}")).collect();
    scenario["data"] = json!({"subscribe_handle": marks});
    let harness = harness("sgconf", &scenario).await;
    harness
        .configure(&json!({"enabled": false, "category": false, "update_confs": RULE}))
        .await;
    harness
        .send(EventType::SubscribeAdded, &added(1, "a", &json!({})))
        .await
        .expect("事件");
    harness
        .send(EventType::DownloadAdded, &web())
        .await
        .expect("事件");
    assert_eq!(harness.field(1, "include").await, Value::Null);
    // 正则写错的一项与没有冒号的一段跳过，其余照常。
    let confs = "category:日番#include:(没有写完#乱写#exclude:新规则#resolution:4k";
    harness
        .configure(&json!({"category": true, "update_confs": confs}))
        .await;
    harness
        .send(EventType::SubscribeAdded, &added(2, "b", &json!({})))
        .await
        .expect("事件");
    let row = fields(&harness, 2).await;
    assert_eq!(row["include"], Value::Null);
    assert_eq!(row["exclude"], "新规则");
    assert_eq!(row["resolution"], "4K|2160p|x2160");
    let marks = harness.data("subscribe_handle").await;
    let marks = marks.as_array().expect("标记");
    assert_eq!(marks.len(), 500);
    assert_eq!(marks[0], "old1");
    assert_eq!(marks[499], "b");
    harness.finish().await;
}
