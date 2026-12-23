//! 在独立连接上执行，由数据库会话保证限制真正生效：
//!
//! - 查询在 `READ ONLY` 事务里执行，结束后总是回滚；只有要求确认的写入才提交。
//! - 语句先由服务端准备，一次只能有一条。
//! - 没有带 `show_secrets` 时，在同一事务里查看持有的表锁：访问过凭据表（包括经由视图、分区、改名的写法或统计信息）
//!   就回滚并拒绝返回。准备好语句之后先看一次，直接引用的表在执行之前就能拒绝，不会有撤销不了的副作用（如
//!   `setval`）；执行之后再看一次，查出函数里的访问。Python 版只检查语句文本，这些写法都能绕过。
//! - 写入时外键检查会锁住被引用的表，同样当作访问：现有的外键没有从其他表指向凭据表的，不影响那些表的写入。
//! - 有执行时间与结果大小上限；Python 版没有。

use std::fmt::Write as _;
use std::io::Read as _;

use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow};
use sqlx::{
    AssertSqlSafe, Column as _, ConnectOptions as _, Connection as _, Either, Executor as _,
    Row as _, SqlSafeStr as _, Statement as _, TypeInfo as _, ValueRef as _,
};

use super::sql::{self, SECRET_TABLES};
use super::{DatabaseCall, Source};

/// 查询的时间上限。
const READ_TIMEOUT: &str = "SET LOCAL statement_timeout = '60s'";
/// 写入的时间上限，避免长期占着锁。
const WRITE_TIMEOUT: &str = "SET LOCAL statement_timeout = '600s'";
/// 结果的字节数上限。
const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;
/// SQL 文件的大小上限。
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// 执行一次操作，返回工具的结果对象；失败时 `success` 为 `false`。
pub async fn run(options: &PgConnectOptions, call: DatabaseCall) -> Value {
    let result = match call {
        DatabaseCall::Tables => tables(options).await,
        DatabaseCall::Schema { table } => schema(options, &table).await,
        DatabaseCall::Statement {
            source,
            limit,
            write,
            show_secrets,
        } => match read(source).await {
            Ok(text) => statement(options, &text, limit, write, show_secrets).await,
            Err(message) => Err(message),
        },
    };
    result.unwrap_or_else(|message| {
        json!({
            "success": false,
            "error": "database_operation_failed",
            "message": format!("Error: {message}"),
        })
    })
}

/// 说明里不带连接地址等内部信息。
fn unavailable(error: &sqlx::Error) -> String {
    tracing::warn!("数据库操作失败: {error}");
    match error {
        sqlx::Error::Database(error) => error.message().to_owned(),
        _ => "数据库连接不可用".to_owned(),
    }
}

/// 独立连接。语句与服务器提示可能含凭据，关掉驱动对它们的日志（默认包括慢语句警告）。
async fn connect(options: &PgConnectOptions) -> Result<PgConnection, String> {
    let options = options
        .clone()
        .options([("client_min_messages", "error")])
        .disable_statement_logging();
    PgConnection::connect_with(&options)
        .await
        .map_err(|error| unavailable(&error))
}

async fn tables(options: &PgConnectOptions) -> Result<Value, String> {
    let mut connection = connect(options).await?;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') ORDER BY c.relname COLLATE \"C\"",
    )
    .fetch_all(&mut connection)
    .await
    .map_err(|error| unavailable(&error))?;
    Ok(json!({ "tables": names }))
}

async fn schema(options: &PgConnectOptions, table: &str) -> Result<Value, String> {
    let mut connection = connect(options).await?;
    let rows: Vec<(String, String, bool, Option<String>)> = sqlx::query_as(
        "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
         pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.attgenerated = '' \
         WHERE n.nspname = current_schema() AND c.relname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
         AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
    )
    .bind(table)
    .fetch_all(&mut connection)
    .await
    .map_err(|error| unavailable(&error))?;
    if rows.is_empty() {
        return Err(format!("table not found: {table}"));
    }
    let columns: Vec<Value> = rows
        .into_iter()
        .map(|(name, kind, nullable, default)| {
            json!({
                "name": name,
                "type": type_name(&kind),
                "nullable": nullable,
                "default": default,
                // Python 读取的字典里没有这一项，始终为 false
                "primary_key": false,
            })
        })
        .collect();
    Ok(json!({ "table": table, "columns": columns }))
}

