//! 只读数据库连接。
//!
//! 只用一条连接：连上后先把会话设为默认只读并核对确实生效，之后每项检查各开一个 `READ ONLY` 事务，结束时回滚。
//! 错误只转成说明与错误代码，不带数据库返回的原文。

use std::collections::HashMap;
use std::time::Duration;

use mp_config::Settings;
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{Connection, Executor};

use crate::report::Item;

/// 连接的时限。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 会话设置：默认只读，限制语句与等锁的时间，避免拖住生产库。
const SESSION: [&str; 3] = [
    "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
    "SET statement_timeout = '60s'",
    "SET lock_timeout = '5s'",
];

/// 只读连接；没连上时保存原因。
pub struct Reader(Result<PgConnection, String>);

/// 把数据库错误写成说明，不带原文。
pub fn describe(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(error) => {
            let code = error.code().unwrap_or_default();
            let meaning = match code.as_ref() {
                "28P01" | "28000" => "用户名或口令不对，或服务器不允许这个用户连接",
                "3D000" => "库不存在",
                "42501" => "这个用户没有读取权限",
                "42P01" => "表不存在",
                "42703" => "列不存在",
                "53300" => "数据库连接数已满",
                "57014" => "查询超时",
                "55P03" => "等锁超时，可能有别的程序正在改表结构",
                _ => "数据库拒绝了请求",
            };
            format!("{meaning}（错误代码 {code}）")
        }
        sqlx::Error::Io(error) => format!("网络连接失败（{:?}）", error.kind()),
        sqlx::Error::Tls(_) => "加密连接失败".to_owned(),
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => {
            "数据格式与预期不符".to_owned()
        }
        _ => "数据库连接中断或协议出错".to_owned(),
    }
}

async fn open(options: &PgConnectOptions) -> Result<PgConnection, sqlx::Error> {
    let mut conn = PgConnection::connect_with(options).await?;
    for sql in SESSION {
        conn.execute(sql).await?;
    }
    Ok(conn)
}

impl Reader {
    /// 按部署配置连接；失败不报错，之后每项检查各自得到原因。
    pub async fn connect(settings: &Settings) -> Self {
        let options = match mp_db::connect_options(settings) {
            Ok(options) => options,
            Err(_) => {
                return Self(Err(
                    "数据库连接设置写错了，请检查 app.env 里 DB_POSTGRESQL_ 开头的几项与 DB_CONNECT_ARGS"
                        .into(),
                ));
            }
        };
        Self::open(&options).await
    }

    async fn open(options: &PgConnectOptions) -> Self {
        let mut conn = match tokio::time::timeout(CONNECT_TIMEOUT, open(options)).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(error)) => return Self(Err(format!("连不上数据库：{}", describe(&error)))),
            Err(_) => return Self(Err("连不上数据库：超过 15 秒没有回应".into())),
        };
        // 中间有连接代理时会话设置可能不生效；不能确认只读就不往下查。
        let read_only: Result<String, _> = sqlx::query_scalar("SHOW default_transaction_read_only")
            .fetch_one(&mut conn)
            .await;
        match read_only {
            Ok(value) if value == "on" => Self(Ok(conn)),
            _ => Self(Err("没能把数据库连接设为只读，为安全起见没有继续".into())),
        }
    }

    /// 开始一个只读事务。
    ///
    /// # Errors
    ///
    /// 没有连上数据库，或事务开不起来；返回说明。
    pub async fn begin(&mut self) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, String> {
        let conn = self.0.as_mut().map_err(|reason| reason.clone())?;
        conn.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await
            .map_err(|error| describe(&error))
    }

    /// 关闭连接。
    pub async fn close(self) {
        if let Ok(conn) = self.0 {
            let _ = conn.close().await;
        }
    }
}

/// 若干条系统配置。
pub struct Configs(HashMap<String, Option<Value>>);

impl Configs {
    /// 取一条；没有保存、是空值或读不懂时为 `null`，与正式运行相同。
    pub fn get(&self, key: &str) -> &Value {
        self.0
            .get(key)
            .and_then(Option::as_ref)
            .unwrap_or(&Value::Null)
    }

    /// 内容读不懂的配置（数据库接受而 Rust 版不接受的 JSON）记为需处理：正式运行会当作没有设置。
    pub fn report_broken(&self, item: &mut Item) {
        let mut broken: Vec<&str> = self
            .0
            .iter()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.as_str())
            .collect();
        broken.sort_unstable();
        for key in broken {
            item.action(
                format!("设置 {key} 保存的内容 Rust 版读不懂，会当作没有设置"),
                "在 Python 版里打开对应的设置页面，重新保存一次",
            );
        }
    }
}

/// 读取若干条系统配置。
///
/// # Errors
///
/// 查询失败。
pub async fn system_configs(
    conn: &mut PgConnection,
    keys: &[&str],
) -> Result<Configs, sqlx::Error> {
    let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
    // 同一个键有多行时与正式运行一样取最早的一行。
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT DISTINCT ON (key) key::text, value::text FROM public.systemconfig \
         WHERE key = ANY($1) ORDER BY key, id",
    )
    .bind(keys)
    .fetch_all(conn)
    .await?;
    let parse = |text: Option<String>| match text {
        None => Some(Value::Null),
        Some(text) => serde_json::from_str(&text).ok(),
    };
    Ok(Configs(
        rows.into_iter()
            .map(|(key, value)| (key, parse(value)))
            .collect(),
    ))
}

#[cfg(test)]
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

#[cfg(test)]
mod tests {
    use super::test_db::TestDb;
    use super::*;

    async fn code(conn: &mut PgConnection, sql: &'static str) -> String {
        let error = conn.execute(sql).await.expect_err(sql);
        let error = error.as_database_error().expect(sql);
        error.code().unwrap_or_default().into_owned()
    }

    /// 用能改库的管理账号连接，事务里外的写入也都要被数据库拒绝（25006 是「只读事务里不能写」）。
    #[tokio::test]
    async fn writes_are_rejected_by_the_database() {
        let db = TestDb::create("precheckro").await;
        let mut setup = db.connect().await;
        setup
            .execute("CREATE TABLE t (id int GENERATED BY DEFAULT AS IDENTITY); INSERT INTO t DEFAULT VALUES")
            .await
            .unwrap();
        let mut reader = Reader::open(&db.options()).await;
        for sql in [
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE t SET id = 2",
            "DELETE FROM t",
            "SELECT nextval('t_id_seq')",
            "CREATE TABLE u (id int)",
            "DROP TABLE t",
        ] {
            let mut tx = reader.begin().await.unwrap();
            assert_eq!(code(&mut tx, sql).await, "25006", "{sql}");
            tx.rollback().await.unwrap();
            let conn = reader.0.as_mut().ok().unwrap();
            assert_eq!(code(conn, sql).await, "25006", "{sql}");
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM t")
            .fetch_one(&mut setup)
            .await
            .unwrap();
        assert_eq!(count, 1);
        reader.close().await;
    }

    #[test]
    fn unreadable_settings_are_reported() {
        let configs = Configs(HashMap::from([
            ("A".to_owned(), None),
            ("B".to_owned(), Some(Value::Bool(true))),
        ]));
        assert!(configs.get("A").is_null() && configs.get("C").is_null());
        assert_eq!(configs.get("B"), &Value::Bool(true));
        let mut item = Item::new("x", "x");
        configs.report_broken(&mut item);
        assert_eq!(item.findings.len(), 1);
        assert!(item.findings[0].text.contains("设置 A "));
    }
}
