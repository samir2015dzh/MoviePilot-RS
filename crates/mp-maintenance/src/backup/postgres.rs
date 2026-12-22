//! 用 `pg_dump` 与 `pg_restore` 备份、校验和还原（Python `PostgreSQLBackupBackend`）。

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use mp_config::Settings;
use regex::Regex;
use sqlx::PgPool;

use super::BackupError;
use super::process::{ToolCommand, ToolOutput, ToolRunner};
use super::service::{BackupBackend, BackupCheck};
use crate::BoxFuture;

const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
const DUMP_TIMEOUT: Duration = Duration::from_hours(2);
const VERIFY_TIMEOUT: Duration = Duration::from_mins(10);
const RESTORE_TIMEOUT: Duration = Duration::from_hours(12);

const PG_DUMP: &str = "pg_dump";
const PG_RESTORE: &str = "pg_restore";

static CLIENT_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(PostgreSQL\)\s+([0-9]+)(?:\.|\s|$)").expect("固定正则"));

/// 客户端工具的连接参数，取自部署配置。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Connection {
    /// 主机或 Unix Socket 目录，空值时由客户端决定。
    pub host: String,
    /// 端口，空值时由客户端决定。
    pub port: String,
    /// 用户名。
    pub username: String,
    /// 库名。
    pub database: String,
    /// 口令，只经环境变量传给子进程。
    pub password: String,
    /// TLS 设置（`PGSSLMODE` 等），与应用自身连接一致。
    pub ssl: Vec<(&'static str, String)>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// 从部署配置读取；`DB_CONNECT_ARGS` 中的 TLS 项一并带上（Python 只读连接串里的 `sslmode`，而连接串从不含它，
    /// 要求 TLS 的部署会以默认方式连接）。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        let ssl = [
            ("sslmode", "PGSSLMODE"),
            ("sslrootcert", "PGSSLROOTCERT"),
            ("sslcert", "PGSSLCERT"),
            ("sslkey", "PGSSLKEY"),
        ]
        .into_iter()
        .filter_map(|(key, name)| {
            let value = settings.db_connect_args.get(key)?.as_str()?;
            (!value.is_empty()).then(|| (name, value.to_owned()))
        })
        .collect();
        Self {
            host: settings.db_postgresql_host.clone(),
            port: settings.db_postgresql_port.clone(),
            username: settings.db_postgresql_username.clone(),
            database: settings.db_postgresql_database.clone(),
            password: settings.db_postgresql_password.clone(),
            ssl,
        }
    }

    fn arguments(&self) -> Vec<OsString> {
        let mut arguments = vec![
            "--username".into(),
            (&self.username).into(),
            "--dbname".into(),
            (&self.database).into(),
        ];
        if !self.host.is_empty() {
            arguments.extend(["--host".into(), (&self.host).into()]);
        }
        if !self.port.is_empty() {
            arguments.extend(["--port".into(), (&self.port).into()]);
        }
        // 没有口令时直接失败，不在终端上等待输入。
        arguments.push("--no-password".into());
        arguments
    }

    fn redact(&self, text: &str) -> String {
        if self.password.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.password, "******")
        }
    }
}

/// 读取服务端主版本号；`None` 表示无法识别。
pub type ServerMajor =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Option<u32>, BackupError>> + Send + Sync>;

/// 经应用连接池读取服务端主版本号。
#[must_use]
pub fn server_major(pool: PgPool) -> ServerMajor {
    Arc::new(move || {
        let pool = pool.clone();
        Box::pin(async move {
            let number: String = sqlx::query_scalar("SHOW server_version_num")
                .fetch_one(&pool)
                .await
                .map_err(|e| BackupError::failed(format!("读取 PostgreSQL 服务端版本失败：{e}")))?;
            Ok(number.parse::<u32>().ok().map(|number| number / 10_000))
        })
    })
}

/// 管理活动 PostgreSQL 数据库的备份后端。
#[derive(Clone)]
pub struct PostgresBackup {
    connection: Connection,
    server_major: ServerMajor,
    tools: Arc<dyn ToolRunner>,
}

impl PostgresBackup {
    /// 以连接参数、服务端版本读取器和工具执行器创建。
    #[must_use]
    pub fn new(
        connection: Connection,
        server_major: ServerMajor,
        tools: Arc<dyn ToolRunner>,
    ) -> Self {
        Self {
            connection,
            server_major,
            tools,
        }
    }

    fn require_tool(&self, tool: &str) -> Result<PathBuf, BackupError> {
        self.tools.resolve(tool).ok_or_else(|| {
            BackupError::failed(format!(
                "未找到 {tool}，请安装与服务端同主版本或更高的 PostgreSQL client 并加入 PATH"
            ))
        })
    }

