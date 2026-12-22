//! 各项检查。文字与标识照 Python `app/doctor/checks.py`，不同之处见 [`super`] 的说明。

use std::path::{Path, PathBuf};
use std::time::Duration;

use mp_config::{PyValue, Settings, py_strip};
use mp_maintenance::backup::{BackupAttempt, CheckedBackup};
use serde_json::{Map, Value, json};

use super::ModuleIssue;
use super::ports::client_host;
use super::report::{Finding, Severity, Status};

/// `API_TOKEN` 的最短长度。
const TOKEN_CHARS: usize = 16;
const DB_TYPE: &str = "postgresql";

/// 程序、配置与日志目录。
pub(super) fn runtime_paths(settings: &Settings, executable: &Path) -> Finding {
    let [root, config, log] = [
        settings.root_path(),
        settings.config_path(),
        settings.log_path(),
    ]
    .map(|path| path.display().to_string());
    let executable = executable.display().to_string();
    Finding::ok(
        "runtime.paths",
        "运行路径已识别",
        format!("程序目录：{root}；配置目录：{config}；日志目录：{log}；程序文件：{executable}"),
        "如需切换配置目录，请使用 CONFIG_DIR。",
    )
    .context(json!({
        "root_path": root,
        "config_path": config,
        "log_path": log,
        "executable": executable,
    }))
}

/// `API_TOKEN`、端口与代理格式。
pub(super) fn config(settings: &Settings, fix: Option<&mut Settings>) -> Vec<Finding> {
    let mut out = vec![api_token(settings, fix)];
    let (port, nginx) = (settings.port, settings.nginx_port);
    out.push(if port == nginx {
        Finding::error(
            "config.port_same",
            "前后端端口冲突",
            format!("PORT 与 NGINX_PORT 都设置为 {port}。"),
            "将 PORT 或 NGINX_PORT 调整为不同端口后重启服务。",
        )
    } else {
        Finding::ok(
            "config.ports",
            "前后端端口配置不同",
            format!("后端端口 PORT={port}；前端端口 NGINX_PORT={nginx}。"),
            "无需处理。",
        )
    });
    let proxy = py_strip(settings.proxy_host.as_deref().unwrap_or(""));
    let lower = proxy.to_lowercase();
    let schemes = ["http://", "https://", "socks5://", "socks5h://"];
    if !proxy.is_empty() && !schemes.iter().any(|scheme| lower.starts_with(scheme)) {
        // 没有协议时，账号与口令同样可能写在 `@` 前面。
        let shown = proxy
            .rsplit_once('@')
            .map_or_else(|| proxy.to_owned(), |(_, host)| format!("***@{host}"));
        out.push(Finding::warn(
            "config.proxy_format",
            "代理地址格式可能不完整",
            format!(
                "PROXY_HOST={shown} 未包含 http:// 或 https:// 或 socks5:// 或 socks5h:// 前缀。"
            ),
            "如果外部访问异常，请把 PROXY_HOST 调整为完整 URL。",
        ));
    }
    out
}

/// 有意差异：Python 修复空令牌时把空值原样写回，却报告为已修复；这里与过短的令牌一样，换成随机生成的安全值。
fn api_token(settings: &Settings, fix: Option<&mut Settings>) -> Finding {
    let token = py_strip(settings.api_token.as_deref().unwrap_or(""));
    if token.chars().count() >= TOKEN_CHARS {
        return Finding::ok(
            "config.api_token",
            "API_TOKEN 已配置",
            "API_TOKEN 长度满足本地工具和后端鉴权要求，报告不会输出 token 原文。",
            "无需处理。",
        );
    }
    let fixable = settings.environment().var("API_TOKEN").is_none();
    let mut detail =
        "API_TOKEN 未设置或长度小于 16 个字符，后端鉴权和本地工具调用可能不可用。".to_owned();
    let mut fixed = false;
    if fixable && let Some(settings) = fix {
        // 设置更新只替换过短的值，空值按没有设置处理，因此换成一个过短的值交给它。
        let token = if token.is_empty() { "-" } else { token };
        let result = settings.update_setting("API_TOKEN", &PyValue::str(token));
        fixed = result.success == Some(true);
        if !result.message.is_empty() {
            detail = format!("{detail} {}", result.message);
        }
    }
    let level = if fixed {
        (Severity::Info, Status::Fixed)
    } else {
        (Severity::Error, Status::Failed)
    };
    let mut finding = Finding::new(
        "config.api_token_invalid",
        level,
        "API_TOKEN 不可用",
        detail,
        "执行 `moviepilot doctor --fix` 自动生成安全 token，或在 app.env 里设置 API_TOKEN。",
    );
    finding.fixable = fixable;
    finding.fixed = fixed;
    finding
}