/// `format_type` 的结果换成 `SQLAlchemy` 的写法。
fn type_name(kind: &str) -> String {
    if kind.ends_with("[]") {
        return "ARRAY".to_owned();
    }
    let (name, length) = match kind.find('(') {
        Some(position) if kind.ends_with(')') => kind.split_at(position),
        _ => (kind, ""),
    };
    let name = match name {
        "character varying" => "VARCHAR".to_owned(),
        "character" => "CHAR".to_owned(),
        "timestamp without time zone" | "timestamp with time zone" => "TIMESTAMP".to_owned(),
        "time without time zone" | "time with time zone" => "TIME".to_owned(),
        other => other.to_uppercase(),
    };
    let length = length.replace(',', ", ");
    format!("{name}{length}")
}

async fn read(source: Source) -> Result<String, String> {
    let path = match source {
        Source::Sql(text) => return Ok(text),
        Source::File(path) => path,
    };
    let text = tokio::task::spawn_blocking(move || {
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return None;
        }
        let mut text = String::new();
        let file = std::fs::File::open(&path).ok()?;
        file.take(MAX_FILE_BYTES).read_to_string(&mut text).ok()?;
        Some(text)
    });
    let text = text.await.ok().flatten();
    text.ok_or_else(|| "cannot read SQL file".to_owned())
}

async fn statement(
    options: &PgConnectOptions,
    text: &str,
    limit: Option<u8>,
    write: bool,
    show_secrets: bool,
) -> Result<Value, String> {
    let text = sql::normalize(text);
    if text.is_empty() {
        return Err("SQL is empty".to_owned());
    }
    sql::check(&text, write, show_secrets)?;
    let text = sql::append_limit(&text, limit);
    let mut connection = connect(options).await?;
    let result = transaction(&mut connection, &text, write, show_secrets).await;
    // 回滚与关闭都不影响已经得到的结果；连接断开时服务端同样会回滚。
    drop(connection);
    result
}

async fn command(connection: &mut PgConnection, text: &'static str) -> Result<(), String> {
    connection
        .execute(text)
        .await
        .map(|_| ())
        .map_err(|error| unavailable(&error))
}

async fn transaction(
    connection: &mut PgConnection,
    text: &str,
    write: bool,
    show_secrets: bool,
) -> Result<Value, String> {
    let begin = if write { "BEGIN" } else { "BEGIN READ ONLY" };
    command(connection, begin).await?;
    command(connection, if write { WRITE_TIMEOUT } else { READ_TIMEOUT }).await?;
    let protected = if show_secrets {
        Vec::new()
    } else {
        protected_relations(connection).await?
    };
    let failed = |error: ExecuteError| error.message(show_secrets);
    let returns_rows = prepare(connection, text).await.map_err(failed)?;
    if !show_secrets && touched(connection, &protected).await? {
        command(connection, "ROLLBACK").await?;
        return Err(sql::secrets_required());
    }
    let result = execute(connection, text, returns_rows)
        .await
        .map_err(failed)?;
    if !show_secrets && touched(connection, &protected).await? {
        command(connection, "ROLLBACK").await?;
        return Err(sql::secrets_required());
    }
    command(connection, if write { "COMMIT" } else { "ROLLBACK" }).await?;
    Ok(result)
}

