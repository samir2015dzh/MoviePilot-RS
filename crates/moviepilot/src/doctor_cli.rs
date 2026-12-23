//! 命令行 `moviepilot doctor`（工单 #93；Python `app/cli.py` 的 `doctor`）：离线自检，不需要服务正在运行。
//!
//! 默认只读：不连接数据库（`--deep` 只探测它的 TCP 端口），不启动服务。`--fix` 执行安全修复，目前只有写入
//! `API_TOKEN`。读取配置本身与正式服务相同，会创建配置目录并回写自动修正的值，Python 也是如此。
//!
//! 报告写标准输出，日志写标准错误，不写文件。退出码：报告失败为 2，其余为 0；参数错误为 2，无法读取配置为 1。

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use mp_api::operations::RestartControl as _;
use mp_config::Settings;
use mp_diagnosis::doctor::{Doctor, DoctorPorts};
use mp_maintenance::StopSignal;
use mp_maintenance::backup::{DatabaseBackupService, SystemTools};
use sqlx::postgres::PgPoolOptions;

use crate::restart::ManagedRestart;

const USAGE: &str = "\
用法：moviepilot doctor [选项]

离线诊断本地 MoviePilot 运行环境。

选项：
  --json  以 JSON 格式输出
  --fix   执行安全修复
  --deep  执行可能较慢的深度检查";

/// 命令行选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Options {
    json: bool,
    fix: bool,
    deep: bool,
}

/// 解析参数；`Ok(None)` 为显示帮助，`Err` 为用法错误。
fn parse(args: &[String]) -> Result<Option<Options>, ()> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return Ok(None);
    }
    let mut options = Options::default();
    for arg in args {
        match arg.as_str() {
            "--json" => options.json = true,
            "--fix" => options.fix = true,
            "--deep" => options.deep = true,
            _ => return Err(()),
        }
    }
    Ok(Some(options))
}

/// 执行 `moviepilot doctor …`；`args` 不含 `doctor` 本身。
pub fn main(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let args: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let options = match parse(&args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(()) => {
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
        let settings = Settings::load().map_err(|error| error.to_string())?;
        run(options, settings).await
    });
    // 卡在磁盘上的检查无法取消，不等它们。
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok((output, code)) => {
            // 输出给已关闭的管道（如 `| head`）时不报错。
            let _ = writeln!(std::io::stdout(), "{output}");
            ExitCode::from(code)
        }
        Err(message) => {
            eprintln!("错误：{message}");
            ExitCode::FAILURE
        }
    }
}

/// 自检，返回输出内容与退出码。
async fn run(options: Options, settings: Settings) -> Result<(String, u8), String> {
    // 校验备份不需要连上数据库，连接池只是备份服务的依赖。
    let database = mp_db::connect_options(&settings).map_err(|error| error.to_string())?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(database);
    let settings = Arc::new(RwLock::new(settings));
    let version = mp_api::catalog::app_version();
    let stop = StopSignal::default();
    let backups =
        DatabaseBackupService::from_settings(&settings, pool.clone(), version, stop.clone());
    let mut ports = DoctorPorts::new(
        settings,
        version,
        Arc::new(backups),
        Arc::new(SystemTools::new(stop.clone())),
    );
    let variable = |name: &str| std::env::var(name).ok();
    ports.restart_managed = ManagedRestart::new(variable).can_restart();
    let doctor = Doctor::new(ports);
    let checking = async {
        if options.fix {
            Some(Arc::new(doctor.run_fixing(options.deep).await))
        } else {
            doctor.run(options.deep).await
        }
    };
    let report = tokio::select! {
        report = checking => report.ok_or("自检意外中止")?,
        () = interrupted() => {
            // 结束正在校验备份的子进程。
            stop.stop();
            return Err("已中断".to_owned());
        }
    };
    let output = if options.json {
        serde_json::to_string_pretty(&report.to_json(true)).map_err(|error| error.to_string())?
    } else {
        report.to_text()
    };
    Ok((output, report.exit_code()))
}

/// 等到中断或结束信号。
pub async fn interrupted() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut terminate) = signal(SignalKind::terminate()) else {
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(test)]
mod tests;
