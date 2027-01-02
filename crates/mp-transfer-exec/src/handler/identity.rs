//! 执行前后核对文件与存储身份：不是规划时的那个文件就不动它。

use mp_storage::FileItem;

use super::{LOCAL, Num, item_path, num_eq, truthy};
use crate::error::ExecError;
use crate::runner::{RunError, StepFailure};

/// 身份核对失败。
#[derive(Debug, Clone)]
pub(super) enum IdentityError {
    /// `TransferExecutionConflictError`。
    Conflict(String),
    /// `StorageQueryError` 等无法确认的情形。
    Query(String),
}

impl IdentityError {
    pub(super) fn message(&self) -> &str {
        match self {
            Self::Conflict(m) | Self::Query(m) => m,
        }
    }

    pub(super) fn into_run(self) -> RunError {
        match self {
            Self::Conflict(m) => RunError::Exec(ExecError::conflict(m)),
            Self::Query(m) => RunError::Runtime(m),
        }
    }
}

impl From<IdentityError> for StepFailure {
    fn from(error: IdentityError) -> Self {
        Self::new(error.message())
    }
}

/// `__assert_file_identity`。
pub(super) fn assert_file_identity(
    expected: &FileItem,
    current: Option<&FileItem>,
) -> Result<(), IdentityError> {
    let path = item_path(expected);
    let Some(current) = current else {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 已不可见，保留源文件和旧备份"
        )));
    };
    let (Some(expected_size), Some(current_size)) = (expected.size, current.size) else {
        return Err(IdentityError::Query(format!(
            "文件 {path} 缺少 size 身份凭据，需人工复核"
        )));
    };
    if expected_size != current_size {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 的 size 已变化，禁止清理"
        )));
    }
    if expected.kind != current.kind {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 的类型已变化，禁止清理"
        )));
    }
    if let Some(expected_id) = truthy(expected.fileid.as_ref()) {
        let Some(current_id) = truthy(current.fileid.as_ref()) else {
            return Err(IdentityError::Query(format!(
                "文件 {path} 缺少 fileid 身份凭据，需人工复核"
            )));
        };
        if expected_id != current_id {
            return Err(IdentityError::Conflict(format!(
                "文件 {path} 已被替换，禁止清理"
            )));
        }
    }
    if expected.storage.as_deref() == Some(LOCAL) {
        assert_local_file_version(expected, current)?;
    }
    Ok(())
}

/// `__assert_local_file_version`（不做 FUSE 兼容）。
pub(super) fn assert_local_file_version(
    expected: &FileItem,
    current: &FileItem,
) -> Result<(), IdentityError> {
    let path = item_path(expected);
    let (expected_time, current_time) = if expected.modify_time_ns.is_some() {
        (
            expected.modify_time_ns.map(Num::Int),
            current.modify_time_ns.map(Num::Int),
        )
    } else {
        (
            expected.modify_time.map(Num::Float),
            current.modify_time.map(Num::Float),
        )
    };
    let (Some(expected_time), Some(current_time)) = (expected_time, current_time) else {
        return Err(IdentityError::Query(format!(
            "文件 {path} 缺少修改时间身份凭据，需人工复核"
        )));
    };
    if !num_eq(expected_time, current_time) {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 的修改时间已变化，禁止清理"
        )));
    }
    let Some(expected_change) = expected.change_time_ns else {
        return Ok(());
    };
    if expected.path != current.path {
        return Ok(());
    }
    let Some(current_change) = current.change_time_ns else {
        return Err(IdentityError::Query(format!(
            "文件 {path} 缺少状态时间身份凭据，需人工复核"
        )));
    };
    if expected_change == current_change {
        return Ok(());
    }
    Err(IdentityError::Conflict(format!(
        "文件 {path} 的状态时间已变化，禁止清理"
    )))
}

/// `__assert_storage_identity`（只有本地存储，按存储标识直接比较）。
pub(super) fn assert_storage_identity(
    expected: &FileItem,
    current: Option<&FileItem>,
) -> Result<(), IdentityError> {
    if let Some(current) = current
        && (current.path != expected.path || current.storage != expected.storage)
    {
        return Err(IdentityError::Conflict(format!(
            "文件 {} 的存储身份已变化，禁止清理",
            item_path(expected)
        )));
    }
    Ok(())
}

/// `__inherit_shared_local_identity`。
pub(super) fn inherit_shared_local_identity(
    expected: &FileItem,
    receipt: Option<&FileItem>,
) -> Result<FileItem, IdentityError> {
    let Some(receipt) = receipt else {
        return Ok(expected.clone());
    };
    if expected.storage.as_deref() != Some(LOCAL)
        || receipt.storage.as_deref() != Some(LOCAL)
        || truthy(expected.fileid.as_ref()).is_none()
        || expected.fileid != receipt.fileid
    {
        return Ok(expected.clone());
    }
    assert_file_identity(expected, Some(receipt))?;
    if expected.change_time_ns.is_some() && receipt.change_time_ns.is_none() {
        return Err(IdentityError::Query(format!(
            "文件 {} 缺少状态时间身份凭据，需人工复核",
            item_path(receipt)
        )));
    }
    let mut inherited = expected.clone();
    inherited.change_time_ns = receipt.change_time_ns;
    Ok(inherited)
}
