//! 整理失败的阶段识别与恢复动作（Python `app/application/transfer/feedback.py`）。

use crate::py::collapse_whitespace;

/// 整理失败所在的可操作阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureStage {
    /// 无法访问或读取源文件。
    SourceAccess,
    /// 无法确定正确的媒体身份。
    Recognition,
    /// 无法构造可执行整理计划。
    Planning,
    /// 目标存储、权限或空间不可用。
    DestinationAccess,
    /// 文件转移执行失败。
    Transfer,
    /// 覆盖现有目标的策略或操作失败。
    Overwrite,
    /// 媒体已入库，但下载器清理未完成。
    DownloaderCleanup,
    /// 租约、执行状态或检查点冲突。
    Execution,
    /// 尚不能归入已知业务阶段的失败。
    Unknown,
}

impl FailureStage {
    /// 稳定编码。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SourceAccess => "source_access",
            Self::Recognition => "recognition",
            Self::Planning => "planning",
            Self::DestinationAccess => "destination_access",
            Self::Transfer => "transfer",
            Self::Overwrite => "overwrite",
            Self::DownloaderCleanup => "downloader_cleanup",
            Self::Execution => "execution",
            Self::Unknown => "unknown",
        }
    }

    /// 由稳定编码解析。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "source_access" => Self::SourceAccess,
            "recognition" => Self::Recognition,
            "planning" => Self::Planning,
            "destination_access" => Self::DestinationAccess,
            "transfer" => Self::Transfer,
            "overwrite" => Self::Overwrite,
            "downloader_cleanup" => Self::DownloaderCleanup,
            "execution" => Self::Execution,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }

    /// 推荐的修复操作说明。
    #[must_use]
    pub fn action(self) -> &'static str {
        match self {
            Self::SourceAccess => "检查源文件是否存在，以及 MoviePilot 的读取权限和路径映射",
            Self::Recognition => "修改文件名，或指定正确的媒体来源和媒体 ID 后重新整理",
            Self::Planning => "检查媒体身份、目标目录和整理参数后点击“重新生成计划”",
            Self::DestinationAccess => "检查目标存储连接、目录权限和剩余空间，修复后重试",
            Self::Transfer => "检查源文件和目标存储，修复后重新整理",
            Self::Overwrite => "调整覆盖策略，或移除目标位置的旧文件后重新整理",
            Self::DownloaderCleanup => "媒体已入库；请检查下载器任务并手动清理未完成的下载器操作",
            Self::Execution => "刷新整理历史，等待任务结束；仍无法继续时提交人工复核",
            Self::Unknown => "检查源文件、路径映射和目标存储，修复后重新整理",
        }
    }
}

const STAGE_RULES: &[(FailureStage, &[&str])] = &[
    (
        FailureStage::SourceAccess,
        &[
            "源文件不存在",
            "无法访问源文件",
            "读取源文件",
            "文件不存在",
            "没有找到源文件",
        ],
    ),
    (
        FailureStage::Recognition,
        &[
            "未识别到媒体",
            "识别媒体",
            "媒体信息",
            "无法识别",
            "识别失败",
            "没有找到可整理",
        ],
    ),
    (
        FailureStage::Planning,
        &["整理计划", "规划失败", "计划失败", "缺少整理", "规划输入"],
    ),
    (
        FailureStage::Overwrite,
        &[
            "覆盖策略",
            "目标已存在",
            "跳过覆盖",
            "不覆盖",
            "媒体库存在同名",
        ],
    ),
    (
        FailureStage::DownloaderCleanup,
        &["删除种子", "清理下载器", "下载器清理", "移除种子"],
    ),
    (
        FailureStage::Execution,
        &["租约", "正在被其他", "执行快照", "任务状态", "人工复核"],
    ),
    (
        FailureStage::DestinationAccess,
        &[
            "目标目录",
            "目标文件",
            "目标存储",
            "写入目标",
            "写入失败",
            "不可写",
            "创建目录",
            "剩余空间",
            "没有权限",
            "权限不足",
        ],
    ),
];

/// 失败阶段与推荐动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureFeedback {
    /// 失败阶段。
    pub stage: FailureStage,
    /// 推荐动作。
    pub action: &'static str,
    /// 是否允许自动或用户重试。
    pub retryable: bool,
}

