//! 整理历史搜索：三种匹配写法与 `ILIKE` 结果相同，总数与分页一致。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use mp_history::transfer_history::{self, ListFilter, TitleFilter, TransferHistoryWrite};
use support::TestDb;

fn filter(pattern: &str) -> ListFilter {
    ListFilter {
        title: Some(TitleFilter {
            pattern: pattern.to_owned(),
            wildcard: false,
        }),
        ..ListFilter::default()
    }
}

#[tokio::test]
async fn search_agrees_with_ilike_and_pages_do_not_overlap() {
    let db = TestDb::create("history_search").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let titles = [
        "流浪地球",
        "The Wandering Earth",
        "the wandering EARTH 流浪地球",
        "Москва слезам не верит",
        "МОСКВА",
        "Amélie",
        "AMÉLIE",
        "100% Wolf",
    ];
    for index in 0..40 {
        let title = titles[index % titles.len()];
        let mut write = TransferHistoryWrite::new(format!("/下载/{index}.mkv"));
        write.title = Some(title.to_owned());
        write.dest = Some(format!("/库/{title}/{index}.MKV"));
        write.status = true;
        // 整批同一秒入库
        transfer_history::replace_by_src(&mut conn, &write, "2026-12-10 16:00:00")
            .await
            .unwrap();
    }
    for pattern in [
        "流浪%地球",
        "earth",
        "EARTH",
        "москва",
        "МОСКВА",
        "amélie",
        "Amélie",
        "100%",
        "mkv",
        "/库/",
        "没有",
    ] {
        let like = format!("%{pattern}%");
        let wanted: Vec<i32> = sqlx::query_scalar(
            "SELECT id FROM transferhistory WHERE title ILIKE $1 OR src ILIKE $1 OR dest ILIKE $1 \
             ORDER BY date DESC, id DESC",
        )
        .bind(like)
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        let mut found = Vec::new();
        for page in 1..=9 {
            let (rows, total) = transfer_history::search(&mut conn, &filter(pattern), page, 5)
                .await
                .unwrap();
            // 超出末页时没有记录，总数仍然正确。
            assert_eq!(usize::try_from(total).unwrap(), wanted.len(), "{pattern}");
            found.extend(rows.into_iter().map(|row| row.id));
        }
        assert_eq!(found, wanted, "{pattern}");
        let (all, _) = transfer_history::search(&mut conn, &filter(pattern), 1, -1)
            .await
            .unwrap();
        assert_eq!(all.len(), wanted.len(), "{pattern}");
    }
}
