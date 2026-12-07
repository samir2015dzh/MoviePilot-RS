//! 按部署配置构建 PostgreSQL 连接选项与连接池（对应 Python 版 `app/db/engine.py`）。
//!
//! Python 版有同步引擎（QueuePool，业务读写的主力）和按事件循环池化的异步引擎两套连接池；
//! Rust 版只有一个异步连接池，参数取同步引擎的配置：
//!
//! | Python | Rust |
//! |---|---|
//! | `DB_POSTGRESQL_URL()` 交给 psycopg2 | 同一个连接串交给 sqlx 解析：主机、端口、库名、用户、密码；主机以 `/` 开头时走 Unix socket（`?host=目录&port=端口`）。连接串里没有的项与 libpq 一样读 `PG*` 环境变量与 `~/.pgpass` |
//! | `pool_size + max_overflow`（`QueuePool`） | `max_connections`，不预建空闲连接 |
//! | `DB_POOL_TYPE=NullPool` | `max_connections` 取 Python `connection_budget` 的同步上限（`CONF.threadpool` + 数据库 worker 4），空闲 1 秒即关闭 |
//! | `pool_timeout` | `acquire_timeout`（含建连时间，至少 1 秒） |
//! | `pool_recycle` | `max_lifetime`（≤ 0 时不限） |
//! | `pool_pre_ping` | `test_before_acquire` |
//! | `echo` | 语句日志 INFO；关闭时不记语句（慢语句告警保留 sqlx 默认） |
//! | `connect_args` | 支持 `sslmode`、`sslrootcert`、`sslcert`、`sslkey`、`application_name`、`statement_cache_size`（asyncpg 名，对应语句缓存容量），其余忽略并告警 |
//!
//! 会话参数：Python 版不设应用名、时区等会话参数，Rust 版同样不设应用名（可用 `PGAPPNAME`
//! 或 `DB_CONNECT_ARGS.application_name`），也不发 `extra_float_digits`，取服务端默认。
//!
//! 已知差异：sqlx 建连时固定发送 `TimeZone=UTC`（以及 `DateStyle=ISO, MDY`、
//! `client_encoding=UTF8`），Python 版继承服务端默认时区。Python 版目前没有依赖会话时区的
//! SQL（不用 `now()`、`CURRENT_TIMESTAMP`、`timestamptz`），时间都由应用生成后写入，
//! 所以不影响写入结果；后续写 SQL 时不要依赖会话时区。

use std::fmt::Write as _;
use std::str::FromStr;
use std::time::Duration;

use log::LevelFilter;
use mp_config::Settings;
use serde_json::Value;
use sqlx::ConnectOptions;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use tracing::{info, warn};

use crate::DbError;

/// Python `app/db/worker.py` 的 `DATABASE_WORKER_MAX_WORKERS`，`NullPool` 时计入连接上限。
const DATABASE_WORKER_MAX_WORKERS: i64 = 4;

/// `NullPool` 下空闲连接的保留时间。
const NULL_POOL_IDLE: Duration = Duration::from_secs(1);

/// 按配置构建连接选项（不连接）。
pub fn connect_options(settings: &Settings) -> Result<PgConnectOptions, DbError> {
    let url = connection_url(settings);
    // 解析错误只含原因，不回显连接串（其中有密码）。
    let mut options = PgConnectOptions::from_str(&url).map_err(|e| {
        DbError::Config(format!(
            "无法解析 PostgreSQL 连接 {}：{e}",
            settings.db_postgresql_target()
        ))
    })?;
    for (key, value) in &settings.db_connect_args {
        options = apply_connect_arg(options, key, value)?;
    }
    let statements = if settings.db_echo {
        LevelFilter::Info
    } else {
        LevelFilter::Off
    };
    Ok(options.extra_float_digits(None).log_statements(statements))
}

/// 交给 sqlx 解析的连接串。
///
/// TCP 时就是 Python 的 `DB_POSTGRESQL_URL()`。Unix socket 时 Python 的连接串形如
/// `postgresql://用户:密码@/库?host=目录&port=端口`，sqlx 用的 URL 解析器不接受「有用户信息
/// 却没有主机」，所以把用户和密码也移到查询参数里（`postgresql:///库?host=…&port=…&user=…&password=…`），
/// 解析结果相同。
fn connection_url(settings: &Settings) -> String {
    if !settings.db_postgresql_socket_mode() {
        return settings.db_postgresql_url(None);
    }
    let mut url = format!(
        "postgresql:///{}?host={}",
        quote(&settings.db_postgresql_database),
        quote(&settings.db_postgresql_host)
    );
    let mut param = |name: &str, value: &str| {
        if !value.is_empty() {
            let _ = write!(url, "&{name}={}", quote(value));
        }
    };
    param("port", &settings.db_postgresql_port);
    param("user", &settings.db_postgresql_username);
    param("password", &settings.db_postgresql_password);
    url
}