/// 本版本只有一个进程，`API_WORKERS` 不起作用。
pub(super) fn process_topology(settings: &Settings) -> Finding {
    let workers = settings.api_workers;
    let context = json!({"api_workers": workers, "safe_mode": settings.moviepilot_safe_mode});
    if workers == 1 {
        return Finding::ok(
            "startup.process_topology",
            "进程拓扑受支持",
            "本版本固定单进程运行，后台任务只会启动一份。",
            "无需处理。",
        )
        .context(context);
    }
    Finding::warn(
        "startup.process_topology",
        "API_WORKERS 不起作用",
        format!("API_WORKERS={workers}，但本版本固定单进程运行，后台任务只会启动一份。"),
        "可以删除 API_WORKERS 或改回 1。",
    )
    .advisory()
    .context(context)
}

/// 本版本没有安全模式。
pub(super) fn safe_mode(settings: &Settings) -> Finding {
    if settings.moviepilot_safe_mode {
        return Finding::warn(
            "startup.safe_mode",
            "安全模式不起作用",
            "设置了 MOVIEPILOT_SAFE_MODE，但本版本不运行插件，也没有安全模式，调度与监控照常启动。",
            "可以移除 MOVIEPILOT_SAFE_MODE。",
        )
        .advisory();
    }
    Finding::ok(
        "startup.safe_mode_off",
        "安全模式未启用",
        "本次运行会按正常流程启动后台任务。",
        "无需处理。",
    )
}

/// 数据库配置是否完整；完整时返回 `None`。
pub(super) fn database_config(settings: &Settings) -> Option<Finding> {
    let missing: Vec<&str> = [
        ("DB_POSTGRESQL_HOST", &settings.db_postgresql_host),
        ("DB_POSTGRESQL_DATABASE", &settings.db_postgresql_database),
        ("DB_POSTGRESQL_USERNAME", &settings.db_postgresql_username),
    ]
    .into_iter()
    .filter(|(_, value)| py_strip(value).is_empty())
    .map(|(name, _)| name)
    .collect();
    (!missing.is_empty()).then(|| {
        Finding::error(
            "database.postgresql_config_incomplete",
            "PostgreSQL 配置不完整",
            format!("缺少配置：{}。", missing.join(", ")),
            "补齐 PostgreSQL 主机、库名和用户名后重启。",
        )
        .context(json!({"missing": missing}))
    })
}

/// 数据库连通性；默认不连接，深度检查只建立 TCP 连接，不登录。
pub(super) async fn database_connection(settings: &Settings, deep: bool) -> Finding {
    if !deep {
        return Finding::skipped(
            "database.postgresql_config",
            "PostgreSQL 配置已具备基本字段",
            "默认离线模式不主动连接 PostgreSQL；可使用 `moviepilot doctor --deep` 做 TCP 连通性探测。",
            "如启动日志提示数据库连接失败，请检查 PostgreSQL 服务、网络和账号权限。",
        );
    }
    let port = settings.db_postgresql_port.as_str();
    if settings.db_postgresql_socket_mode() || port.is_empty() {
        return Finding::skipped(
            "database.postgresql_deep_skipped",
            "PostgreSQL 深度探测已跳过",
            "当前使用 Unix Socket 或未配置 TCP 端口，doctor 不直接打开数据库连接。",
            "如需验证账号权限，请使用 PostgreSQL 客户端在宿主环境单独测试。",
        );
    }
    let target = settings.db_postgresql_target();
    let recommendation = "不可连接时请检查数据库服务、容器网络、端口映射和防火墙。";
    match connect(&settings.db_postgresql_host, port).await {
        Ok(()) => Finding::ok(
            "database.postgresql_tcp",
            "PostgreSQL TCP 端口可连接",
            target,
            recommendation,
        ),
        Err(error) => Finding::error(
            "database.postgresql_tcp",
            "PostgreSQL TCP 端口不可连接",
            format!("{target} {error}"),
            recommendation,
        ),
    }
}

async fn connect(host: &str, port: &str) -> Result<(), String> {
    let port: u16 = py_strip(port)
        .parse()
        .map_err(|_| "端口不是有效的数字".to_owned())?;
    let host = client_host(host);
    let connecting = tokio::net::TcpStream::connect((host.as_str(), port));
    match tokio::time::timeout(Duration::from_secs(2), connecting).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(io_error(&error)),
        Err(_) => Err("timed out".to_owned()),
    }
}

