//! 三张表共用的绑定、插入与分页片段。

use serde_json::{Map, Value};
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::error::{SubscribeError, SubscribeResult};
use crate::model::Kind;

/// JSON 列的写入文本：`SQLAlchemy` 的 `JSON` 列把显式 `None` 写成 JSON `null`。
pub(crate) fn json_text(value: &Value) -> String {
    mp_core::pyjson::dumps_default(value)
}

fn mismatch(name: &str) -> SubscribeError {
    SubscribeError::Invalid(format!("字段 {name} 的值类型无效"))
}

/// 按列类型绑定一个值；值与列类型不符时报错（Python 由驱动拒绝）。
pub(crate) fn push_value(
    builder: &mut QueryBuilder<Postgres>,
    name: &str,
    kind: Kind,
    value: &Value,
) -> SubscribeResult<()> {
    match kind {
        Kind::Text => {
            builder.push_bind(match value {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                // 识别链路给出的年份等可能是数字
                Value::Number(number) => Some(number.to_string()),
                _ => return Err(mismatch(name)),
            });
        }
        Kind::Int => {
            builder.push_bind(match value {
                Value::Null => None,
                Value::Bool(flag) => Some(i64::from(*flag)),
                other => Some(other.as_i64().ok_or_else(|| mismatch(name))?),
            });
        }
        Kind::Float => {
            builder.push_bind(match value {
                Value::Null => None,
                other => Some(other.as_f64().ok_or_else(|| mismatch(name))?),
            });
        }
        Kind::Json => {
            builder.push_bind(json_text(value));
            builder.push("::json");
        }
    }
    Ok(())
}

/// `INSERT INTO table (...) VALUES (...)`，不含结尾子句。
pub(crate) fn insert_builder(
    table: &str,
    values: &[(String, Kind, Value)],
) -> SubscribeResult<QueryBuilder<Postgres>> {
    let columns: Vec<&str> = values.iter().map(|(name, _, _)| name.as_str()).collect();
    let mut builder = QueryBuilder::new(format!(
        "INSERT INTO {table} ({}) VALUES (",
        columns.join(", ")
    ));
    for (index, (name, kind, value)) in values.iter().enumerate() {
        if index > 0 {
            builder.push(", ");
        }
        push_value(&mut builder, name, *kind, value)?;
    }
    builder.push(")");
    Ok(builder)
}

/// `UPDATE ... SET` 的一项赋值。JSON 列与 `SQLAlchemy` 的变更检测一致：新旧值解码后相等时不写，保留原文。
pub(crate) fn push_assign(
    builder: &mut QueryBuilder<Postgres>,
    name: &str,
    kind: Kind,
    value: &Value,
) -> SubscribeResult<()> {
    builder.push(format!("{name} = "));
    if kind == Kind::Json {
        builder.push(format!(
            "CASE WHEN COALESCE({name}::jsonb, 'null'::jsonb) = "
        ));
        builder.push_bind(json_text(value));
        builder.push(format!("::jsonb THEN {name} ELSE "));
        push_value(builder, name, kind, value)?;
        builder.push(" END");
        return Ok(());
    }
    push_value(builder, name, kind, value)
}

/// 可选分页窗口：两项都给出时生效。
pub(crate) fn push_page(
    builder: &mut QueryBuilder<Postgres>,
    page: Option<i64>,
    count: Option<i64>,
) {
    if let (Some(page), Some(count)) = (page, count) {
        builder.push(" OFFSET ");
        builder.push_bind((page - 1).saturating_mul(count));
        builder.push(" LIMIT ");
        builder.push_bind(count);
    }
}

/// 条件累加器：首个条件写 `WHERE`，其余写 `AND`。
pub(crate) struct Conditions {
    first: bool,
}

impl Conditions {
    pub(crate) const fn new() -> Self {
        Self { first: true }
    }

    fn next(&mut self, builder: &mut QueryBuilder<Postgres>) {
        builder.push(if self.first { " WHERE " } else { " AND " });
        self.first = false;
    }

    /// `column = 值`；文本为 `None` 时写 `IS NULL`。
    pub(crate) fn text(
        &mut self,
        builder: &mut QueryBuilder<Postgres>,
        column: &str,
        value: Option<&str>,
    ) {
        self.next(builder);
        builder.push(column);
        if let Some(value) = value {
            builder.push(" = ");
            builder.push_bind(value.to_owned());
        } else {
            builder.push(" IS NULL");
        }
    }

    /// 整数相等。
    pub(crate) fn int(&mut self, builder: &mut QueryBuilder<Postgres>, column: &str, value: i64) {
        self.next(builder);
        builder.push(format!("{column} = "));
        builder.push_bind(value);
    }

    /// `column = ANY(值列表)`。
    pub(crate) fn any(
        &mut self,
        builder: &mut QueryBuilder<Postgres>,
        column: &str,
        values: Vec<String>,
    ) {
        self.next(builder);
        builder.push(format!("{column} = ANY("));
        builder.push_bind(values);
        builder.push(")");
    }

    /// 带一个文本参数的比较，如 `date >= `。
    pub(crate) fn compare(
        &mut self,
        builder: &mut QueryBuilder<Postgres>,
        prefix: &str,
        value: &str,
    ) {
        self.next(builder);
        builder.push(prefix);
        builder.push_bind(value.to_owned());
    }
}

pub(crate) async fn count(
    conn: &mut PgConnection,
    mut builder: QueryBuilder<Postgres>,
) -> SubscribeResult<i64> {
    Ok(builder.build_query_scalar::<i64>().fetch_one(conn).await?)
}

/// 把历史兼容的布尔开关转换为整数（Python `_normalize_integer_flags`）。
pub(crate) fn normalize_flags(values: &mut Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(value) = values.get_mut(*field)
            && let Value::Bool(flag) = value
        {
            *value = Value::from(i64::from(*flag));
        }
    }
}