/// 凭据表、它们的分区与附属存储、由它们得到的视图与物化视图，以及保存各列常见值的统计信息表；在执行前取得编号，
/// 语句改名或删除也不影响。
async fn protected_relations(connection: &mut PgConnection) -> Result<Vec<i64>, String> {
    sqlx::query_scalar(
        "WITH RECURSIVE secret(id) AS (SELECT oid FROM pg_class WHERE relname = ANY($1) \
         UNION SELECT derived.id FROM secret s CROSS JOIN LATERAL (\
         SELECT inhrelid AS id FROM pg_inherits WHERE inhparent = s.id \
         UNION ALL SELECT r.ev_class FROM pg_depend d JOIN pg_rewrite r ON r.oid = d.objid \
         JOIN pg_class v ON v.oid = r.ev_class AND v.relkind IN ('v', 'm') \
         WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass \
         AND d.refobjid = s.id) derived) \
         SELECT id::bigint FROM secret \
         UNION SELECT reltoastrelid::bigint FROM pg_class JOIN secret ON oid = id WHERE reltoastrelid <> 0 \
         UNION SELECT unnest(ARRAY['pg_catalog.pg_statistic', 'pg_catalog.pg_statistic_ext_data']::regclass[])::oid::bigint",
    )
    .bind(SECRET_TABLES.as_slice())
    .fetch_all(connection)
    .await
    .map_err(|error| unavailable(&error))
}

/// 本事务是否锁过这些表；表锁保持到事务结束。
async fn touched(connection: &mut PgConnection, relations: &[i64]) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid = pg_backend_pid() \
         AND locktype = 'relation' AND relation::bigint = ANY($1))",
    )
    .bind(relations)
    .fetch_one(connection)
    .await
    .map_err(|error| unavailable(&error))
}

enum ExecuteError {
    Database(sqlx::Error),
    TooLarge,
}

impl From<sqlx::Error> for ExecuteError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl ExecuteError {
    /// 没有带 `show_secrets` 时只返回语法与名称类错误的原文：其他错误可能把读到的内容写进说明。
    fn message(self, show_secrets: bool) -> String {
        match self {
            Self::TooLarge => "result is too large".to_owned(),
            Self::Database(sqlx::Error::Database(error)) => {
                let code = error.code().unwrap_or_default();
                if show_secrets || code.starts_with("42") || code == "25006" || code == "57014" {
                    error.message().to_owned()
                } else {
                    format!("statement failed (SQLSTATE {code})")
                }
            }
            Self::Database(error) => unavailable(&error),
        }
    }
}

/// 由服务端准备语句，返回它有没有结果列。直接引用的表（包括视图背后的表）这时就会加锁。
async fn prepare(connection: &mut PgConnection, text: &str) -> Result<bool, ExecuteError> {
    let prepared = connection
        .prepare(AssertSqlSafe(text.to_owned()).into_sql_str())
        .await?;
    Ok(!prepared.columns().is_empty())
}

async fn execute(
    connection: &mut PgConnection,
    text: &str,
    returns_rows: bool,
) -> Result<Value, ExecuteError> {
    let mut rows = Vec::new();
    let mut affected = 0;
    let mut size = 0;
    {
        let mut results = connection.fetch_many(sqlx::raw_sql(AssertSqlSafe(text.to_owned())));
        while let Some(result) = results.next().await {
            match result? {
                Either::Left(done) => affected += done.rows_affected(),
                Either::Right(row) => {
                    let row = row_value(&row, &mut size)?;
                    if size > MAX_RESULT_BYTES {
                        return Err(ExecuteError::TooLarge);
                    }
                    rows.push(row);
                }
            }
        }
    }
    if !returns_rows {
        return Ok(json!({ "row_count": sql::row_count(text, affected) }));
    }
    Ok(json!({ "rows": rows, "row_count": rows.len() }))
}

fn row_value(row: &PgRow, size: &mut usize) -> Result<Value, ExecuteError> {
    let mut map = Map::new();
    for column in row.columns() {
        let raw = row.try_get_raw(column.ordinal())?;
        let value = if raw.is_null() {
            Value::Null
        } else {
            let kind = raw.type_info().name().to_owned();
            let text = raw.as_str().unwrap_or_default();
            *size += text.len();
            convert(&kind, text)
        };
        *size += column.name().len() + 8;
        map.insert(column.name().to_owned(), value);
    }
    Ok(Value::Object(map))
}

