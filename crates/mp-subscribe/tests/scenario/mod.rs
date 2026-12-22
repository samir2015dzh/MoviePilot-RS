//! 订阅契约对拍的公共部分：固定时钟、场景准备、四张表的快照与随机标识归一（`mp-subscribe` 与 `mp-api` 的测试共用）。

use std::collections::HashMap;

use jiff::Timestamp;
use mp_runtime::clock::{Clock, format_local};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

/// 场景结束后比较的表。
pub const TABLES: [&str; 4] = [
    "subscribe",
    "subscribehistory",
    "subscribeactivity",
    "outboxmessage",
];

/// 契约导出时固定的墙上时钟。
pub fn fixed_now() -> Timestamp {
    "2026-12-10T08:00:00Z".parse().unwrap()
}

pub struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        fixed_now()
    }
}

/// 四张表的列名与各行 `::text` 原文。
pub async fn tables(pool: &PgPool) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name::text FROM information_schema.columns WHERE table_name = $1 ORDER BY ordinal_position",
        )
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap();
        let select = columns
            .iter()
            .map(|c| format!("{c}::text"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {select} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        let rows: Vec<Value> = rows
            .iter()
            .map(|row| {
                (0..columns.len())
                    .map(|i| json!(row.get::<Option<String>, _>(i)))
                    .collect()
            })
            .collect();
        out.insert(table.to_owned(), json!({"columns": columns, "rows": rows}));
    }
    Value::Object(out)
}

/// 文本里的 32 位十六进制标识。
fn hex_tokens(text: &str) -> Vec<(usize, &str)> {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let bytes = text.as_bytes();
    let (mut out, mut start) = (Vec::new(), 0);
    while start < bytes.len() {
        let end = (start..bytes.len())
            .find(|i| !hex(bytes[*i]))
            .unwrap_or(bytes.len());
        if end - start == 32 {
            out.push((start, &text[start..end]));
        }
        start = end + 1;
    }
    out
}

fn walk(value: &Value, order: &HashMap<String, String>) -> Value {
    match value {
        Value::String(text) => {
            let mut out = text.clone();
            for (start, token) in hex_tokens(text).into_iter().rev() {
                let to = order.get(token).map_or("<hex>", String::as_str);
                out.replace_range(start..start + 32, to);
            }
            Value::String(out)
        }
        Value::Array(items) => items.iter().map(|v| walk(v, order)).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.clone(), walk(v, order)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// 与导出脚本相同：随机标识按在各表中首次出现的次序编号，不在表里的写成 `<hex>`。
pub fn mask(tables: &Value) -> impl Fn(&Value) -> Value + use<> {
    let mut order: HashMap<String, String> = HashMap::new();
    for table in TABLES {
        for cell in tables[table]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
        {
            for (_, token) in hex_tokens(cell.as_str().unwrap_or("")) {
                let next = format!("<hex:{}>", order.len() + 1);
                order.entry(token.to_owned()).or_insert(next);
            }
        }
    }
    move |value| walk(value, &order)
}

/// 本地时刻列按进程时区写入；契约在 `Asia/Shanghai` 下导出，换成本进程的写法再比较。
pub fn localize(value: &Value) -> Value {
    let text = value
        .to_string()
        .replace("2026-12-10 16:00:00", &format_local(fixed_now()));
    serde_json::from_str(&text).unwrap()
}

/// 清空四张表并执行场景的种子语句。
pub async fn reset(pool: &PgPool, scenario: &Value) {
    for table in TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "TRUNCATE {table} RESTART IDENTITY"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
    for statement in scenario["seed"].as_array().unwrap() {
        sqlx::query(sqlx::AssertSqlSafe(statement.as_str().unwrap().to_owned()))
            .execute(pool)
            .await
            .unwrap();
    }
}
