//! 外部已完成整理的只读事实核验与不可覆盖登记（Python `app/application/history/registration.py`、
//! `app/db/adapters/history/registration.py` 与 `app/adapters/system/registration.py`）。
//!
//! 只写历史，不操作文件、下载器或订阅。本地文件用不跟随符号链接的 `lstat` 包围严格查询，
//! 观察期间状态变化即拒绝；其他存储没有可确认状态的提供方，按“无法确认存储文件状态”拒绝。

use std::path::{Path, PathBuf};

use mp_storage::LocalStorage;
use mp_storage::instances::{StorageRecord, StorageSnapshot, resolve_storage};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use unicode_normalization::UnicodeNormalization;

use crate::clock::HistoryClock;
use crate::error::HistoryError;
use crate::projection::TransferHistorySnapshot;
use crate::retry::RetryPolicy;
use crate::transfer_history::{self, RegistrationInsert, TransferHistoryRow};

/// 登记失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    /// `RegistrationConflictError`（HTTP 409）。
    #[error("{0}")]
    Conflict(String),
    /// `RegistrationValidationError`（HTTP 422）。
    #[error("{0}")]
    Validation(String),
    /// 数据库错误。
    #[error("{0}")]
    Db(String),
}

impl From<sqlx::Error> for RegistrationError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error.to_string())
    }
}

impl From<HistoryError> for RegistrationError {
    fn from(error: HistoryError) -> Self {
        Self::Db(error.to_string())
    }
}

fn validation(message: &str) -> RegistrationError {
    RegistrationError::Validation(message.to_owned())
}

fn conflict(message: &str) -> RegistrationError {
    RegistrationError::Conflict(message.to_owned())
}

/// 已通过入口校验的管理员声明（`TransferRegistrationDeclaration`；地址已规范）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationDeclaration {
    /// 规范源地址。
    pub src: String,
    /// 源存储。
    pub src_storage: String,
    /// 规范目标地址。
    pub dest: String,
    /// 目标存储。
    pub dest_storage: String,
    /// `copy`、`link` 或 `move`。
    pub mode: String,
    /// `电影` 或 `电视剧`。
    pub media_type: String,
    /// 媒体标题。
    pub title: String,
    /// 发行年份。
    pub year: Option<String>,
    /// 规范媒体来源。
    pub media_source: String,
    /// 来源原生标识。
    pub media_id: String,
    /// 季号。
    pub seasons: Option<String>,
    /// 集号。
    pub episodes: Option<String>,
    /// 下载任务标识。
    pub download_hash: Option<String>,
}

/// 认证依赖提供的管理员身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationActor {
    /// 用户主键。
    pub id: i64,
    /// 用户名。
    pub name: String,
}

/// 登记结果：提交后的历史快照与是否新建。
#[derive(Debug, Clone, PartialEq)]
pub struct RegistrationResult {
    /// 历史快照。
    pub history: TransferHistorySnapshot,
    /// 此次请求是否新建。
    pub created: bool,
}

/// 不跟随最终符号链接的本地文件与父目录事实（`LocalRegistrationEntry`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    /// 设备号。
    pub dev: u64,
    /// 节点号。
    pub ino: u64,
    /// 字节数。
    pub size: u64,
    /// 纳秒修改时间。
    pub mtime_ns: Option<i128>,
    /// 纳秒状态变化时间。
    pub ctime_ns: Option<i128>,
    /// 是否普通文件。
    pub is_file: bool,
    /// 是否符号链接。
    pub is_symlink: bool,
    /// 父目录设备号。
    pub parent_dev: u64,
    /// 父目录节点号。
    pub parent_ino: u64,
    /// 解析后的父目录。
    pub canonical_parent: PathBuf,
    /// 原目录项名称。
    pub name: String,
}

/// 核验后的文件最小快照（`RegistrationFileSnapshot`）。
#[derive(Debug, Clone, PartialEq)]
struct FileSnapshot {
    path: String,
    storage: String,
    present: Option<(i64, Option<String>, Option<f64>)>,
}

impl FileSnapshot {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("path".into(), json!(self.path));
        map.insert("storage".into(), json!(self.storage));
        if let Some((size, fileid, modify_time)) = &self.present {
            map.insert("type".into(), json!("file"));
            map.insert("size".into(), json!(size));
            if let Some(fileid) = fileid {
                map.insert("fileid".into(), json!(fileid));
            }
            if let Some(modify_time) = modify_time {
                map.insert("modify_time".into(), json!(modify_time));
            }
        }
        Value::Object(map)
    }

    fn size(&self) -> Option<i64> {
        self.present.as_ref().map(|p| p.0)
    }
}

