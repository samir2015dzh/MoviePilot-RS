//! 系统自检（Python `app/doctor`）：接口 `GET /system/doctor` 与命令行 `moviepilot doctor`。
//!
//! 十一项检查同时进行，结果按 Python 的次序排列。每项有自己的时限，超时、出错或崩溃只影响该项（已得到的发现保留），
//! 记为 `doctor.check_failed.*`。检查只读：不写数据库、不删文件，唯一的修复见 [`Doctor::run_fixing`]。同一时刻只进行
//! 一次自检：选项相同的请求共用结果，不同的排队，因此不会并发启动多个 `pg_restore`；请求方断开不影响进行中的自检。
//!
//! | 检查 | 与 Python 相比 |
//! |---|---|
//! | 运行路径 | 解释器路径换成程序文件 |
//! | 配置 | 相同；`PROXY_HOST` 里的账号口令不输出 |
//! | 进程拓扑 | 改写：固定单进程，`API_WORKERS` 不是 1 时只提示不起作用 |
//! | 端口 | 不输出命令行参数；没有 `*.runtime.json`（只有 Python 的 `moviepilot start` 会写），不检查也不清理 |
//! | 依赖 | 改写：只检查站点资源与浏览器仿真的外部组件，见 [`components`] |
//! | 数据库 | 相同；附加信息里多出本进程最近一次备份的结果 |
//! | 前端资源 | 相同 |
//! | 宿主模块 | 相同，只在服务内检查；错误说明去掉密钥 |
//! | 日志 | 相同；遮盖更严，见 [`mask`]，不跟随符号链接 |
//! | 容器 | 不检查虚拟环境；多出内建重启是否可用 |
//! | 安全模式 | 改写：没有安全模式，设置了只提示不起作用 |

mod checks;
pub mod components;
pub mod logs;
pub mod mask;
pub mod ports;
pub mod report;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_config::Settings;
use mp_image::dns::BoxFuture;
use mp_maintenance::backup::{DatabaseBackupService, ToolRunner};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use self::components::Components;
use self::mask::Secrets;
use self::ports::Service;
use self::report::{Finding, Report};

/// 一个不正常的宿主模块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleIssue {
    /// 模块标识
    pub id: String,
    /// 模块名称
    pub name: String,
    /// 模块类型
    pub kind: String,
    /// 整个模块不可用（没有一个实例建成），否则只有部分实例不可用
    pub failed: bool,
    /// 各实例的名称与初始化错误，已去掉密钥
    pub errors: Vec<(String, String)>,
}

impl ModuleIssue {
    fn lifecycle(&self) -> &'static str {
        if self.failed { "failed" } else { "degraded" }
    }

    fn error(&self) -> Option<String> {
        if self.failed {
            return self.errors.first().map(|(_, error)| error.clone());
        }
        let errors = self.errors.iter().map(|(name, error)| {
            let name = if name.is_empty() { "未命名" } else { name };
            format!("{name}：{error}")
        });
        Some(errors.collect::<Vec<_>>().join("；"))
    }

    fn summary(&self) -> String {
        self.error()
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| self.lifecycle().to_owned())
    }
}

/// 正在运行的服务的状态；只读取已有的状态，不装配模块，也不访问网络。
pub trait RuntimeInspector: Send + Sync {
    /// 应启用但不正常的宿主模块。
    fn module_issues(&self) -> BoxFuture<'_, Result<Vec<ModuleIssue>, String>>;
    /// 站点资源辅助进程的故障说明；没有故障或尚未启动完时为 `None`。
    fn resource_problem(&self) -> Option<String>;
}

/// 各项检查的时限。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// 一般检查
    pub check: Duration,
    /// 数据库检查，包含逐个校验备份
    pub database: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            check: Duration::from_secs(15),
            database: Duration::from_mins(2),
        }
    }
}

