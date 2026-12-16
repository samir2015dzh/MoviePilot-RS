//! 命名模板渲染（Python `TransHandler.get_rename_path` 与 `FileManagerModule.recommend_name`）。
//!
//! 渲染前后各发一次插件事件：`transfer.rename.build`（可补充或替换上下文）与 `transfer.rename`
//! （`updated` 且 `updated_str` 非空时替换渲染结果）。事件经 [`RenameHooks`] 同步分发；插件系统
//! 尚未移植，生产环境使用不做任何改动的 [`NoRenameHooks`]。

use mp_storage::fileitem::FileItem;

use crate::category::ensure_path_within_root;
use crate::context::NamingContext;
use crate::jinja::{self, TemplateError};
use crate::pypath;

/// `TransferRenameBuild` 事件载荷。
#[derive(Debug)]
pub struct RenameBuildEvent<'a> {
    /// 重命名模板。
    pub template_string: &'a str,
    /// 模板上下文；插件可就地修改或整体替换。
    pub rename_dict: NamingContext,
    /// 源路径。
    pub source_path: Option<&'a str>,
    /// 源文件项。
    pub source_item: Option<&'a FileItem>,
}

/// `TransferRename` 事件载荷。
#[derive(Debug)]
pub struct RenameEvent<'a> {
    /// 重命名模板。
    pub template_string: &'a str,
    /// 渲染用的上下文。
    pub rename_dict: &'a NamingContext,
    /// 初始渲染结果。
    pub render_str: String,
    /// 目标根目录。
    pub path: Option<&'a str>,
    /// 源路径。
    pub source_path: Option<&'a str>,
    /// 源文件项。
    pub source_item: Option<&'a FileItem>,
    /// 插件是否改写了结果。
    pub updated: bool,
    /// 改写后的结果。
    pub updated_str: Option<String>,
    /// 改写来源说明。
    pub source: Option<String>,
}

/// 命名事件的同步订阅者（Python `eventmanager.send_event` 的链式事件）。
pub trait RenameHooks: Send + Sync {
    /// 渲染前：可补充或替换上下文。
    fn rename_build(&self, _event: &mut RenameBuildEvent<'_>) {}

    /// 渲染后：置 `updated` 与 `updated_str` 改写结果。
    fn rename(&self, _event: &mut RenameEvent<'_>) {}
}

/// 不做任何改动的订阅者。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRenameHooks;

impl RenameHooks for NoRenameHooks {}

/// 命名失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameError {
    /// 模板语法或渲染错误。
    Template(TemplateError),
    /// 路径不合法（越出根目录、分类路径无效、格式无效等，Python `ValueError`）。
    Invalid(String),
}

impl std::fmt::Display for RenameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Template(error) => error.fmt(f),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for RenameError {}

impl From<TemplateError> for RenameError {
    fn from(error: TemplateError) -> Self {
        Self::Template(error)
    }
}

/// 一次命名渲染的输入。
#[derive(Debug, Clone, Copy)]
pub struct RenameRequest<'a> {
    /// 重命名模板。
    pub template_string: &'a str,
    /// 目标根目录；给出时校验结果仍在根目录内。
    pub path: Option<&'a str>,
    /// 供插件参考的源路径。
    pub source_path: Option<&'a str>,
    /// 供插件参考的源文件项。
    pub source_item: Option<&'a FileItem>,
}

/// `get_rename_path`：发送构建事件、渲染模板、发送改写事件，给出根目录时拼接并校验不越界。
///
/// 返回 Python `Path` 规范化后的路径文本（无根目录时为渲染结果本身的规范形式）。
pub fn get_rename_path(
    request: RenameRequest<'_>,
    rename_dict: NamingContext,
    hooks: &dyn RenameHooks,
) -> Result<String, RenameError> {
    let mut build = RenameBuildEvent {
        template_string: request.template_string,
        rename_dict,
        source_path: request.source_path,
        source_item: request.source_item,
    };
    hooks.rename_build(&mut build);
    let rename_dict = build.rename_dict;
    let mut render_str = jinja::render(request.template_string, rename_dict.template_value())?;
    let root = request.path.map(pypath::normalize);
    let mut event = RenameEvent {
        template_string: request.template_string,
        rename_dict: &rename_dict,
        render_str: render_str.clone(),
        path: root.as_deref(),
        source_path: request.source_path,
        source_item: request.source_item,
        updated: false,
        updated_str: None,
        source: None,
    };
    hooks.rename(&mut event);
    if event.updated
        && let Some(updated) = event.updated_str.filter(|s| !s.is_empty())
    {
        render_str = updated;
    }
    match root {
        Some(root) => {
            let target = pypath::join(&root, &render_str);
            ensure_path_within_root(&root, &target).map_err(RenameError::Invalid)
        }
        None => Ok(pypath::normalize(&render_str)),
    }
}
