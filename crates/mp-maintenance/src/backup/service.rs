//! 备份用例（Python `DatabaseBackupService`）。

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use mp_config::Settings;
use sqlx::PgPool;

use super::BackupError;
use super::files::{BackupFiles, BackupName};
use super::postgres::{Connection, PostgresBackup, server_major};
use super::process::SystemTools;
use crate::{BoxFuture, StopSignal};

/// 一次操作使用的目录与保留策略快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupPolicy {
    /// 备份根目录。
    pub root: PathBuf,
    /// 保留天数，0 不按时间清理。
    pub retention_days: i64,
    /// 最多保留份数，0 不按数量清理。
    pub max_count: i64,
}

impl BackupPolicy {
    /// 从部署配置读取。
    ///
    /// # Errors
    ///
    /// 保留策略为负数。
    pub fn from_settings(settings: &Settings) -> Result<Self, BackupError> {
        Self::new(
            settings.database_backup_path(),
            settings.db_backup_retention_days,
            settings.db_backup_max_count,
        )
    }

    /// 以目录与保留策略创建。
    ///
    /// # Errors
    ///
    /// 保留策略为负数：清理范围不明确，拒绝执行。
    pub fn new(root: PathBuf, retention_days: i64, max_count: i64) -> Result<Self, BackupError> {
        if retention_days < 0 || max_count < 0 {
            return Err(BackupError::invalid("数据库备份保留策略不能使用负数"));
        }
        Ok(Self {
            root,
            retention_days,
            max_count,
        })
    }
}

/// 一个已发布的备份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupArtifact {
    /// 文件名，不含目录。
    pub name: String,
    /// 数据库类型。
    pub db_type: String,
    /// 本地创建时间：列表取自文件名（到秒），刚创建的带微秒。
    pub created_at: DateTime,
    /// 完整路径，只供命令行显示，不能返回给接口。
    pub path: PathBuf,
    /// 字节数。
    pub size: u64,
    /// 所属目标。
    pub target: String,
}

impl BackupArtifact {
    /// Python `created_at.isoformat()`：微秒为零时省略。
    #[must_use]
    pub fn created_at_text(&self) -> String {
        let base = self.created_at.strftime("%Y-%m-%dT%H:%M:%S");
        match self.created_at.subsec_nanosecond() / 1000 {
            0 => base.to_string(),
            micros => format!("{base}.{micros:06}"),
        }
    }
}

/// 内容校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupCheck {
    /// 是否通过；通过不代表做过恢复演练。
    pub valid: bool,
    /// 校验方法。
    pub method: String,
    /// 失败说明。
    pub detail: Option<String>,
}

/// 最近一次备份尝试（本进程内，含失败）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupAttempt {
    /// 结束时间。
    pub finished_at: DateTime,
    /// 成功时为备份，失败时为错误。
    pub result: Result<BackupArtifact, BackupError>,
}

/// 带校验结果的备份（自检用，#93）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedBackup {
    /// 备份。
    pub artifact: BackupArtifact,
    /// 校验结果；无法校验时 `method` 为 `unavailable`，`detail` 为原因。
    pub check: BackupCheck,
}

/// 创建、校验和还原活动数据库的端口。
pub trait BackupBackend: Send + Sync {
    /// 数据库类型。
    fn db_type(&self) -> &str;
    /// 备份文件扩展名，含点。
    fn suffix(&self) -> &str;
    /// 把一致快照写入调用方建好的私有文件。
    fn create<'a>(&'a self, destination: &'a Path) -> BoxFuture<'a, Result<(), BackupError>>;
    /// 不连接数据库，只校验归档内容。
    fn verify(&self, artifact: File) -> BoxFuture<'_, Result<BackupCheck, BackupError>>;
    /// 用归档覆盖当前数据库。
    fn restore(&self, artifact: File) -> BoxFuture<'_, Result<(), BackupError>>;
}

/// 当前保留策略读取器，每次操作重新读取。
pub type PolicyReader = Arc<dyn Fn() -> Result<BackupPolicy, BackupError> + Send + Sync>;
/// 本地时钟。
pub type Clock = Arc<dyn Fn() -> DateTime + Send + Sync>;