/// 自检的依赖。
#[derive(Clone)]
pub struct DoctorPorts {
    /// 当前部署设置
    pub settings: Arc<RwLock<Settings>>,
    /// 后端版本
    pub version: String,
    /// 数据库备份服务
    pub backups: Arc<DatabaseBackupService>,
    /// 外部命令的执行器
    pub tools: Arc<dyn ToolRunner>,
    /// 正在运行的服务；命令行没有
    pub runtime: Option<Arc<dyn RuntimeInspector>>,
    /// 内建重启是否可用
    pub restart_managed: bool,
    /// 本地时钟
    pub clock: fn() -> DateTime,
    /// `procfs` 挂载点
    pub procfs: PathBuf,
    /// 检查容器文件时的根目录
    pub root: PathBuf,
    /// 各项检查的时限
    pub limits: Limits,
}

impl DoctorPorts {
    /// 以设置、备份服务与命令执行器创建，其余取正式环境的值。
    #[must_use]
    pub fn new(
        settings: Arc<RwLock<Settings>>,
        version: &str,
        backups: Arc<DatabaseBackupService>,
        tools: Arc<dyn ToolRunner>,
    ) -> Self {
        Self {
            settings,
            version: version.to_owned(),
            backups,
            tools,
            runtime: None,
            restart_managed: false,
            clock: || {
                Timestamp::now()
                    .to_zoned_datetime(TimeZone::system())
                    .into()
            },
            procfs: PathBuf::from("/proc"),
            root: PathBuf::from("/"),
            limits: Limits::default(),
        }
    }
}

type Flight = watch::Receiver<Option<Arc<Report>>>;

struct Inner {
    ports: DoctorPorts,
    /// 进行中的自检，按是否深度检查区分
    flights: Mutex<HashMap<bool, Flight>>,
    /// 同一时刻只进行一次
    serial: tokio::sync::Mutex<()>,
    /// 仍占用线程的阻塞检查
    busy: Mutex<HashSet<&'static str>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 自检服务，克隆共享同一份状态。
#[derive(Clone)]
pub struct Doctor(Arc<Inner>);

impl std::fmt::Debug for Doctor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Doctor").finish_non_exhaustive()
    }
}

impl Doctor {
    /// 以依赖创建。
    #[must_use]
    pub fn new(ports: DoctorPorts) -> Self {
        Self(Arc::new(Inner {
            ports,
            flights: Mutex::default(),
            serial: tokio::sync::Mutex::new(()),
            busy: Mutex::default(),
        }))
    }

    /// 只读自检；`deep` 时探测数据库端口。自检自身中断时为 `None`。
    pub async fn run(&self, deep: bool) -> Option<Arc<Report>> {
        let mut flight = self.join(deep);
        let report = flight.wait_for(Option::is_some).await.ok()?;
        report.clone()
    }

    /// 自检并执行安全修复，只供命令行的 `--fix`。Python 能修复两项，其中清理 `*.runtime.json` 不适用，只剩写入
    /// `API_TOKEN`（没有由环境变量提供时）。
    pub async fn run_fixing(&self, deep: bool) -> Report {
        let _serial = self.0.serial.lock().await;
        perform(&self.0, deep, true).await
    }

    /// 加入选项相同的进行中自检，没有时开始一次。
    fn join(&self, deep: bool) -> Flight {
        let mut flights = lock(&self.0.flights);
        if let Some(flight) = flights.get(&deep)
            && flight.has_changed().is_ok()
        {
            return flight.clone();
        }
        let (sender, receiver) = watch::channel(None);
        flights.insert(deep, receiver.clone());
        let inner = Arc::clone(&self.0);
        tokio::spawn(async move {
            let _serial = inner.serial.lock().await;
            let report = Arc::new(perform(&inner, deep, false).await);
            // 之后的请求重新检查。
            lock(&inner.flights).remove(&deep);
            sender.send_replace(Some(report));
        });
        receiver
    }
}

/// 一次自检的共用数据。
struct Run {
    inner: Arc<Inner>,
    settings: Settings,
    now: DateTime,
    executable: PathBuf,
    deep: bool,
    fix: bool,
}

/// 一项检查已得到的发现。
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<Finding>>>);

impl Sink {
    fn add(&self, finding: Finding) {
        lock(&self.0).push(finding);
    }

    fn extend(&self, findings: Vec<Finding>) {
        lock(&self.0).extend(findings);
    }
}

type Outcome = Result<(), String>;

/// 一项检查的执行方式。
enum Check {
    /// 只读文件或设置，在阻塞线程里执行
    Blocking(fn(&Run) -> Vec<Finding>),
    Ports,
    Components,
    Database,
    Modules,
}