/// 存储返回的文件项中参与核验的字段。
#[derive(Debug, Clone, PartialEq)]
struct ProbedItem {
    storage: Option<String>,
    path: Option<String>,
    kind: Option<String>,
    size: Option<i64>,
    fileid: Option<String>,
    modify_time: Option<f64>,
}

/// 外部登记用例。
pub struct TransferRegistration<'a> {
    pool: &'a PgPool,
    storage: &'a LocalStorage,
    records: &'a [StorageRecord],
    clock: &'a HistoryClock,
    retry: &'a RetryPolicy<'a>,
}

impl std::fmt::Debug for TransferRegistration<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferRegistration")
            .finish_non_exhaustive()
    }
}

/// `_actor_display_name`：空名称为 `#用户ID`，超过 128 字符取前 127 字符加省略号。
#[must_use]
pub fn actor_display_name(actor: &RegistrationActor) -> String {
    if actor.name.is_empty() {
        return format!("#{}", actor.id);
    }
    if actor.name.chars().count() > 128 {
        let head: String = actor.name.chars().take(127).collect();
        return format!("{head}…");
    }
    actor.name.clone()
}

fn casefold_nfc(name: &str) -> String {
    let nfc: String = name.nfc().collect();
    mp_classify::pyval::casefold(&nfc).nfc().collect()
}

impl<'a> TransferRegistration<'a> {
    /// 组装：连接池、本地存储、存储实例配置、时钟与失败计数（历史投影用）。
    #[must_use]
    pub fn new(
        pool: &'a PgPool,
        storage: &'a LocalStorage,
        records: &'a [StorageRecord],
        clock: &'a HistoryClock,
        retry: &'a RetryPolicy<'a>,
    ) -> Self {
        Self {
            pool,
            storage,
            records,
            clock,
            retry,
        }
    }

    fn project(&self, row: TransferHistoryRow) -> TransferHistorySnapshot {
        TransferHistorySnapshot::project(row, self.retry)
    }