    /// 选择与服务端兼容的客户端（Python `_restore_compatible_tool`）：优先同主版本，再用 `PATH` 中的客户端，
    /// 拒绝已知不能还原的组合。`pg_dump` 不支持高于自己的服务端，提前给出明确提示（Python 等它执行失败）。
    async fn compatible_tool(&self, tool: &str) -> Result<PathBuf, BackupError> {
        let server = (self.server_major)()
            .await?
            .filter(|major| *major > 0)
            .ok_or_else(|| BackupError::failed("无法识别 PostgreSQL 服务端版本"))?;
        if let Some(path) = self
            .tools
            .resolve(&format!("/usr/lib/postgresql/{server}/bin/{tool}"))
        {
            return Ok(path);
        }
        let default = self.require_tool(tool)?;
        let output = self
            .run(
                &default,
                vec!["--version".into()],
                false,
                None,
                VERSION_TIMEOUT,
            )
            .await?;
        let client = CLIENT_VERSION
            .captures(&output.stdout)
            .and_then(|matched| matched[1].parse::<u32>().ok())
            .filter(|_| output.code == 0)
            .ok_or_else(|| BackupError::failed("无法识别 PostgreSQL 客户端版本"))?;
        // 17 起生成的还原脚本含旧服务端无法识别的 transaction_timeout 设置。
        if server < 17 && client >= 17 {
            // 镜像内的 16 客户端仍可用于 12 至 15 的宿主数据库。
            if (12..16).contains(&server)
                && let Some(path) = self
                    .tools
                    .resolve(&format!("/usr/lib/postgresql/16/bin/{tool}"))
            {
                return Ok(path);
            }
            return Err(BackupError::failed(format!(
                "PostgreSQL {client} 客户端无法直接还原到 PostgreSQL {server}，\
                 请安装 PostgreSQL {server} 客户端后重试"
            )));
        }
        if tool == PG_DUMP && client < server {
            return Err(BackupError::failed(format!(
                "PostgreSQL {client} 客户端版本低于 PostgreSQL {server} 服务端，无法备份，\
                 请安装与服务端同主版本或更高的 PostgreSQL client 并加入 PATH"
            )));
        }
        Ok(default)
    }

    /// 执行客户端；`connect` 为真时带上口令与 TLS 设置。
    async fn run(
        &self,
        program: &Path,
        args: Vec<OsString>,
        connect: bool,
        stdin: Option<File>,
        timeout: Duration,
    ) -> Result<ToolOutput, BackupError> {
        let mut env = Vec::new();
        // 错误文本要按英文识别。
        env.push(("LC_MESSAGES", "C".to_owned()));
        let mut env_remove = vec!["PGPASSWORD", "PGSSLMODE", "LC_ALL", "LANGUAGE"];
        if connect {
            if !self.connection.password.is_empty() {
                env.push(("PGPASSWORD", self.connection.password.clone()));
            }
            env.extend(self.connection.ssl.iter().cloned());
            if !self.connection.host.is_empty() {
                // 继承的 `PGHOSTADDR` 会让客户端连到与应用不同的服务器，还原时尤其危险。
                env_remove.push("PGHOSTADDR");
            }
        }
        self.tools
            .run(ToolCommand {
                program: program.to_owned(),
                args,
                env,
                env_remove,
                stdin,
                timeout,
            })
            .await
    }

    /// 失败时把客户端的错误输出（去掉口令）写入日志；返回给调用方的文本只有退出码。
    fn log_failure(&self, tool: &str, output: &ToolOutput) {
        let detail = self.connection.redact(output.stderr.trim());
        if !detail.is_empty() {
            tracing::error!("{tool} 退出码 {}：{detail}", output.code);
        }
    }
}

impl BackupBackend for PostgresBackup {
    fn db_type(&self) -> &'static str {
        "postgresql"
    }

    fn suffix(&self) -> &'static str {
        ".dump"
    }

    fn create<'a>(&'a self, destination: &'a Path) -> BoxFuture<'a, Result<(), BackupError>> {
        Box::pin(async move {
            let program = self.compatible_tool(PG_DUMP).await?;
            let mut args: Vec<OsString> = ["--format=custom", "--no-owner", "--no-acl", "--file"]
                .map(OsString::from)
                .into();
            args.push(destination.into());
            args.extend(self.connection.arguments());
            let output = self.run(&program, args, true, None, DUMP_TIMEOUT).await?;
            if output.code != 0 {
                self.log_failure(PG_DUMP, &output);
                return Err(BackupError::failed(format!(
                    "pg_dump 执行失败，退出码 {}",
                    output.code
                )));
            }
            let written = std::fs::symlink_metadata(destination)
                .is_ok_and(|meta| meta.is_file() && meta.len() > 0);
            if !written {
                return Err(BackupError::failed("pg_dump 未生成有效的备份文件"));
            }
            Ok(())
        })
    }

    fn verify(&self, artifact: File) -> BoxFuture<'_, Result<BackupCheck, BackupError>> {
        Box::pin(async move {
            let program = self.require_tool(PG_RESTORE)?;
            let output = self
                .run(
                    &program,
                    vec!["--list".into()],
                    false,
                    Some(artifact),
                    VERIFY_TIMEOUT,
                )
                .await?;
            let valid = output.code == 0 && !output.stdout.trim().is_empty();
            if !valid {
                self.log_failure(PG_RESTORE, &output);
            }
            Ok(BackupCheck {
                valid,
                method: "pg_restore --list".to_owned(),
                detail: (!valid).then(|| format!("pg_restore 退出码 {}", output.code)),
            })
        })
    }

    fn restore(&self, artifact: File) -> BoxFuture<'_, Result<(), BackupError>> {
        Box::pin(async move {
            let program = self.compatible_tool(PG_RESTORE).await?;
            let mut args: Vec<OsString> = [
                "--clean",
                "--if-exists",
                "--no-owner",
                "--no-acl",
                "--single-transaction",
                "--exit-on-error",
            ]
            .map(OsString::from)
            .into();
            args.extend(self.connection.arguments());
            let output = self
                .run(&program, args, true, Some(artifact), RESTORE_TIMEOUT)
                .await?;
            if output.code == 0 {
                return Ok(());
            }
            self.log_failure(PG_RESTORE, &output);
            if output.stderr.contains("unsupported version")
                && output.stderr.contains("file header")
            {
                return Err(BackupError::failed(
                    "当前 pg_restore 无法读取该归档格式，请先在独立空库验证归档转换或使用兼容版本的归档",
                ));
            }
            Err(BackupError::failed(format!(
                "pg_restore 执行失败，退出码 {}",
                output.code
            )))
        })
    }
}