/// Python `str(OSError)` 的写法。
fn io_error(error: &std::io::Error) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => {
            let suffix = format!(" (os error {code})");
            format!(
                "[Errno {code}] {}",
                text.strip_suffix(&suffix).unwrap_or(&text)
            )
        }
        None => text,
    }
}

/// 备份的校验结果。
pub(super) fn backups(checked: &[CheckedBackup], mismatched: &[String]) -> Finding {
    const ID: &str = "database.backup_recovery";
    if checked.is_empty() && mismatched.is_empty() {
        return Finding::skipped(
            ID,
            "未找到受管数据库备份",
            format!("当前数据库类型为 {DB_TYPE}，备份目录中没有正式备份文件。"),
            "可执行 `moviepilot database backup` 创建一次可校验备份。",
        )
        .advisory()
        .context(json!({"db_type": DB_TYPE, "backups": []}));
    }
    if checked.is_empty() {
        return Finding::warn(
            ID,
            "没有匹配当前数据库类型的备份",
            format!(
                "当前数据库类型为 {DB_TYPE}，仅找到其他类型备份：{}。",
                mismatched.join(", ")
            ),
            "其他类型备份无法还原到 PostgreSQL，请执行 `moviepilot database backup` 创建当前类型备份。",
        )
        .advisory()
        .context(json!({"db_type": DB_TYPE, "backups": [], "mismatched": mismatched}));
    }
    let items: Vec<Value> = checked
        .iter()
        .map(|backup| {
            let check = &backup.check;
            let size = (check.method != "unavailable").then_some(backup.artifact.size);
            json!({
                "name": backup.artifact.name,
                "db_type": DB_TYPE,
                "size": size,
                "valid": check.valid,
                "method": check.method,
                "detail": check.detail,
            })
        })
        .collect();
    let mut context = json!({"db_type": DB_TYPE, "backups": items, "mismatched": mismatched});
    let total = checked.len();
    let mut valid = checked.iter().filter(|backup| backup.check.valid);
    if let Some(newest) = valid.next() {
        let command = format!(
            "moviepilot database restore {} --confirm",
            newest.artifact.name
        );
        context["restore_command"] = command.clone().into();
        let usable = valid.count() + 1;
        return Finding::ok(
            ID,
            "存在可还原的数据库备份",
            format!("已校验 {total} 个 {DB_TYPE} 备份，其中 {usable} 个可用。"),
            &format!("需要恢复时先停止 MoviePilot，再执行 `{command}`。"),
        )
        .context(context);
    }
    let failures: Vec<String> = checked
        .iter()
        .map(|backup| {
            let detail = backup.check.detail.as_deref();
            let detail = detail.filter(|text| !text.is_empty());
            let reason = detail.unwrap_or(&backup.check.method);
            format!("{}: {reason}", backup.artifact.name)
        })
        .collect();
    Finding::error(
        ID,
        "数据库备份均未通过校验",
        format!(
            "已检查 {total} 个 {DB_TYPE} 备份，没有可直接还原的文件。校验结果：{}",
            failures.join("; ")
        ),
        "根据校验详情处理备份文件或 PostgreSQL client，再重新运行 doctor。",
    )
    .advisory()
    .context(context)
}

/// 备份目录读不出来。
pub(super) fn backups_unreadable(error: &str) -> Finding {
    Finding::error(
        "database.backup_recovery",
        "数据库备份目录无法读取",
        error,
        "检查数据库备份目录是否存在且当前用户具有读取权限。",
    )
    .context(json!({"db_type": DB_TYPE}))
}