/// 文本格式的列值换成 Python 驱动与 `json.dumps(default=str)` 的结果；没有列出的类型保留数据库的写法。
fn convert(kind: &str, text: &str) -> Value {
    if let Some(item) = kind.strip_suffix("[]") {
        return array(item, text).unwrap_or_else(|| text.into());
    }
    match kind {
        "BOOL" => (text == "t").into(),
        "INT2" | "INT4" | "INT8" | "OID" => text
            .parse::<i64>()
            .map_or_else(|_| text.into(), Value::from),
        "FLOAT4" | "FLOAT8" => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| text.into(), Value::Number),
        "JSON" | "JSONB" => serde_json::from_str(text).unwrap_or_else(|_| text.into()),
        "TIMESTAMP" | "TIMESTAMPTZ" | "TIME" => time(text).into(),
        _ => text.into(),
    }
}

/// 小数秒补足六位，时区写出分钟。
fn time(text: &str) -> String {
    let start = text.find(':').unwrap_or(text.len());
    let zone = text[start..]
        .find(['+', '-'])
        .map_or(text.len(), |found| start + found);
    let (clock, zone) = text.split_at(zone);
    let mut result = clock.to_owned();
    if let Some((_, fraction)) = clock.split_once('.') {
        let _ = write!(
            result,
            "{}",
            "0".repeat(6_usize.saturating_sub(fraction.len()))
        );
    }
    result.push_str(zone);
    if zone.len() == 3 {
        result.push_str(":00");
    }
    result
}

/// 数组的文本写法；带下标范围等少见写法时为 `None`。
fn array(kind: &str, text: &str) -> Option<Value> {
    let mut stack: Vec<Vec<Value>> = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '{' => stack.push(Vec::new()),
            '}' => {
                let done = Value::from(stack.pop()?);
                match stack.last_mut() {
                    Some(parent) => parent.push(done),
                    None => return characters.next().is_none().then_some(done),
                }
            }
            ',' => {}
            '"' => {
                let mut item = String::new();
                loop {
                    match characters.next()? {
                        '\\' => item.push(characters.next()?),
                        '"' => break,
                        other => item.push(other),
                    }
                }
                stack.last_mut()?.push(convert(kind, &item));
            }
            first => {
                let mut item = String::from(first);
                while let Some(next) = characters.next_if(|next| !matches!(next, ',' | '}')) {
                    item.push(next);
                }
                let value = if item == "NULL" {
                    Value::Null
                } else {
                    convert(kind, &item)
                };
                stack.last_mut()?.push(value);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_values_follow_the_python_driver() {
        assert_eq!(time("2026-01-02 03:04:05"), "2026-01-02 03:04:05");
        assert_eq!(
            time("2026-01-02 03:04:05.5+08"),
            "2026-01-02 03:04:05.500000+08:00"
        );
        assert_eq!(time("03:04:05.25-03:30"), "03:04:05.250000-03:30");
        assert_eq!(
            array("INT4", "{{1,2},{3,NULL}}"),
            Some(json!([[1, 2], [3, null]]))
        );
        assert_eq!(
            array("TEXT", r#"{a,"b,\"c",NULL,"NULL",""}"#),
            Some(json!(["a", "b,\"c", null, "NULL", ""]))
        );
        assert_eq!(array("INT4", "[2:3]={1,2}"), None);
    }

    #[test]
    fn column_types_follow_sqlalchemy() {
        assert_eq!(type_name("character varying(255)"), "VARCHAR(255)");
        assert_eq!(type_name("numeric(10,2)"), "NUMERIC(10, 2)");
        assert_eq!(type_name("integer[]"), "ARRAY");
        assert_eq!(type_name("double precision"), "DOUBLE PRECISION");
    }
}
