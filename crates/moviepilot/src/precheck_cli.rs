//! 命令行 `moviepilot precheck`（工单 #109）：从 Python 版切换前的只读检查，不需要服务正在运行。
//!
//! 与 `doctor` 不同，这里不初始化日志：配置和数据库驱动的日志可能带着连接信息。标准错误只会出现本文件里的固定文字，
//! 程序内部出错时也不打印原文。

use std::io::Write as _;
use std::process::ExitCode;
use std::time::Duration;

use mp_config::Environment;
use mp_precheck::Report;

const USAGE: &str = "\
用法：moviepilot precheck [选项]

从 Python 版切换到 Rust 版之前，检查数据库和设置能不能直接用。
只读：不改数据库，不写任何文件，不联网，也不连接下载器、媒体服务器和站点。
报告不会显示密码、Cookie、令牌等内容。

选项：
  --json      以 JSON 格式输出
  -h, --help  显示这段说明

退出码：
  0  全部通过
  1  全部查完，有「需处理」或「请人工看一眼」的地方
  2  检查没能跑完：有没查到的地方、被中断，或参数写错

使用方法见 docs/precheck.md。";

/// 没能跑完的退出码。
const INCOMPLETE: u8 = 2;

/// 解析参数：是否输出 JSON；`Ok(None)` 为显示帮助，`Err` 为用法错误。
fn parse(args: &[String]) -> Result<Option<bool>, ()> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return Ok(None);
    }
    match args {
        [] => Ok(Some(false)),
        [arg] if arg == "--json" => Ok(Some(true)),
        _ => Err(()),
    }
}

/// 执行 `moviepilot precheck …`；`args` 不含 `precheck` 本身。
pub fn main(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let args: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let json = match parse(&args) {
        Ok(Some(json)) => json,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(()) => {
            eprintln!("{USAGE}");
            return ExitCode::from(INCOMPLETE);
        }
    };
    // 默认的崩溃信息会带上出错时的数据。
    std::panic::set_hook(Box::new(|_| {
        eprintln!("检查过程中程序出错，出错的那一项没有结果");
    }));
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        eprintln!("检查没能开始：创建异步运行时失败");
        return ExitCode::from(INCOMPLETE);
    };
    let report = runtime.block_on(async {
        // 放进单独的任务，等中断信号时才不会被耗时的检查挡住。
        let checking = tokio::spawn(mp_precheck::run(Environment::from_process()));
        tokio::select! {
            report = checking => report.ok(),
            () = crate::doctor_cli::interrupted() => None,
        }
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    let Some(report) = report else {
        eprintln!("检查被中断或程序出错，没有结果");
        return ExitCode::from(INCOMPLETE);
    };
    if writeln!(std::io::stdout(), "{}", render(&report, json)).is_err() {
        return ExitCode::from(INCOMPLETE);
    }
    ExitCode::from(report.exit_code())
}

fn render(report: &Report, json: bool) -> String {
    if json {
        format!("{:#}", report.to_json())
    } else {
        report.to_text().trim_end().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_parsed_strictly() {
        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            super::parse(&args)
        };
        assert_eq!(parse(&[]), Ok(Some(false)));
        assert_eq!(parse(&["--json"]), Ok(Some(true)));
        assert_eq!(parse(&["--jsn", "--help"]), Ok(None));
        assert_eq!(parse(&["--jsn"]), Err(()));
        assert_eq!(parse(&["--json", "--fix"]), Err(()));
    }
}
