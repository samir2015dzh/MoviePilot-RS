//! 命名模板与目录规则（工单 #42；对应 Python `TransHandler.get_rename_path`/`get_naming_dict`/
//! `get_dest_path`/`get_dest_dir` 与 `plan_transfer` 的目标路径计算、`FileManagerModule.recommend_name`、
//! `TemplateContextBuilder`、`DirectoryHelper` 与分类引用解析）。
//!
//! - [`jinja`]：与 jinja2 默认 `Template` 语义对齐的 minijinja 环境。
//! - [`context`]：模板上下文（[`context::build_context`] 供命名与后续通知模板共用）与命名上下文
//!   [`context::naming_dict`]（安全分类路径、去掉通用 `media_source`/`media_id`）。
//! - [`rename`]：[`rename::get_rename_path`] 渲染模板并经 [`rename::RenameHooks`] 发送构建/改写事件，
//!   给出根目录时校验结果不越界。
//! - [`category`]：分类引用解析（稳定 ID、兼容路径、降级）、路径段校验与 `ensure_path_within_root`。
//! - [`directory`]：[`directory::DirectoryHelper`]（下载/媒体库目录匹配、按保存路径与任务路径匹配、
//!   同盘优先）、媒体库与下载目录拼装、`get_media_root_path`。
//! - [`target`]：整理目标路径（电视剧原盘 `Disc N` 目录、字幕语言后缀、图片保留原名、特典跳过）。
//!
//! 契约基准：`contracts/naming/*.json` 由 `scripts/export_naming_contract.py` 运行 Python 实现导出，
//! 本 crate 与 `mp-api`（`/api/v1/transfer/name*`、递归改名）的测试逐项回放。
//!
//! # 与 Python 版的有意差异
//!
//! - 模板引擎换成 minijinja（见 [`jinja`] 的已知差异：不支持字符串 `%` 运算符；对未定义变量切片
//!   得到空列表而不是报错；`~` 拼接 `None`/布尔值写成 `none`/`true`；错误消息文字不同，只保证同样
//!   报错，未知过滤器与测试的消息与 jinja2 一致）。
//! - 插件事件 `TransferRenameBuild`/`TransferRename` 改为同步 [`rename::RenameHooks`]；插件系统尚未
//!   移植，生产环境不做改动。构建事件里对上下文的修改总会生效（Python 只有订阅者返回事件时才采用
//!   替换后的字典，但就地修改同样生效）。
//! - 上下文的原始对象（`__meta__`、`__mediainfo__`、`__episodes_info__`）在模板中是字段与派生属性
//!   组成的字典，不是 Python 对象：不能调用对象方法，枚举字段（如 `__mediainfo__.type`）是取值
//!   （`电影`）而不是 `MediaType.MOVIE`。
//! - 上下文的种子（`torrentinfo`）与整理结果（`transferinfo`）字段留给通知相关工单。
//! - 分类只按已有引用解析：媒体的 `classification` 由 `mp-classify` 的规则求值（#43）在识别时写入，
//!   没有时走 `library_category`/`category` 兼容路径。
//! - 集数定位规则（`FormatParser`/`EpisodeFormatRuleHelper`）不在本工单范围（`/transfer/name*` 不使用），
//!   随手动整理（#47）移植。

pub mod category;
pub mod context;
pub mod directory;
pub mod jinja;
pub mod pypath;
pub mod rename;
pub mod target;

use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use serde_json::Value;

pub use category::{CategoryResolution, CategoryResolver, ensure_path_within_root};
pub use context::{NamingContext, build_context, naming_dict};
pub use directory::{DeviceTopology, DirQuery, DirectoryConf, DirectoryHelper, DiskTopology};
pub use rename::{
    NoRenameHooks, RenameBuildEvent, RenameError, RenameEvent, RenameHooks, RenameRequest,
    get_rename_path,
};
pub use target::{TargetError, TargetPlan, TargetRequest};