/// 在附加信息里写上本进程最近一次备份的时间与结果。
pub(super) fn with_last_attempt(mut finding: Finding, last: Option<&BackupAttempt>) -> Finding {
    if let Some(last) = last {
        let (name, error) = match &last.result {
            Ok(artifact) => (Some(&artifact.name), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let time = last.finished_at.strftime("%Y-%m-%dT%H:%M:%S").to_string();
        let attempt = json!({
            "finished_at": time, "success": error.is_none(), "name": name, "error": error,
        });
        finding.context.insert("last_attempt".to_owned(), attempt);
    }
    finding
}

/// 前端目录（Python `_frontend_dir`）。
fn frontend_dir(settings: &Settings) -> PathBuf {
    let root = settings.root_path();
    let public = root.join("public");
    if public.exists() {
        public
    } else {
        // 绝对路径会替换掉前面的部分。
        root.join(&settings.frontend_path)
    }
}

/// 前端版本文件与入口。
pub(super) fn frontend(settings: &Settings) -> Finding {
    let directory = frontend_dir(settings);
    let entry = if directory.join("service.js").exists() {
        "service.js"
    } else {
        "index.html"
    };
    let missing: Vec<String> = ["version.txt", entry]
        .iter()
        .map(|name| directory.join(name))
        .filter(|path| !path.exists())
        .map(|path| path.display().to_string())
        .collect();
    let shown = directory.display().to_string();
    if !missing.is_empty() {
        return Finding::error(
            "frontend.assets_missing",
            "前端资源缺失",
            format!("缺少文件：{}。", missing.join(", ")),
            "本地环境需把前端发布包放回 public 目录；Docker 环境建议重新拉取或重建镜像。",
        )
        .context(json!({"frontend_dir": shown, "missing": missing}));
    }
    let version = std::fs::read(directory.join("version.txt")).map_or_else(
        |_| "unknown".to_owned(),
        |raw| py_strip(&String::from_utf8_lossy(&raw)).to_owned(),
    );
    let label = if version.is_empty() {
        "unknown"
    } else {
        &version
    };
    Finding::ok(
        "frontend.assets",
        "前端资源存在",
        format!("前端目录：{shown}；版本：{label}。"),
        "无需处理。",
    )
    .context(json!({"frontend_dir": shown, "version": version}))
}

/// 宿主模块的状态。
pub(super) fn modules(issues: &[ModuleIssue]) -> Finding {
    if issues.is_empty() {
        return Finding::ok(
            "modules.runtime_healthy",
            "运行中宿主模块状态正常",
            "已启用的宿主模块均处于运行态且无实例初始化错误。",
            "无需处理。",
        );
    }
    let details: Vec<String> = issues
        .iter()
        .map(|issue| format!("{} ({})：{}", issue.name, issue.id, issue.summary()))
        .collect();
    let level = if issues.iter().any(|issue| issue.failed) {
        (Severity::Error, Status::Failed)
    } else {
        (Severity::Warn, Status::Degraded)
    };
    let items: Vec<Value> = issues
        .iter()
        .map(|issue| {
            // 整个模块不可用时，Python 不列出逐个实例的错误。
            let errors = issue.errors.iter().filter(|_| !issue.failed);
            let errors: Map<String, Value> = errors
                .map(|(name, error)| (name.clone(), error.clone().into()))
                .collect();
            json!({
                "id": issue.id,
                "name": issue.name,
                "type": issue.kind,
                "lifecycle": issue.lifecycle(),
                "error": issue.error(),
                "init_errors": errors,
            })
        })
        .collect();
    Finding::new(
        "modules.runtime_unhealthy",
        level,
        "运行中宿主模块状态异常",
        details.join("\n"),
        "检查对应模块配置并在设置页重新保存以触发恢复，必要时结合运行日志排查初始化失败原因。",
    )
    .context(json!({"issues": items}))
}

/// 容器的配置挂载与命令行入口。
pub(super) fn docker(settings: &Settings, root: &Path, managed: bool) -> Finding {
    if !settings.environment().is_docker() {
        let uname = rustix::system::uname();
        return Finding::skipped(
            "docker.environment",
            "当前不是 Docker 环境",
            format!(
                "平台：{} {}。",
                uname.sysname().to_string_lossy(),
                uname.release().to_string_lossy()
            ),
            "本地环境可直接使用 `moviepilot doctor`。",
        );
    }
    let missing: Vec<String> = ["/config", "/usr/local/bin/moviepilot"]
        .into_iter()
        .filter(|path| !root.join(path.trim_start_matches('/')).exists())
        .map(|path| format!("{path} 不存在"))
        .collect();
    if !missing.is_empty() {
        return Finding::error(
            "docker.runtime_incomplete",
            "Docker 诊断入口不完整",
            missing.join("；"),
            "重新构建镜像，并确认 /config 已挂载。",
        );
    }
    let restart = if managed {
        "已声明由外部管理器重新拉起"
    } else {
        "未声明（没有设置 MOVIEPILOT_RESTART_MANAGED，也不由 supervisor 启动），系统设置里的重启不可用"
    };
    Finding::ok(
        "docker.runtime",
        "Docker 诊断入口可用",
        format!(
            "CONFIG_DIR={}；内建重启：{restart}",
            settings.config_path().display()
        ),
        "启动失败时可通过 `docker exec <container> moviepilot doctor` 诊断。",
    )
    .context(json!({"restart_managed": managed}))
}