/// 全部检查，名称与次序同 Python `default_checks`。
const CHECKS: [(&str, Check); 11] = [
    (
        "check_runtime_paths",
        Check::Blocking(|run| vec![checks::runtime_paths(&run.settings, &run.executable)]),
    ),
    ("check_config", Check::Blocking(Run::config)),
    (
        "check_process_topology",
        Check::Blocking(|run| vec![checks::process_topology(&run.settings)]),
    ),
    ("check_processes_and_ports", Check::Ports),
    ("check_dependencies", Check::Components),
    ("check_database", Check::Database),
    (
        "check_frontend_assets",
        Check::Blocking(|run| vec![checks::frontend(&run.settings)]),
    ),
    ("check_runtime_modules", Check::Modules),
    (
        "check_logs",
        Check::Blocking(|run| logs::check(&run.settings.log_path(), run.now)),
    ),
    ("check_docker", Check::Blocking(Run::docker)),
    (
        "check_safe_mode",
        Check::Blocking(|run| vec![checks::safe_mode(&run.settings)]),
    ),
];

async fn perform(inner: &Arc<Inner>, deep: bool, fix: bool) -> Report {
    let settings = inner
        .ports
        .settings
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let run = Arc::new(Run {
        inner: Arc::clone(inner),
        now: (inner.ports.clock)(),
        executable: std::env::current_exe().unwrap_or_default(),
        settings,
        deep,
        fix,
    });
    let limits = inner.ports.limits;
    let tasks: Vec<_> = CHECKS
        .iter()
        .map(|(name, check)| {
            let kept = Sink::default();
            let (run, sink) = (Arc::clone(&run), kept.clone());
            let (limit, work): (_, BoxFuture<'static, Outcome>) = match check {
                Check::Blocking(work) => {
                    let work = async move {
                        sink.extend(run.offload(name, work).await?);
                        Ok(())
                    };
                    (limits.check, Box::pin(work))
                }
                Check::Database => {
                    let work = async move { run.database(&sink).await };
                    (limits.database, Box::pin(work))
                }
                Check::Ports => (
                    limits.check,
                    Box::pin(async move { run.ports(name, &sink).await }),
                ),
                Check::Components => (
                    limits.check,
                    Box::pin(async move { run.components(&sink).await }),
                ),
                Check::Modules => (
                    limits.check,
                    Box::pin(async move { run.modules(&sink).await }),
                ),
            };
            // 各自在独立任务里运行，崩溃不影响其他项；超时即取消，随之结束子进程。
            let task = tokio::spawn(tokio::time::timeout(limit, work));
            (*name, limit, kept, task)
        })
        .collect();
    let mut findings = Vec::new();
    for (name, limit, sink, task) in tasks {
        let error = match task.await {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(error))) => Some(error),
            Ok(Err(_)) => Some(format!("检查超过 {} 秒，已停止", limit.as_secs_f64())),
            Err(_) => Some("检查意外中止".to_owned()),
        };
        findings.append(&mut lock(&sink.0));
        findings.extend(error.map(|error| check_failed(name, &error)));
    }
    let secrets = Secrets::from_settings(&run.settings);
    for finding in &mut findings {
        finding.detail = secrets.clean(&finding.detail);
        for value in finding.context.values_mut() {
            clean_value(value, &secrets);
        }
    }
    Report {
        generated_at: run.now,
        version: inner.ports.version.clone(),
        environment: run.environment(),
        findings,
    }
}

fn check_failed(name: &str, error: &str) -> Finding {
    Finding::error(
        &format!("doctor.check_failed.{name}"),
        "诊断检查自身执行失败",
        format!("_{name}: {error}"),
        "请把该 doctor 报告附加到反馈 Issue，便于修复诊断器本身。",
    )
}

fn clean_value(value: &mut Value, secrets: &Secrets) {
    match value {
        Value::String(text) => *text = secrets.clean(text),
        Value::Array(items) => items.iter_mut().for_each(|item| clean_value(item, secrets)),
        Value::Object(items) => items
            .values_mut()
            .for_each(|item| clean_value(item, secrets)),
        _ => {}
    }
}