/// 百分号编码，除 RFC 3986 非保留字符外全部编码（同 Python `quote(safe="")`）。
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn apply_connect_arg(
    options: PgConnectOptions,
    key: &str,
    value: &Value,
) -> Result<PgConnectOptions, DbError> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => {
            return Err(DbError::Config(format!(
                "DB_CONNECT_ARGS.{key} 必须是字符串或数字"
            )));
        }
    };
    let invalid =
        |e: &dyn std::fmt::Display| DbError::Config(format!("DB_CONNECT_ARGS.{key}：{e}"));
    Ok(match key {
        "sslmode" => options.ssl_mode(text.parse::<PgSslMode>().map_err(|e| invalid(&e))?),
        "sslrootcert" => options.ssl_root_cert(text),
        "sslcert" => options.ssl_client_cert(text),
        "sslkey" => options.ssl_client_key(text),
        "application_name" => options.application_name(&text),
        "statement_cache_size" => {
            options.statement_cache_capacity(text.parse::<usize>().map_err(|e| invalid(&e))?)
        }
        _ => {
            warn!("DB_CONNECT_ARGS.{key} 在 Rust 版中不支持，已忽略");
            options
        }
    })
}

/// 按配置构建连接池参数（与 Python 同步引擎对应，见模块说明）。
#[must_use]
pub fn pool_options(settings: &Settings) -> PgPoolOptions {
    let null_pool = settings.db_pool_type == "NullPool";
    let max = if null_pool {
        settings
            .conf()
            .threadpool
            .saturating_add(DATABASE_WORKER_MAX_WORKERS)
    } else {
        settings
            .db_postgresql_pool_size
            .max(0)
            .saturating_add(settings.db_postgresql_max_overflow.max(0))
    };
    let max = u32::try_from(max.max(1)).unwrap_or(u32::MAX);
    let acquire_timeout = u64::try_from(settings.db_pool_timeout).unwrap_or(0).max(1);
    let max_lifetime = u64::try_from(settings.db_pool_recycle)
        .ok()
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs);
    let options = PgPoolOptions::new()
        .max_connections(max)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(acquire_timeout))
        .max_lifetime(max_lifetime)
        .test_before_acquire(settings.db_pool_pre_ping);
    if null_pool {
        options.idle_timeout(NULL_POOL_IDLE)
    } else {
        options
    }
}

