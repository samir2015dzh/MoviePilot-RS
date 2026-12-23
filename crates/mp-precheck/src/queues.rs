//! 四个队列是否排空：整理、下载确认、订阅搜索、后台消息。
//!
//! 所有者的裁定是切换前先排空，不让 Rust 版接 Python 版做了一半的任务。只按状态计数，不读任务内容。拿不准会不会丢事的状态
//! （等人工复核、已失败、发送失败）也算没排空，由人决定。

use sqlx::PgConnection;

use crate::reader::{Reader, describe};
use crate::report::Item;

pub const ITEM: (&str, &str) = ("queues", "任务队列是否排空");

type Counts = Vec<(String, i64)>;

const WAIT: &str = "停止添加新任务，等 Python 版处理完，停掉 Python 版后再检查一次";

async fn counts(conn: &mut PgConnection, sql: &'static str) -> Result<Counts, sqlx::Error> {
    sqlx::query_as(sql).fetch_all(conn).await
}

/// 一种状态的说明与处理办法。
type Open = (&'static str, &'static str);
/// 某个状态没排空时的说明；`None` 表示已经结束，不影响切换。
type Meaning = Option<Open>;

/// 一个队列：查询按状态分组计数。
struct Queue {
    name: &'static str,
    sql: &'static str,
    meaning: fn(&str) -> Meaning,
}

fn transfer(state: &str) -> Open {
    match state {
        "not_started" => ("还没开始整理", WAIT),
        "running" | "settling" => ("正在整理", WAIT),
        "retry_wait" => ("失败后等着重试", WAIT),
        "manual_review" => (
            "等人工复核",
            "在 Python 版的整理历史里逐条处理完再切换，否则要由 Rust 版接着处理",
        ),
        "failed" => (
            "整理失败，等着处理",
            "在 Python 版里重新整理这些文件，成功后记录会自动清掉；确认不需要的可以不管，本项会一直提示",
        ),
        _ => (
            "检查工具不认识的状态",
            "先不要切换，把这个状态的名称反馈给维护者",
        ),
    }
}

fn search(state: &str) -> Meaning {
    match state {
        "completed" | "failed" | "cancelled" | "skipped" => None,
        "queued" => Some(("等着搜索", WAIT)),
        "running" => Some(("正在搜索", WAIT)),
        _ => Some((
            "检查工具不认识的状态",
            "先不要切换，把这个状态的名称反馈给维护者",
        )),
    }
}

fn outbox(state: &str) -> Meaning {
    match state {
        "completed" => None,
        "pending" => Some(("等着处理或等着重试", WAIT)),
        "processing" => Some(("正在处理", WAIT)),
        "dead" => Some((
            "多次失败，已经放弃",
            "这些通知或后续动作不会再执行。确认不需要后可以不管它们直接切换，本项会一直提示",
        )),
        _ => Some((
            "检查工具不认识的状态",
            "先不要切换，把这个状态的名称反馈给维护者",
        )),
    }
}

const QUEUES: [Queue; 4] = [
    Queue {
        name: "整理",
        sql: "SELECT execution_state::text, count(*) FROM public.transferpending GROUP BY 1 ORDER BY 1",
        // 成功的记录会随结算删除，表里有的都没结束。
        meaning: |state| Some(transfer(state)),
    },
    Queue {
        name: "下载确认",
        sql: "SELECT 'pending', count(*) FROM public.downloadpending HAVING count(*) > 0",
        meaning: |_| {
            Some((
                "已经提交给下载器，等着确认",
                "等 Python 版确认完（超过期限的会自动清理），停掉 Python 版后再检查一次",
            ))
        },
    },
    Queue {
        name: "订阅搜索",
        sql: "SELECT state::text, count(*) FROM public.subscriptionsearchtask GROUP BY 1 ORDER BY 1",
        meaning: search,
    },
    Queue {
        name: "后台消息",
        sql: "SELECT status::text, count(*) FROM public.outboxmessage GROUP BY 1 ORDER BY 1",
        meaning: outbox,
    },
];

/// 记下一个队列的结果，返回没排空的条数。
fn record(item: &mut Item, Queue { name, meaning, .. }: &Queue, counts: &Counts) -> i64 {
    let mut open = 0;
    let mut finished = 0;
    for (state, count) in counts {
        match meaning(state) {
            None => finished += count,
            Some((text, advice)) => {
                open += count;
                item.action(
                    format!("{name}队列有 {count} 条{text}（状态 {state}）"),
                    advice,
                );
            }
        }
    }
    if open == 0 {
        let rest = if finished > 0 {
            format!("，另有 {finished} 条已结束的记录，不影响切换")
        } else {
            String::new()
        };
        item.info(format!("{name}队列已排空{rest}"));
    }
    open
}

pub async fn check(reader: &mut Reader) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    let mut checked = Vec::new();
    for queue in &QUEUES {
        let name = queue.name;
        // 每个队列各用一个事务：一张表读不了时不影响另外几张。
        let result = match reader.begin().await {
            Err(reason) => Err(reason),
            Ok(mut tx) => {
                let result = counts(&mut tx, queue.sql).await.map_err(|e| describe(&e));
                let _ = tx.rollback().await;
                result
            }
        };
        match result {
            Ok(counts) => {
                let open = record(&mut item, queue, &counts);
                checked.push(format!("{name} {open} 条未完成"));
            }
            Err(reason) => item.unknown(format!("{name}队列没能查到：{reason}"), ""),
        }
    }
    item.summary = checked.join("，");
    if !checked.is_empty() {
        item.info("条数只是检查这一刻的；Python 版还在运行时随时会变");
    }
    item
}