/// `classify_transfer_failure`：按稳定关键词识别阶段（`error` 为 `None` 时按空文本处理）。
#[must_use]
pub fn classify_transfer_failure(error: Option<&str>, overwrite_skipped: bool) -> FailureFeedback {
    let stage = if overwrite_skipped {
        FailureStage::Overwrite
    } else {
        let message = collapse_whitespace(error.unwrap_or_default());
        STAGE_RULES
            .iter()
            .find(|(_, markers)| markers.iter().any(|marker| message.contains(marker)))
            .map_or(FailureStage::Transfer, |(stage, _)| *stage)
    };
    FailureFeedback {
        stage,
        action: stage.action(),
        retryable: !matches!(
            stage,
            FailureStage::Overwrite | FailureStage::DownloaderCleanup
        ),
    }
}

/// `refused_existing_target`：失败记录里的目标是否为整理前就已存在的媒体文件。
///
/// 因同名文件拒绝覆盖时，失败记录仍保存目标路径供界面展示，但那个文件来自别的整理任务或用户，不能当作本任务的
/// 旧产物清理。比官方版多看一步：阶段不是覆盖时仍按原因文本核对，宁可少删也不误删。
#[must_use]
pub fn refused_existing_target(
    status: Option<bool>,
    failure_stage: Option<&str>,
    errmsg: Option<&str>,
) -> bool {
    !status.unwrap_or(false)
        && (failure_stage == Some(FailureStage::Overwrite.as_str())
            || classify_transfer_failure(errmsg, false).stage == FailureStage::Overwrite)
}

/// 下载器清理状态更新要写入的列（`cleanup_update_fields`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupUpdate {
    /// `cleanup_status`。
    pub cleanup_status: String,
    /// `cleanup_error`。
    pub cleanup_error: Option<String>,
    /// `failure_stage` 与 `recovery_action`：`None` 表示不改动，`Some((a, b))` 表示写入（可为空）。
    pub stage_action: Option<(Option<String>, Option<String>)>,
}

/// `cleanup_update_fields`：失败时写入下载器清理阶段，人工确认后清除阶段、动作与错误。
#[must_use]
pub fn cleanup_update_fields(cleanup_status: &str, cleanup_error: Option<&str>) -> CleanupUpdate {
    let mut update = CleanupUpdate {
        cleanup_status: cleanup_status.to_owned(),
        cleanup_error: cleanup_error.map(str::to_owned),
        stage_action: None,
    };
    if cleanup_status == "failed" {
        let feedback = classify_transfer_failure(Some("下载器清理失败"), false);
        update.stage_action = Some((
            Some(feedback.stage.as_str().to_owned()),
            Some(feedback.action.to_owned()),
        ));
    } else if cleanup_status == "resolved" {
        update.stage_action = Some((None, None));
        update.cleanup_error = None;
    }
    update
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_first_matching_rule() {
        assert_eq!(
            classify_transfer_failure(Some("未识别到媒体信息"), false).stage,
            FailureStage::Recognition
        );
        assert_eq!(
            classify_transfer_failure(Some("下载器清理失败"), false).stage,
            FailureStage::DownloaderCleanup
        );
        assert_eq!(
            classify_transfer_failure(None, false).stage,
            FailureStage::Transfer
        );
        let overwrite = classify_transfer_failure(Some("源文件不存在"), true);
        assert_eq!(overwrite.stage, FailureStage::Overwrite);
        assert!(!overwrite.retryable);
    }

    #[test]
    fn refused_overwrite_targets_are_not_ours() {
        let refused = |status, stage, message| refused_existing_target(status, stage, message);
        assert!(refused(Some(false), Some("overwrite"), None));
        // 旧记录的阶段不准时看原因：执行器的三种拒绝覆盖说明都要认出来
        for message in [
            "媒体库存在同名文件，当前覆盖模式为不覆盖",
            "媒体库存在同名文件，且质量更好",
            "媒体库存在同名不同内容变体文件（当前：Plus），已跳过以避免误覆盖",
        ] {
            assert!(refused(Some(false), Some("transfer"), Some(message)));
            assert!(refused(None, None, Some(message)));
        }
        assert!(!refused(Some(true), Some("overwrite"), None));
        assert!(!refused(Some(false), Some("transfer"), Some("复制失败")));
        assert!(!refused(Some(false), None, None));
    }
}