/// 服务的可选项。
#[derive(Clone)]
pub struct ServiceOptions {
    /// 本地时钟。
    pub clock: Clock,
    /// 备份目标名。
    pub target: String,
    /// 写入文件名的应用版本，空值时不写。
    pub version: Option<String>,
    /// 停止信号：停止后不再开始新操作，也不再执行保留清理。
    pub stop: StopSignal,
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(|| {
                let now = mp_runtime::clock::truncate_micros(Timestamp::now());
                now.to_zoned_datetime(TimeZone::system()).into()
            }),
            target: "moviepilot".to_owned(),
            version: None,
            stop: StopSignal::default(),
        }
    }
}

/// 管理单文件数据库备份与离线还原。
pub struct DatabaseBackupService {
    backend: Arc<dyn BackupBackend>,
    policy: PolicyReader,
    options: ServiceOptions,
    running: tokio::sync::Mutex<()>,
    last: Mutex<Option<BackupAttempt>>,
}

impl DatabaseBackupService {
    /// 以后端、策略读取器与选项创建。
    #[must_use]
    pub fn new(
        backend: Arc<dyn BackupBackend>,
        policy: PolicyReader,
        options: ServiceOptions,
    ) -> Self {
        Self {
            backend,
            policy,
            options,
            running: tokio::sync::Mutex::new(()),
            last: Mutex::new(None),
        }
    }