    /// `execute`：先读既有回执，再核验文件，最后在独立短事务中原子登记。
    pub async fn execute(
        &self,
        request: &RegistrationDeclaration,
        actor: &RegistrationActor,
    ) -> Result<RegistrationResult, RegistrationError> {
        let snapshot = StorageSnapshot::new(self.records);
        let mut declaration = request.clone();
        declaration.src_storage = snapshot.get_id(&request.src_storage);
        declaration.dest_storage = snapshot.get_id(&request.dest_storage);
        if declaration.src_storage == declaration.dest_storage
            && declaration.src == declaration.dest
        {
            return Err(validation("源文件与目标文件不能是同一地址"));
        }
        let aliases = snapshot.get_aliases(&declaration.src_storage);
        {
            let mut conn = self.pool.acquire().await?;
            for alias in &aliases {
                if let Some(previous) =
                    transfer_history::get_by_src(&mut conn, &declaration.src, Some(alias)).await?
                {
                    return matching_receipt(self.project(previous), &declaration, &snapshot);
                }
            }
        }
        let (source, destination, verification) = self.verify_files(&declaration).await?;
        let registration = json!({
            "actor_id": actor.id,
            "actor_name": actor_display_name(actor),
            "registered_at": self.clock.utc_isoformat(),
            "verification": verification,
            "source_state": if declaration.mode == "move" { "absent" } else { "present" },
        });
        let date = self.clock.local_text();
        let mut tx = self.pool.begin().await?;
        for alias in &aliases {
            if *alias == declaration.src_storage {
                continue;
            }
            if let Some(previous) =
                transfer_history::get_by_src(&mut tx, &declaration.src, Some(alias)).await?
            {
                let result = matching_receipt(self.project(previous), &declaration, &snapshot);
                if result.is_ok() {
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                return result;
            }
        }
        let insert = RegistrationInsert {
            src: declaration.src.clone(),
            src_storage: declaration.src_storage.clone(),
            dest: declaration.dest.clone(),
            dest_storage: declaration.dest_storage.clone(),
            mode: declaration.mode.clone(),
            media_type: declaration.media_type.clone(),
            title: declaration.title.clone(),
            year: declaration.year.clone(),
            media_source: declaration.media_source.clone(),
            media_id: declaration.media_id.clone(),
            seasons: declaration.seasons.clone(),
            episodes: declaration.episodes.clone(),
            download_hash: declaration.download_hash.clone(),
            src_fileitem: source.to_json(),
            dest_fileitem: destination.to_json(),
            registration,
            date,
        };
        let (row, created) = match transfer_history::insert_if_source_absent(&mut tx, &insert).await
        {
            Ok(value) => value,
            Err(error) => {
                tx.rollback().await?;
                return Err(error.into());
            }
        };
        let result = if created {
            Ok(RegistrationResult {
                history: self.project(row),
                created: true,
            })
        } else {
            matching_receipt(self.project(row), &declaration, &snapshot)
        };
        if result.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        result
    }

    async fn verify_files(
        &self,
        request: &RegistrationDeclaration,
    ) -> Result<(FileSnapshot, FileSnapshot, &'static str), RegistrationError> {
        let (source, source_entry) = self.probe(&request.src_storage, &request.src).await?;
        let (dest, dest_entry) = self.probe(&request.dest_storage, &request.dest).await?;
        let Some(dest) = dest else {
            return Err(validation("目标文件不存在，不能登记成功历史"));
        };
        let destination = file_snapshot(&dest, &request.dest_storage, &request.dest)?;
        if request.mode == "move" {
            if source.is_some() {
                return Err(validation("移动登记要求源文件已经不存在"));
            }
            return Ok((
                FileSnapshot {
                    path: request.src.clone(),
                    storage: request.src_storage.clone(),
                    present: None,
                },
                destination,
                "destination_only",
            ));
        }
        let Some(source) = source else {
            return Err(validation("源文件不存在，不能核验复制或硬链接"));
        };
        let original = file_snapshot(&source, &request.src_storage, &request.src)?;
        if original.size() != destination.size() {
            return Err(validation("源文件与目标文件大小不一致"));
        }
        if let (Some(source), Some(dest)) = (&source_entry, &dest_entry) {
            let same_parent =
                (source.parent_dev, source.parent_ino) == (dest.parent_dev, dest.parent_ino);
            if same_parent && casefold_nfc(&source.name) == casefold_nfc(&dest.name) {
                return Err(validation("源与目标指向同一或大小写含糊的目录项"));
            }
        }
        if request.mode == "link" {
            let (Some(source), Some(dest)) = (&source_entry, &dest_entry) else {
                return Err(validation("当前仅支持核验本地存储的原生硬链接"));
            };
            if (source.dev, source.ino) != (dest.dev, dest.ino) {
                return Err(validation("源文件与目标文件不是同一原生硬链接"));
            }
            return Ok((original, destination, "native_hardlink"));
        }
        Ok((original, destination, "matching_sizes"))
    }

    /// `_probe`：本地存储用 `lstat` 前后包围严格查询；只有确认不存在才是 `None`。
    async fn probe(
        &self,
        storage: &str,
        path: &str,
    ) -> Result<(Option<ProbedItem>, Option<LocalEntry>), RegistrationError> {
        const UNAVAILABLE: &str = "无法确认存储文件状态，请检查存储后重试";
        let local = storage == mp_storage::fileitem::LOCAL;
        let before = if local {
            self.local_entry(path)
                .await
                .map_err(|()| validation(UNAVAILABLE))?
        } else {
            None
        };
        let item = self
            .query_file(storage, path)
            .await
            .map_err(|()| validation(UNAVAILABLE))?;
        if local {
            let after = self
                .local_entry(path)
                .await
                .map_err(|()| validation(UNAVAILABLE))?;
            if before != after {
                return Err(validation("文件状态在核验期间发生变化，请重试"));
            }
            match &after {
                None => {
                    if item.is_some() {
                        return Err(validation("文件状态在核验期间发生变化，请重试"));
                    }
                }
                Some(entry) => {
                    if entry.is_symlink || !entry.is_file {
                        return Err(validation("外部登记只接受普通文件，不接受符号链接或目录"));
                    }
                    if item
                        .as_ref()
                        .is_none_or(|item| item.size != i64::try_from(entry.size).ok())
                    {
                        return Err(validation("文件状态在核验期间发生变化，请重试"));
                    }
                }
            }
        }
        Ok((item, before))
    }

    /// `StorageChain.get_file_item_strict`：只有本地存储能确认状态。
    async fn query_file(&self, storage: &str, path: &str) -> Result<Option<ProbedItem>, ()> {
        if !resolve_storage(self.records, storage).is_local() {
            return Err(());
        }
        let item = self
            .storage
            .get_item_strict(Path::new(path))
            .await
            .map_err(|_| ())?;
        Ok(item.map(|item| ProbedItem {
            // 存储调用按请求的实例绑定回执（Python `StorageModuleCallPolicy`）。
            storage: Some(storage.to_owned()),
            path: item.path_str().map(str::to_owned),
            kind: item.kind.clone(),
            size: item.size,
            fileid: item.fileid.clone(),
            modify_time: item.modify_time,
        }))
    }

    /// `probe_local_entry`：确认不存在为 `None`，其他系统错误为 `Err`。
    async fn local_entry(&self, path: &str) -> Result<Option<LocalEntry>, ()> {
        let fs = self.storage.fs();
        let target = Path::new(path);
        let entry = match fs.lstat(target).await {
            Ok(entry) => entry,
            Err(error) if error.errno() == 2 => return Ok(None),
            Err(_) => return Err(()),
        };
        let parent = target.parent().unwrap_or(target);
        let parent = fs.realpath(parent).await.map_err(|_| ())?;
        let parent_stat = fs.stat(&parent).await.map_err(|_| ())?;
        Ok(Some(LocalEntry {
            dev: entry.dev,
            ino: entry.ino,
            size: entry.size,
            mtime_ns: entry.mtime_ns,
            ctime_ns: entry.ctime_ns,
            is_file: entry.is_file,
            is_symlink: entry.is_symlink.unwrap_or(false),
            parent_dev: parent_stat.dev,
            parent_ino: parent_stat.ino,
            canonical_parent: parent,
            name: target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }))
    }
}

/// `_snapshot`：从严格查询回执投影已确认的普通文件。
fn file_snapshot(
    item: &ProbedItem,
    storage: &str,
    path: &str,
) -> Result<FileSnapshot, RegistrationError> {
    if item.storage.as_deref() != Some(storage)
        || item.path.as_deref() != Some(path)
        || item.kind.as_deref() != Some("file")
    {
        return Err(validation("存储返回的文件地址或类型与登记声明不一致"));
    }
    let Some(size) = item.size.filter(|s| *s >= 0) else {
        return Err(validation("存储未返回有效文件大小"));
    };
    if item
        .fileid
        .as_ref()
        .is_some_and(|id| id.chars().count() > 512)
    {
        return Err(validation("存储返回的文件标识过长"));
    }
    if item.modify_time.is_some_and(|t| !t.is_finite()) {
        return Err(validation("存储返回的文件时间无效"));
    }
    Ok(FileSnapshot {
        path: path.to_owned(),
        storage: storage.to_owned(),
        present: Some((size, item.fileid.clone(), item.modify_time)),
    })
}

/// `_matching_receipt`：只允许完整声明相同的既有外部成功记录作为重复回执。
fn matching_receipt(
    history: TransferHistorySnapshot,
    request: &RegistrationDeclaration,
    snapshot: &StorageSnapshot,
) -> Result<RegistrationResult, RegistrationError> {
    let row = &history.row;
    if row.origin.as_deref() != Some("external")
        || !history.status
        || row
            .transfer_task_id
            .as_deref()
            .is_some_and(|t| !t.is_empty())
    {
        return Err(conflict("该源地址已有内部整理或失败历史，不能覆盖"));
    }
    if row.transfer_settlement_revision.is_some() || row.registration.is_none() {
        return Err(conflict("该源地址的历史不属于可重复的外部登记"));
    }
    let same = row.src.as_deref() == Some(request.src.as_str())
        && snapshot.get_id(&row.src_storage) == request.src_storage
        && row.dest.as_deref() == Some(request.dest.as_str())
        && row
            .dest_storage
            .as_deref()
            .map(|s| snapshot.get_id(s))
            .as_deref()
            == Some(request.dest_storage.as_str())
        && row.mode.as_deref() == Some(request.mode.as_str())
        && row.media_type.as_deref() == Some(request.media_type.as_str())
        && row.title.as_deref() == Some(request.title.as_str())
        && row.year == request.year
        && row.media_source.as_deref() == Some(request.media_source.as_str())
        && row.media_id.as_deref() == Some(request.media_id.as_str())
        && row.seasons == request.seasons
        && row.episodes == request.episodes
        && row.download_hash == request.download_hash;
    if !same {
        return Err(conflict("该源地址已有不同目标或媒体声明的历史，不能覆盖"));
    }
    Ok(RegistrationResult {
        history,
        created: false,
    })
}
