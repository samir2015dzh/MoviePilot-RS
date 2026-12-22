//! 端口监听检查（Python `_check_port`）。
//!
//! 只读 `/proc`：监听表 `net/tcp`、`net/tcp6`，各进程 `fd` 目录的链接与 `stat` 里的进程名。命令行参数里常有口令，从不
//! 读取；Python 会把前四个参数写进报告。
//!
//! 照搬的 Python 缺陷：没有权限查看监听进程（例如以 root 启动的 Nginx）时报为未监听。

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use mp_http::{ClientOptions, HttpClient, Method, RequestOptions};
use serde_json::{Value, json};

use super::report::Finding;

/// 健康接口的时限与正文上限。
const HEALTH_TIMEOUT: Duration = Duration::from_millis(500);
const HEALTH_BYTES: usize = 1024 * 1024;

/// 监听某个端口的进程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occupant {
    /// 进程号
    pub pid: u32,
    /// 进程名（内核保存的前 15 个字节）
    pub name: String,
}

/// 前端或后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// 本程序
    Backend,
    /// Nginx 或 Node
    Frontend,
}

impl Service {
    fn name(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::Frontend => "frontend",
        }
    }

    fn expects(self, process: &Occupant) -> bool {
        let name = process.name.to_lowercase();
        match self {
            Self::Backend => process.pid == std::process::id() || name == "moviepilot",
            Self::Frontend => name.contains("nginx") || name.contains("node"),
        }
    }
}

/// 监听 `port` 的全部套接字编号。
fn listeners(procfs: &Path, port: u16) -> HashSet<String> {
    const LISTEN: &str = "0A";
    let mut inodes = HashSet::new();
    for table in ["net/tcp", "net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(procfs.join(table)) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local = fields
                .get(1)
                .and_then(|address| address.rsplit_once(':'))
                .and_then(|(_, port)| u16::from_str_radix(port, 16).ok());
            if local == Some(port)
                && fields.get(3) == Some(&LISTEN)
                && let Some(inode) = fields.get(9)
            {
                inodes.insert(format!("socket:[{inode}]"));
            }
        }
    }
    inodes
}

/// 监听 `port` 的进程，按进程号排列；看不到属主的不列出。
#[must_use]
pub fn occupants(procfs: &Path, port: u16) -> Vec<Occupant> {
    let inodes = listeners(procfs, port);
    if inodes.is_empty() {
        return Vec::new();
    }
    let owns = |directory: &Path| {
        let entries = std::fs::read_dir(directory.join("fd"));
        entries.into_iter().flatten().flatten().any(|entry| {
            std::fs::read_link(entry.path())
                .is_ok_and(|target| target.to_str().is_some_and(|name| inodes.contains(name)))
        })
    };
    let entries = std::fs::read_dir(procfs).into_iter().flatten().flatten();
    let mut found: Vec<Occupant> = entries
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let directory = entry.path();
            owns(&directory).then(|| Occupant {
                pid,
                name: process_name(&directory).unwrap_or_else(|| "unknown".to_owned()),
            })
        })
        .collect();
    found.sort_by_key(|process| process.pid);
    found
}

fn process_name(directory: &Path) -> Option<String> {
    let stat = std::fs::read(directory.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    let (head, _) = stat.rsplit_once(')')?;
    Some(head.split_once('(')?.1.to_owned())
}

/// 本机通配监听地址换成回环地址（Python `_client_host`）。
#[must_use]
pub fn client_host(host: &str) -> String {
    match mp_config::py_strip(host) {
        "" | "0.0.0.0" | "::" | "::1" | "localhost" => "127.0.0.1".to_owned(),
        host => host.to_owned(),
    }
}

/// 端口上的服务是否为 MoviePilot 后端，是则返回它的版本。不经代理，不跟随重定向。
pub async fn backend_version(host: &str, port: u16) -> Option<String> {
    let host = client_host(host);
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let client = HttpClient::new(ClientOptions {
        headers: Some(vec![(
            "Accept".to_owned(),
            Some("application/json".to_owned()),
        )]),
        timeout: Some(HEALTH_TIMEOUT),
        follow_redirects: false,
        trust_env: false,
        ..ClientOptions::default()
    });
    let read = async {
        let url = format!("http://{host}:{port}/api/v1/system/global?token=moviepilot");
        let options = RequestOptions::default();
        let mut response = client
            .request_stream(Method::GET, &url, options)
            .await
            .ok()?;
        if response.status().as_u16() != 200 {
            return None;
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len() + chunk.len() > HEALTH_BYTES {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&body).ok()?;
        let version = payload["data"]["BACKEND_VERSION"].as_str()?;
        // 可能是别的程序：版本只接受短的可见文字。
        let plain = !version.is_empty()
            && version.len() <= 64
            && version.chars().all(|c| c.is_ascii_graphic());
        (payload["success"] != false && plain).then(|| version.to_owned())
    };
    tokio::time::timeout(HEALTH_TIMEOUT, read).await.ok()?
}

/// 按监听进程生成发现；`version` 为健康接口确认的后端版本。
#[must_use]
pub fn finding(
    service: Service,
    port: u16,
    occupants: &[Occupant],
    version: Option<&str>,
) -> Finding {
    let name = service.name();
    let describe = |items: &[&Occupant]| {
        let items: Vec<String> = items
            .iter()
            .map(|process| format!("PID {} ({})", process.pid, process.name))
            .collect();
        items.join("; ")
    };
    let context = |items: &[&Occupant]| {
        let pids: Vec<u32> = items.iter().map(|process| process.pid).collect();
        json!({"port": port, "pids": pids})
    };
    let all: Vec<&Occupant> = occupants.iter().collect();
    if all.is_empty() {
        return Finding::warn(
            &format!("port.{name}_not_listening"),
            &format!("{name} 端口未监听"),
            format!("本机未检测到进程监听端口 {port}。"),
            "如果服务应当正在运行，请查看启动日志；如果尚未启动，可忽略。",
        )
        .context(json!({"port": port}));
    }
    let expected: Vec<&Occupant> = occupants
        .iter()
        .filter(|process| service.expects(process))
        .collect();
    if !expected.is_empty() {
        return Finding::ok(
            &format!("port.{name}_listening_unmanaged"),
            &format!("{name} 端口由 MoviePilot 相关进程监听"),
            format!("端口 {port} 监听进程：{}", describe(&expected)),
            "无需处理。",
        )
        .context(context(&expected));
    }
    if let Some(version) = version {
        let mut context = context(&all);
        context["backend_version"] = version.into();
        return Finding::ok(
            &format!("port.{name}_listening_unmanaged"),
            &format!("{name} 端口由 MoviePilot 后端监听"),
            format!("端口 {port} 健康接口响应正常；监听进程：{}", describe(&all)),
            "Docker 或非 CLI 管理启动方式下，后端端口被当前服务监听属于正常状态。",
        )
        .context(context);
    }
    Finding::error(
        &format!("port.{name}_occupied"),
        &format!("{name} 端口被其他进程占用"),
        format!("端口 {port} 当前监听进程：{}", describe(&all)),
        "停止占用进程，或修改 MoviePilot 的端口配置后重启。",
    )
    .context(context(&all))
}