    /// 按部署配置组合正式服务。连接参数在创建时取一次，与已建好的连接池指向同一个库（修改连接设置需重启）；目录与
    /// 保留策略每次操作重新读取。
    #[must_use]
    pub fn from_settings(
        settings: &Arc<RwLock<Settings>>,
        pool: PgPool,
        version: &str,
        stop: StopSignal,
    ) -> Self {
        let read = |settings: &RwLock<Settings>| {
            settings
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        let backend = PostgresBackup::new(
            Connection::from_settings(&read(settings)),
            server_major(pool),
            Arc::new(SystemTools::new(stop.clone())),
        );
        let settings = Arc::clone(settings);
        Self::new(
            Arc::new(backend),
            Arc::new(move || BackupPolicy::from_settings(&read(&settings))),
            ServiceOptions {
                version: Some(version.to_owned()),
                stop,
                ..ServiceOptions::default()
            },
        )
    }

    /// 停止信号。
    #[must_use]
    pub fn stop_signal(&self) -> &StopSignal {
        &self.options.stop
    }

    /// 创建、校验并发布一个一致快照，再按保留策略清理旧备份。
    ///
    /// # Errors
    ///
    /// 已有备份在执行为 [`BackupError::InProgress`]；其他失败不会留下临时文件或无效备份。
    pub async fn create(&self) -> Result<BackupArtifact, BackupError> {
        let _running = self
            .running
            .try_lock()
            .map_err(|_| BackupError::InProgress)?;
        let result = self.create_locked().await;
        // 被另一个进程占用不是一次失败的备份。
        if result != Err(BackupError::InProgress) {
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(BackupAttempt {
                finished_at: (self.options.clock)(),
                result: result.clone(),
            });
        }
        result
    }

    /// 等在途的备份结束（停机收尾用，先发出停止信号）。
    pub async fn idle(&self) {
        drop(self.running.lock().await);
    }

    async fn create_locked(&self) -> Result<BackupArtifact, BackupError> {
        self.ensure_running()?;
        let policy = (self.policy)()?;
        let files = BackupFiles::new(policy.root.clone());
        let created_at = (self.options.clock)();
        // 名称不合法时先失败，不建立目录。
        let mut name = self.available_name(&files, created_at)?;
        let suffix = self.backend.suffix().to_owned();
        let store = files.clone();
        let (lock, mut temporary) = blocking(move || {
            let dir = store.prepare()?;
            let lock = store.lock()?;
            if let Some(lock) = &lock {
                store.remove_stale(lock);
            }
            Ok((lock, store.create_temporary(&dir, &suffix)?))
        })
        .await?;
        self.backend.create(temporary.path()).await?;
        let check = self.backend.verify(temporary.reader()?).await?;
        require_valid(&check)?;
        // 停机时子进程可能恰好已完成；这时仍发布已校验的备份，只跳过后面的保留清理。
        loop {
            let (store, target) = (files.clone(), name.clone());
            let published;
            (temporary, published) = blocking(move || {
                let published = store.publish(&mut temporary, &target)?;
                Ok((temporary, published))
            })
            .await?;
            if published {
                break;
            }
            name = self.available_name(&files, created_at)?;
        }
        let artifact = {
            let (store, name) = (files.clone(), name.clone());
            let (name, file) = blocking(move || store.open(&name)).await?;
            let size = file
                .metadata()
                .map_err(|e| BackupError::io("读取数据库备份", e))?
                .len();
            artifact(&files, name, created_at, size)
        };
        if !self.options.stop.stopped() {
            let (now, keep) = ((self.options.clock)(), artifact.name.clone());
            blocking(move || prune(&files, &policy, now, &keep)).await?;
        }
        drop(lock);
        tracing::info!(
            "数据库备份完成：文件={}，类型={}，大小={} bytes",
            artifact.name,
            artifact.db_type,
            artifact.size
        );
        Ok(artifact)
    }

    /// 按创建时间倒序列出全部受管备份，不校验内容。
    ///
    /// # Errors
    ///
    /// 目录无法读取。
    pub async fn list(&self) -> Result<Vec<BackupArtifact>, BackupError> {
        let files = self.files()?;
        blocking(move || {
            Ok(files
                .list()?
                .into_iter()
                .map(|(name, created_at, size)| artifact(&files, name, created_at, size))
                .collect())
        })
        .await
    }

    /// 校验一个备份。
    ///
    /// # Errors
    ///
    /// 名称或类型不符为 [`BackupError::Invalid`]，不存在为 [`BackupError::NotFound`]。
    pub async fn verify(&self, name: &str) -> Result<BackupCheck, BackupError> {
        let (_, file) = self.open(name).await?;
        self.backend.verify(file).await
    }

    /// 删除一个备份。
    ///
    /// # Errors
    ///
    /// 名称不符为 [`BackupError::Invalid`]，不存在为 [`BackupError::NotFound`]。
    pub async fn delete(&self, name: &str) -> Result<(), BackupError> {
        let (files, name) = (self.files()?, name.to_owned());
        blocking(move || files.delete(&name)).await
    }

    /// 校验后用备份覆盖当前数据库。只供离线命令行使用，调用方负责先取得明确确认。
    ///
    /// # Errors
    ///
    /// 名称、类型、校验或还原失败；还原在单个事务里执行，失败时数据库不变。
    pub async fn restore(&self, name: &str) -> Result<BackupArtifact, BackupError> {
        self.ensure_running()?;
        let (name, file) = self.open(name).await?;
        let size = file
            .metadata()
            .map_err(|e| BackupError::io("读取数据库备份", e))?
            .len();
        let again = reopen(&file)?;
        require_valid(&self.backend.verify(file).await?)?;
        rewind(&again)?;
        self.backend.restore(again).await?;
        tracing::info!(
            "数据库离线还原完成：文件={}，类型={}",
            name.name,
            self.backend.db_type()
        );
        let created_at = name.created_at()?;
        Ok(artifact(&self.files()?, name, created_at, size))
    }

    /// 最近一次备份尝试的时间与结果（本进程内；服务重启后为空，历史备份见 [`Self::check_all`]）。
    #[must_use]
    pub fn last_attempt(&self) -> Option<BackupAttempt> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 逐个校验当前数据库类型的备份，按创建时间倒序（自检 #93 用，对应 Python `_check_database_backups` 的数据部分）。
    /// 第二项为其他类型、不校验的备份名。第一项中首个 `valid` 的就是最近一次可用的备份。
    ///
    /// # Errors
    ///
    /// 目录无法读取，或系统正在停止。
    pub async fn check_all(&self) -> Result<(Vec<CheckedBackup>, Vec<String>), BackupError> {
        let (mut checked, mut mismatched) = (Vec::new(), Vec::new());
        for artifact in self.list().await? {
            if artifact.db_type != self.backend.db_type() {
                mismatched.push(artifact.name);
                continue;
            }
            self.ensure_running()?;
            let check = self
                .verify(&artifact.name)
                .await
                .unwrap_or_else(|error| BackupCheck {
                    valid: false,
                    method: "unavailable".to_owned(),
                    detail: Some(error.to_string()),
                });
            checked.push(CheckedBackup { artifact, check });
        }
        Ok((checked, mismatched))
    }

    /// 最近一次可用的备份：从新到旧校验，遇到第一个通过的就返回。
    ///
    /// # Errors
    ///
    /// 目录无法读取，或系统正在停止。
    pub async fn latest_valid(&self) -> Result<Option<CheckedBackup>, BackupError> {
        for artifact in self.list().await? {
            if artifact.db_type != self.backend.db_type() {
                continue;
            }
            self.ensure_running()?;
            if let Ok(check) = self.verify(&artifact.name).await
                && check.valid
            {
                return Ok(Some(CheckedBackup { artifact, check }));
            }
        }
        Ok(None)
    }

    fn ensure_running(&self) -> Result<(), BackupError> {
        if self.options.stop.stopped() {
            return Err(BackupError::Stopped);
        }
        Ok(())
    }

    fn files(&self) -> Result<BackupFiles, BackupError> {
        Ok(BackupFiles::new((self.policy)()?.root))
    }

    fn available_name(
        &self,
        files: &BackupFiles,
        created_at: DateTime,
    ) -> Result<String, BackupError> {
        files.available_name(
            self.backend.db_type(),
            created_at,
            self.backend.suffix(),
            &self.options.target,
            self.options.version.as_deref(),
        )
    }

    /// 打开一个与当前数据库类型一致的备份。
    async fn open(&self, name: &str) -> Result<(BackupName, File), BackupError> {
        let (files, name) = (self.files()?, name.to_owned());
        let (name, file) = blocking(move || files.open(&name)).await?;
        let expected = self.backend.db_type();
        if name.db_type != expected {
            return Err(BackupError::invalid(format!(
                "备份类型 {} 与当前数据库类型 {expected} 不一致",
                name.db_type
            )));
        }
        Ok((name, file))
    }
}

fn require_valid(check: &BackupCheck) -> Result<(), BackupError> {
    if check.valid {
        return Ok(());
    }
    let detail = check
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty())
        .map(|detail| format!("：{detail}"))
        .unwrap_or_default();
    Err(BackupError::failed(format!(
        "数据库备份校验失败（{}）{detail}",
        check.method
    )))
}

