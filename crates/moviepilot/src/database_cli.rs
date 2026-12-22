//! 命令行 `moviepilot database`（工单 #94；Python `app/cli.py` 的 `database` 命令组）：创建、列举、校验和离线还原
//! 数据库备份。
//!
//! 只连接数据库，不接管结构版本，也不启动其他服务。结果写标准输出，错误与日志写标准错误；日志不写文件，免得与正在
//! 运行的服务同时轮转。按 Ctrl-C 或收到 SIGTERM 时结束工具子进程并清掉临时文件。

use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use mp_config::Settings;
use mp_maintenance::StopSignal;
use mp_maintenance::backup::{BackupArtifact, DatabaseBackupService};
use sqlx::postgres::PgPoolOptions;
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str = "\
用法：moviepilot database <命令>

命令：
  backup                    创建并验证一个在线数据库备份
  list                      列出备份目录中的正式数据库备份文件
  verify <文件名>             重新校验一个数据库备份
  restore <文件名> --confirm  在 MoviePilot 停止运行时还原一个数据库备份（覆盖当前数据库）";
const HEADER: &str = "name\tdb_type\tcreated_at\tsize\tpath";

/// 解析后的命令。
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Backup,
    List,
    Verify(String),
    Restore { name: String, confirm: bool },
}

/// 解析参数；`None` 为用法错误。
fn parse(args: &[String]) -> Option<Command> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.iter().any(|arg| matches!(*arg, "-h" | "--help")) {
        return Some(Command::Help);
    }
    match args.as_slice() {
        ["backup"] => Some(Command::Backup),
        ["list"] => Some(Command::List),
        ["verify", name] if !name.starts_with('-') => Some(Command::Verify((*name).to_owned())),
        ["restore", rest @ ..] => {
            let confirm = rest.contains(&"--confirm");
            let names: Vec<&&str> = rest.iter().filter(|arg| **arg != "--confirm").collect();
            match names.as_slice() {
                [name] if !name.starts_with('-') => Some(Command::Restore {
                    name: (**name).to_owned(),
                    confirm,
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// 执行 `moviepilot database …`；`args` 不含 `database` 本身。
pub fn main(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let args: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let command = match parse(&args) {
        Some(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(command) => command,
        None => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let _log = mp_log::init();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("错误：异步运行时创建失败：{error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async {
        let stop = StopSignal::default();
        tokio::spawn(raise_on_signal(stop.clone()));
        let settings = Settings::load().map_err(|error| error.to_string())?;
        run(command, settings, stop).await
    });
    match result {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("错误：{message}");
            ExitCode::FAILURE
        }
    }
}

async fn raise_on_signal(stop: StopSignal) {
    let Ok(mut terminate) = signal(SignalKind::terminate()) else {
        let _ = tokio::signal::ctrl_c().await;
        stop.stop();
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    stop.stop();
}

/// 执行命令，返回标准输出的内容或错误说明。
async fn run(command: Command, settings: Settings, stop: StopSignal) -> Result<String, String> {
    if matches!(command, Command::Restore { confirm: false, .. }) {
        return Err("离线还原必须使用 --confirm 明确确认".to_owned());
    }
    // 列举与校验不需要连上数据库；其余命令连不上时由连接错误说明原因。
    let options = mp_db::connect_options(&settings).map_err(|error| error.to_string())?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(options);
    let settings = Arc::new(RwLock::new(settings));
    let version = mp_api::catalog::app_version();
    let service = DatabaseBackupService::from_settings(&settings, pool.clone(), version, stop);
    let result = execute(command, &service).await;
    pool.close().await;
    result
}

async fn execute(command: Command, service: &DatabaseBackupService) -> Result<String, String> {
    match command {
        Command::Help => Ok(USAGE.to_owned()),
        Command::Backup => {
            let artifact = service
                .create()
                .await
                .map_err(|error| format!("数据库备份失败：{error}"))?;
            Ok(format!("{HEADER}\n{}", row(&artifact)))
        }
        Command::List => {
            let artifacts = service
                .list()
                .await
                .map_err(|error| format!("数据库备份列表读取失败：{error}"))?;
            if artifacts.is_empty() {
                return Ok("暂无数据库备份".to_owned());
            }
            let rows: Vec<String> = artifacts.iter().map(row).collect();
            Ok(format!("{HEADER}\n{}", rows.join("\n")))
        }
        Command::Verify(name) => {
            let check = service
                .verify(&name)
                .await
                .map_err(|error| format!("数据库备份校验失败：{error}"))?;
            if check.valid {
                return Ok(format!(
                    "数据库备份校验通过：name={name} method={}",
                    check.method
                ));
            }
            let detail = check
                .detail
                .map(|detail| format!("：{detail}"))
                .unwrap_or_default();
            Err(format!("数据库备份校验未通过（{}）{detail}", check.method))
        }
        Command::Restore { name, .. } => service
            .restore(&name)
            .await
            .map(|artifact| format!("数据库还原完成：{}", artifact.name))
            .map_err(|error| format!("数据库还原失败：{error}")),
    }
}

fn row(artifact: &BackupArtifact) -> String {
    [
        artifact.name.clone(),
        artifact.db_type.clone(),
        artifact.created_at_text(),
        artifact.size.to_string(),
        artifact.path.display().to_string(),
    ]
    .join("\t")
}

#[cfg(test)]
mod tests;