/// 离开作用域时登记阻塞检查已结束。
struct Busy(Arc<Inner>, &'static str);

impl Drop for Busy {
    fn drop(&mut self) {
        lock(&self.0.busy).remove(self.1);
    }
}

impl Run {
    /// 在阻塞线程里执行 `work`。线程无法取消，所以同名的上一次没有结束时不再占用新的线程。
    async fn offload<T: Send + 'static>(
        self: &Arc<Self>,
        name: &'static str,
        work: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Result<T, String> {
        if !lock(&self.inner.busy).insert(name) {
            return Err("上一次检查仍未结束".to_owned());
        }
        let busy = Busy(Arc::clone(&self.inner), name);
        let run = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || {
            let _busy = busy;
            work(&run)
        });
        task.await.map_err(|_| "检查意外中止".to_owned())
    }

    fn config(&self) -> Vec<Finding> {
        let mut target = self.fix.then(|| {
            let settings = &self.inner.ports.settings;
            settings.write().unwrap_or_else(PoisonError::into_inner)
        });
        checks::config(&self.settings, target.as_deref_mut())
    }

    fn docker(&self) -> Vec<Finding> {
        let ports = &self.inner.ports;
        vec![checks::docker(
            &self.settings,
            &ports.root,
            ports.restart_managed,
        )]
    }

    async fn components(&self, sink: &Sink) -> Outcome {
        let ports = &self.inner.ports;
        let problem = ports.runtime.as_ref();
        let problem = problem.and_then(|runtime| runtime.resource_problem());
        let components = Components::from_settings(&self.settings);
        sink.add(components.check(&*ports.tools, problem).await);
        Ok(())
    }

    async fn modules(&self, sink: &Sink) -> Outcome {
        if let Some(runtime) = &self.inner.ports.runtime {
            sink.add(checks::modules(&runtime.module_issues().await?));
        }
        Ok(())
    }

    async fn ports(self: &Arc<Self>, name: &'static str, sink: &Sink) -> Outcome {
        let services = [
            (Service::Backend, self.settings.port),
            (Service::Frontend, self.settings.nginx_port),
        ];
        for (service, port) in services {
            let port = u16::try_from(port).map_err(|_| format!("端口 {port} 超出范围"))?;
            let occupants = self
                .offload(name, move |run| {
                    ports::occupants(&run.inner.ports.procfs, port)
                })
                .await?;
            let known = ports::finding(service, port, &occupants, None);
            // 从进程名认不出来时，再问一次健康接口。
            let unknown = known.id.ends_with("_occupied") && service == Service::Backend;
            let version = if unknown {
                ports::backend_version(&self.settings.host, port).await
            } else {
                None
            };
            sink.add(match version {
                Some(version) => ports::finding(service, port, &occupants, Some(&version)),
                None => known,
            });
        }
        Ok(())
    }

    async fn database(&self, sink: &Sink) -> Outcome {
        sink.add(match checks::database_config(&self.settings) {
            Some(incomplete) => incomplete,
            None => checks::database_connection(&self.settings, self.deep).await,
        });
        let backups = &self.inner.ports.backups;
        let finding = match backups.check_all().await {
            Ok((checked, mismatched)) => checks::backups(&checked, &mismatched),
            Err(error) => checks::backups_unreadable(&error.to_string()),
        };
        let last = backups.last_attempt();
        sink.add(checks::with_last_attempt(finding, last.as_ref()));
        Ok(())
    }

    fn environment(&self) -> Map<String, Value> {
        let settings = &self.settings;
        let uname = rustix::system::uname();
        let [system, release, machine] =
            [uname.sysname(), uname.release(), uname.machine()].map(|text| text.to_string_lossy());
        let docker = settings.environment().is_docker();
        let path = |path: PathBuf| path.display().to_string();
        let value = json!({
            "runtime": if docker { "Docker" } else { &*system },
            "platform": format!("{system}-{release}-{machine}"),
            "executable": path(self.executable.clone()),
            "root_path": path(settings.root_path()),
            "config_path": path(settings.config_path()),
            "log_path": path(settings.log_path()),
            "temp_path": path(settings.temp_path()),
            "is_docker": docker,
            "safe_mode": false,
            "pid": std::process::id(),
        });
        match value {
            Value::Object(environment) => environment,
            _ => Map::new(),
        }
    }
}