/// 同一文件的另一个句柄；两者共用读取位置，使用前需 [`rewind`]。
fn reopen(file: &File) -> Result<File, BackupError> {
    file.try_clone()
        .map_err(|e| BackupError::io("打开数据库备份", e))
}

fn rewind(mut file: &File) -> Result<(), BackupError> {
    std::io::Seek::rewind(&mut file).map_err(|e| BackupError::io("读取数据库备份", e))
}

fn artifact(
    files: &BackupFiles,
    name: BackupName,
    created_at: DateTime,
    size: u64,
) -> BackupArtifact {
    BackupArtifact {
        path: files.root().join(&name.name),
        name: name.name,
        db_type: name.db_type,
        target: name.target,
        created_at,
        size,
    }
}

/// 按天数或份数删除旧备份，只涉及名称合法的备份文件，永不删除刚创建的 `keep`。
fn prune(
    files: &BackupFiles,
    policy: &BackupPolicy,
    now: DateTime,
    keep: &str,
) -> Result<(), BackupError> {
    let cutoff = if policy.retention_days > 0 {
        let cutoff = Span::new()
            .try_days(policy.retention_days)
            .and_then(|span| now.checked_sub(span))
            .ok()
            .filter(|cutoff| cutoff.year() > 0)
            .ok_or_else(|| {
                BackupError::failed(format!(
                    "数据库备份保留天数超出日期范围：{}",
                    policy.retention_days
                ))
            })?;
        Some(cutoff)
    } else {
        None
    };
    for (index, (name, created_at, _)) in files.list()?.into_iter().enumerate() {
        if name.name == keep {
            continue;
        }
        let expired = cutoff.is_some_and(|cutoff| created_at < cutoff);
        let exceeds = policy.max_count > 0
            && i64::try_from(index).is_ok_and(|index| index >= policy.max_count);
        if expired || exceeds {
            match files.delete(&name.name) {
                // 同时被接口删除时目的已达到。
                Ok(()) | Err(BackupError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// 在阻塞线程上执行文件操作。
async fn blocking<T: Send + 'static>(
    func: impl FnOnce() -> Result<T, BackupError> + Send + 'static,
) -> Result<T, BackupError> {
    tokio::task::spawn_blocking(func)
        .await
        .unwrap_or_else(|error| {
            Err(BackupError::failed(format!(
                "数据库备份文件操作中断：{error}"
            )))
        })
}