/// 命名相关配置（Python 运行期设置 `MOVIE_RENAME_FORMAT`/`TV_RENAME_FORMAT`/`DEFAULT_SUB` 与
/// `RMT_MEDIAEXT`/`RMT_SUBEXT`/`RMT_AUDIOEXT`）及实例主机名。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NamingSettings {
    /// 电影重命名格式（原文）。
    pub movie_rename_format: String,
    /// 电视剧重命名格式（原文）。
    pub tv_rename_format: String,
    /// 默认字幕语言（`zh-cn`/`zh-tw`/`ja`/`eng`）。
    pub default_sub: Option<String>,
    /// 媒体文件扩展名（带点、小写）。
    pub media_extensions: Vec<String>,
    /// 字幕文件扩展名。
    pub subtitle_extensions: Vec<String>,
    /// 音轨文件扩展名。
    pub audio_extensions: Vec<String>,
    /// 模板变量 `instance_name`（Python `socket.gethostname()`）。
    pub instance_name: String,
}

impl NamingSettings {
    /// 从配置构造。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, instance_name: &str) -> Self {
        Self {
            movie_rename_format: settings.movie_rename_format.clone(),
            tv_rename_format: settings.tv_rename_format.clone(),
            default_sub: settings.default_sub.clone(),
            media_extensions: settings.rmt_mediaext.clone(),
            subtitle_extensions: settings.rmt_subext.clone(),
            audio_extensions: settings.rmt_audioext.clone(),
            instance_name: instance_name.to_owned(),
        }
    }

    /// `RENAME_FORMAT(media_type)`：电视剧用电视剧格式，其余用电影格式，并规范分隔符。
    #[must_use]
    pub fn rename_format(&self, media_type: Option<MediaType>) -> String {
        mp_config::normalize_rename_format(if media_type == Some(MediaType::Tv) {
            &self.tv_rename_format
        } else {
            &self.movie_rename_format
        })
    }
}

/// 命名入口：配置、分类解析器与插件钩子。
#[derive(Clone, Copy)]
pub struct Namer<'a> {
    /// 命名配置。
    pub settings: &'a NamingSettings,
    /// 分类解析器。
    pub resolver: &'a CategoryResolver,
    /// 命名事件订阅者。
    pub hooks: &'a dyn RenameHooks,
}

impl Namer<'_> {
    /// `get_naming_dict`。
    pub fn naming_dict(
        &self,
        meta: &MetaInfo,
        media: &MediaInfo,
        file_ext: Option<&str>,
        episodes: Option<&[Value]>,
    ) -> Result<NamingContext, RenameError> {
        context::naming_dict(
            meta,
            media,
            file_ext,
            episodes,
            self.resolver,
            &self.settings.instance_name,
        )
        .map_err(RenameError::Invalid)
    }

    /// `get_rename_path`。
    pub fn rename_path(
        &self,
        request: RenameRequest<'_>,
        context: NamingContext,
    ) -> Result<String, RenameError> {
        get_rename_path(request, context, self.hooks)
    }

    /// `FileManagerModule.recommend_name`：按媒体类型的重命名格式渲染推荐的相对路径；元数据标题的
    /// 后缀是媒体、音轨或字幕扩展名时作为 `fileExt`。
    pub fn recommend_name(
        &self,
        meta: &MetaInfo,
        media: &MediaInfo,
        episodes: Option<&[Value]>,
    ) -> Result<String, RenameError> {
        let rename_format = self.settings.rename_format(media.media_type());
        let raw_suffix = pypath::suffix(&meta.title);
        let lower = raw_suffix.to_lowercase();
        let supported = self
            .settings
            .media_extensions
            .iter()
            .chain(&self.settings.audio_extensions)
            .chain(&self.settings.subtitle_extensions)
            .any(|ext| ext.to_lowercase() == lower);
        let file_ext = if !raw_suffix.is_empty() && supported {
            raw_suffix
        } else {
            String::new()
        };
        let context = self.naming_dict(meta, media, Some(&file_ext), episodes)?;
        self.rename_path(
            RenameRequest {
                template_string: &rename_format,
                path: None,
                source_path: None,
                source_item: None,
            },
            context,
        )
    }
}

/// 推荐名称时 TMDB 集信息所在季：媒体季号，否则元数据季号（纯数字），否则第 1 季（Python
/// `TransferChain.recommend_name`）。
#[must_use]
pub fn episodes_season(meta: &MetaInfo, media: &MediaInfo) -> i64 {
    if let Some(season) = media.season().and_then(Value::as_i64) {
        return season;
    }
    let seq = meta.season_seq();
    if !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()) {
        return seq.parse().unwrap_or(1);
    }
    1
}
