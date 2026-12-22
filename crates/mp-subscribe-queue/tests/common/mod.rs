//! 执行队列契约对拍的公共部分：四张表的快照与随机标识归一（本 crate 与 `mp-api` 的测试共用）。

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool, Row};

/// 比较的表；次序决定随机标识的编号。
pub const TABLES: [&str; 4] = [
    "subscriptionsearchbatch",
    "subscriptionsearchtask",
    "subscriptionsitebudget",
    "searchsession",
];

/// 读取一份契约。
pub fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_execution")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 四张表的列名与各行 `::text` 原文。
pub async fn tables(pool: &PgPool) -> Value {
    snapshot(pool, &TABLES).await
}

/// 指定各表的列名与各行 `::text` 原文。
pub async fn snapshot(pool: &PgPool, names: &[&str]) -> Value {
    let mut out = Map::new();
    for &table in names {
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
        let rows: Vec<Value> = sqlx::query(AssertSqlSafe(format!(
            "SELECT {select} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap()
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

/// 清空四张表与订阅、活动两张表，再执行种子语句。
pub async fn reset(pool: &PgPool, seed: &[Value]) {
    for table in TABLES.iter().chain(&["subscribe", "subscribeactivity"]) {
        sqlx::query(AssertSqlSafe(format!("TRUNCATE {table} RESTART IDENTITY")))
            .execute(pool)
            .await
            .unwrap();
    }
    for statement in seed {
        sqlx::query(AssertSqlSafe(statement.as_str().unwrap().to_owned()))
            .execute(pool)
            .await
            .unwrap();
    }
}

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

/// 随机标识按在各表中首次出现的次序编号，与导出脚本相同；整个场景共用一份。
#[derive(Default)]
pub struct Mask(HashMap<String, String>);

impl Mask {
    /// 为新出现的标识编号，按给出的各表次序。
    pub fn learn(&mut self, tables: &Value) {
        for table in tables.as_object().unwrap().values() {
            for cell in table["rows"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|row| row.as_array().unwrap())
            {
                for (_, token) in hex_tokens(cell.as_str().unwrap_or("")) {
                    let next = format!("<hex:{}>", self.0.len() + 1);
                    self.0.entry(token.to_owned()).or_insert(next);
                }
            }
        }
    }

    /// 把标识换成编号；没有编号的写成 `<hex>`。
    pub fn apply(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => {
                let mut out = text.clone();
                for (start, token) in hex_tokens(text).into_iter().rev() {
                    let to = self.0.get(token).map_or("<hex>", String::as_str);
                    out.replace_range(start..start + 32, to);
                }
                Value::String(out)
            }
            Value::Array(items) => items.iter().map(|v| self.apply(v)).collect(),
            Value::Object(map) => map
                .iter()
                .map(|(k, v)| (k.clone(), self.apply(v)))
                .collect::<Map<_, _>>()
                .into(),
            other => other.clone(),
        }
    }
}