/// 按配置创建连接池，并先建立一条连接确认数据库可达。
pub async fn connect(settings: &Settings) -> Result<PgPool, DbError> {
    let target = format!(
        "{}/{}",
        settings.db_postgresql_target(),
        settings.db_postgresql_database
    );
    let pool = pool_options(settings)
        .connect_with(connect_options(settings)?)
        .await
        .map_err(|source| DbError::Connect {
            target: target.clone(),
            source,
        })?;
    info!("PostgreSQL 已连接：{target}");
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use mp_config::Environment;

    use super::*;

    struct Sandbox(PathBuf);

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sandboxed(extra: &[(&str, &str)]) -> (Sandbox, Settings) {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mp-db-connect-{}-{n}", std::process::id()));
        let mut vars = vec![
            ("CONFIG_DIR".to_owned(), root.display().to_string()),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ];
        vars.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let settings = Settings::load_with(Environment::new(vars), Vec::new()).unwrap();
        (Sandbox(root), settings)
    }

    #[test]
    fn tcp_options_follow_settings() {
        let (_dir, settings) = sandboxed(&[
            ("DB_POSTGRESQL_HOST", "db.example"),
            ("DB_POSTGRESQL_PORT", "6543"),
            ("DB_POSTGRESQL_DATABASE", "mp db"),
            ("DB_POSTGRESQL_USERNAME", "user@x"),
            ("DB_POSTGRESQL_PASSWORD", "p@ss:/w d%"),
        ]);
        let options = connect_options(&settings).unwrap();
        assert_eq!(options.get_host(), "db.example");
        assert_eq!(options.get_port(), 6543);
        assert_eq!(options.get_database(), Some("mp db"));
        assert_eq!(options.get_username(), "user@x");
        assert!(options.get_socket().is_none());
        // 密码没有 getter，经 URL 往返确认百分号编码被正确解开。
        let url = options.to_url_lossy();
        assert_eq!(percent_decode(url.password().unwrap()), "p@ss:/w d%");
    }

    fn percent_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn socket_mode_uses_directory_and_port() {
        let (_dir, settings) = sandboxed(&[
            ("DB_POSTGRESQL_HOST", "/var/run/postgresql"),
            ("DB_POSTGRESQL_PORT", "55432"),
            ("DB_POSTGRESQL_DATABASE", "mp db"),
            ("DB_POSTGRESQL_USERNAME", "us er"),
            ("DB_POSTGRESQL_PASSWORD", "p+w&x=%"),
        ]);
        let options = connect_options(&settings).unwrap();
        assert_eq!(
            options.get_socket().map(PathBuf::as_path),
            Some(Path::new("/var/run/postgresql"))
        );
        assert_eq!(options.get_port(), 55432);
        assert_eq!(options.get_database(), Some("mp db"));
        assert_eq!(options.get_username(), "us er");
        let url = options.to_url_lossy();
        assert_eq!(percent_decode(url.password().unwrap()), "p+w&x=%");
    }

    #[test]
    fn invalid_port_is_rejected_without_echoing_password() {
        let (_dir, settings) = sandboxed(&[
            ("DB_POSTGRESQL_PORT", "54x"),
            ("DB_POSTGRESQL_PASSWORD", "topsecret"),
        ]);
        let message = connect_options(&settings).unwrap_err().to_string();
        assert!(message.contains("localhost:54x"), "{message}");
        assert!(!message.contains("topsecret"), "{message}");
    }

    #[test]
    fn connect_args_are_mapped() {
        let (_dir, settings) = sandboxed(&[(
            "DB_CONNECT_ARGS",
            r#"{"sslmode": "require", "application_name": "mp", "statement_cache_size": 0, "unknown": 1}"#,
        )]);
        let options = connect_options(&settings).unwrap();
        assert!(matches!(options.get_ssl_mode(), PgSslMode::Require));
        assert_eq!(options.get_application_name(), Some("mp"));

        let (_dir, settings) = sandboxed(&[("DB_CONNECT_ARGS", r#"{"sslmode": "bogus"}"#)]);
        assert!(connect_options(&settings).is_err());
    }

    #[test]
    fn queue_pool_matches_python_sync_engine() {
        let (_dir, settings) = sandboxed(&[]);
        let pool = pool_options(&settings);
        assert_eq!(pool.get_max_connections(), 60);
        assert_eq!(pool.get_min_connections(), 0);
        assert_eq!(pool.get_acquire_timeout(), Duration::from_secs(30));
        assert_eq!(pool.get_max_lifetime(), Some(Duration::from_mins(5)));
        assert!(pool.get_test_before_acquire());

        let (_dir, settings) = sandboxed(&[
            ("DB_POSTGRESQL_POOL_SIZE", "3"),
            ("DB_POSTGRESQL_MAX_OVERFLOW", "-1"),
            ("DB_POOL_RECYCLE", "-1"),
            ("DB_POOL_PRE_PING", "false"),
            ("DB_POOL_TIMEOUT", "0"),
        ]);
        let pool = pool_options(&settings);
        assert_eq!(pool.get_max_connections(), 3);
        assert_eq!(pool.get_max_lifetime(), None);
        assert!(!pool.get_test_before_acquire());
        assert_eq!(pool.get_acquire_timeout(), Duration::from_secs(1));
    }

    #[test]
    fn null_pool_uses_python_connection_budget() {
        let (_dir, settings) = sandboxed(&[("DB_POOL_TYPE", "NullPool")]);
        let pool = pool_options(&settings);
        assert_eq!(pool.get_max_connections(), 54);
        assert_eq!(pool.get_idle_timeout(), Some(NULL_POOL_IDLE));

        let (_dir, settings) =
            sandboxed(&[("DB_POOL_TYPE", "NullPool"), ("BIG_MEMORY_MODE", "true")]);
        assert_eq!(pool_options(&settings).get_max_connections(), 104);
    }
}
