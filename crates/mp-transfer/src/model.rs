//! 整理规划输入、计划项、旧 provider 引用与调用快照、计划检查点和准入事实（Python
//! `app/application/transfer/models.py` 的 `TransferPlanningInput`、`TransferPlanItem`、
//! `TransferProviderReference`、`TransferProviderInvocationSnapshot`、`TransferPlanCheckpoint`、
//! `TransferAdmission`）。
//!
//! `from_payload` 的校验顺序与错误文字和 Python 相同（先按构造参数顺序读取各字段，再执行
//! `__post_init__` 的校验）；`to_payload` 的键顺序与 Python 相同，指纹是规范 JSON 的 SHA-256。

use mp_storage::instances::StorageSnapshot;
use serde_json::{Map, Value};

use crate::classification::{self, ClassificationSnapshot};
use crate::codec::{
    JsonMap, bool_field, bool_value, canonical_json, field_type_error, fingerprint, map_value,
    maps_value, optional_text, read_json_mapping, read_json_tuple, text_value, truthy,
    version_field,
};
use crate::error::{TransferError, TransferResult};

/// 任务已持久接纳，尚未生成可执行计划。
pub const TRANSFER_ADMISSION_ACCEPTED: &str = "accepted";
/// 已冻结旧插件提供方和调用输入，等待提供方完成规划或执行。
pub const TRANSFER_ADMISSION_PROVIDER_PENDING: &str = "provider_pending";
/// 完整计划已持久化，恢复时直接使用检查点。
pub const TRANSFER_ADMISSION_PLANNED: &str = "planned";
/// 允许被 worker 认领的稳定业务状态（顺序与 Python `_recoverable_states` 相同）。
pub const RECOVERABLE_STATES: [&str; 3] = [
    TRANSFER_ADMISSION_ACCEPTED,
    TRANSFER_ADMISSION_PROVIDER_PENDING,
    TRANSFER_ADMISSION_PLANNED,
];
/// 整理规划输入的当前持久格式版本。
pub const TRANSFER_PLANNING_INPUT_VERSION: i64 = 1;
/// 当前整理计划版本（含同存储原生改名覆盖策略）。
pub const TRANSFER_PLAN_CHECKPOINT_VERSION: i64 = 3;
/// 含最终分类快照、沿用旧覆盖搬运策略的上一整理计划版本。
pub const TRANSFER_PLAN_CHECKPOINT_CLASSIFICATION_VERSION: i64 = 2;
/// 仍可读取、不含最终分类快照的历史整理计划版本。
pub const TRANSFER_PLAN_CHECKPOINT_LEGACY_VERSION: i64 = 1;
/// 旧插件调用参数快照的当前格式版本。
pub const TRANSFER_PROVIDER_INVOCATION_VERSION: i64 = 1;

const INPUT_OWNER: &str = "整理规划输入";
const CHECKPOINT_OWNER: &str = "整理计划检查点";
const ITEM_OWNER: &str = "整理计划项";

/// 可跨重启重放的版本化整理规划输入。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq)]
pub struct TransferPlanningInput {
    /// 源文件项快照（必须含存储与路径）。
    pub source_fileitem: JsonMap,
    /// 发布名元数据快照。
    pub meta: Option<JsonMap>,
    /// 媒体详情快照。
    pub mediainfo: Option<JsonMap>,
    /// 目标资源目录配置快照。
    pub target_directory: Option<JsonMap>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 目标路径。
    pub target_path: Option<String>,
    /// 调用方要求的整理方式。
    pub requested_transfer_type: Option<String>,
    /// 媒体身份来源。
    pub media_source: Option<String>,
    /// 媒体原生标识。
    pub media_id: Option<String>,
    /// 目标媒体类型。
    pub media_type: Option<String>,
    /// 是否刮削。
    pub need_scrape: bool,
    /// 是否重命名。
    pub need_rename: bool,
    /// 是否通知。
    pub need_notify: bool,
    /// 覆盖策略。
    pub overwrite_mode: Option<String>,
    /// 剧集详情快照。
    pub episodes_info: Vec<JsonMap>,
    /// 是否仅预览。
    pub preview: bool,
    /// 影响规划的附加选项。
    pub options: JsonMap,
    /// 持久结构版本。
    pub schema_version: i64,
}

impl TransferPlanningInput {
    /// 只含源文件快照、其余取默认值的输入（构造后须经 [`Self::validate`]）。
    #[must_use]
    pub fn new(source_fileitem: JsonMap) -> Self {
        Self {
            source_fileitem,
            meta: None,
            mediainfo: None,
            target_directory: None,
            target_storage: None,
            target_path: None,
            requested_transfer_type: None,
            media_source: None,
            media_id: None,
            media_type: None,
            need_scrape: false,
            need_rename: true,
            need_notify: true,
            overwrite_mode: None,
            episodes_info: Vec::new(),
            preview: false,
            options: Map::new(),
            schema_version: TRANSFER_PLANNING_INPUT_VERSION,
        }
    }

    /// `__post_init__`：拒绝未知版本、无效存储身份快照或缺少源文件身份的输入。
    pub fn validate(&self) -> TransferResult<()> {
        if self.schema_version != TRANSFER_PLANNING_INPUT_VERSION {
            return Err(TransferError::invalid(format!(
                "不支持的整理规划输入版本: {}",
                self.schema_version
            )));
        }
        if let Some(identity) = self.options.get("_storage_identity") {
            StorageSnapshot::from_payload(identity)
                .map_err(|error| TransferError::invalid(error.0))?;
        }
        let storage = self.source_fileitem.get("storage").and_then(Value::as_str);
        let path = self.source_fileitem.get("path").and_then(Value::as_str);
        if storage.is_none_or(str::is_empty) || path.is_none_or(str::is_empty) {
            return Err(TransferError::invalid("整理规划输入缺少源文件存储或路径"));
        }
        Ok(())
    }

    /// `from_payload`：从受版本约束的 JSON 对象恢复规划输入。
    pub fn from_payload(payload: &Value) -> TransferResult<Self> {
        let Value::Object(payload) = payload else {
            return Err(TransferError::invalid("整理规划输入必须是 JSON 对象"));
        };
        let source_fileitem = read_json_mapping(payload, "source_fileitem")?
            .ok_or_else(|| TransferError::invalid("整理规划输入缺少 source_fileitem"))?;
        let meta = read_json_mapping(payload, "meta")?;
        let mediainfo = read_json_mapping(payload, "mediainfo")?;
        let target_directory = read_json_mapping(payload, "target_directory")?;
        let text = |key: &str| optional_text(payload, key, None, INPUT_OWNER);
        let target_storage = text("target_storage")?;
        let target_path = text("target_path")?;
        let requested_transfer_type = text("requested_transfer_type")?;
        let media_source = text("media_source")?;
        let media_id = text("media_id")?;
        let media_type = text("media_type")?;
        let need_scrape = bool_field(payload, "need_scrape", false, INPUT_OWNER)?;
        let need_rename = bool_field(payload, "need_rename", true, INPUT_OWNER)?;
        let need_notify = bool_field(payload, "need_notify", true, INPUT_OWNER)?;
        let overwrite_mode = text("overwrite_mode")?;
        let episodes_info = read_json_tuple(payload, "episodes_info")?;
        let preview = bool_field(payload, "preview", false, INPUT_OWNER)?;
        let options = read_json_mapping(payload, "options")?.unwrap_or_default();
        let schema_version = version_field(payload, "schema_version")
            .map_err(|raw| TransferError::invalid(format!("不支持的整理规划输入版本: {raw}")))?;
        let input = Self {
            source_fileitem,
            meta,
            mediainfo,
            target_directory,
            target_storage,
            target_path,
            requested_transfer_type,
            media_source,
            media_id,
            media_type,
            need_scrape,
            need_rename,
            need_notify,
            overwrite_mode,
            episodes_info,
            preview,
            options,
            schema_version,
        };
        input.validate()?;
        Ok(input)
    }

    /// `to_payload`：字段稳定的 JSON 投影。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("schema_version".into(), Value::from(self.schema_version));
        out.insert(
            "source_fileitem".into(),
            Value::Object(self.source_fileitem.clone()),
        );
        out.insert("meta".into(), map_value(self.meta.as_ref()));
        out.insert("mediainfo".into(), map_value(self.mediainfo.as_ref()));
        out.insert(
            "target_directory".into(),
            map_value(self.target_directory.as_ref()),
        );
        out.insert(
            "target_storage".into(),
            text_value(self.target_storage.as_deref()),
        );
        out.insert(
            "target_path".into(),
            text_value(self.target_path.as_deref()),
        );
        out.insert(
            "requested_transfer_type".into(),
            text_value(self.requested_transfer_type.as_deref()),
        );
        out.insert(
            "media_source".into(),
            text_value(self.media_source.as_deref()),
        );
        out.insert("media_id".into(), text_value(self.media_id.as_deref()));
        out.insert("media_type".into(), text_value(self.media_type.as_deref()));
        out.insert("need_scrape".into(), Value::Bool(self.need_scrape));
        out.insert("need_rename".into(), Value::Bool(self.need_rename));
        out.insert("need_notify".into(), Value::Bool(self.need_notify));
        out.insert(
            "overwrite_mode".into(),
            text_value(self.overwrite_mode.as_deref()),
        );
        out.insert("episodes_info".into(), maps_value(&self.episodes_info));
        out.insert("preview".into(), Value::Bool(self.preview));
        out.insert("options".into(), Value::Object(self.options.clone()));
        out
    }

    /// 规范 JSON 的 SHA-256 指纹。
    #[must_use]
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.to_payload())
    }

    /// 源文件存储（已校验非空）。
    #[must_use]
    pub fn source_storage(&self) -> &str {
        self.source_fileitem
            .get("storage")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// 源文件路径（已校验非空）。
    #[must_use]
    pub fn source_path(&self) -> &str {
        self.source_fileitem
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// 是否携带可直接恢复的领域上下文（元数据、媒体或剧集）。
    #[must_use]
    pub fn has_context(&self) -> bool {
        self.meta.as_ref().is_some_and(|m| !m.is_empty())
            || self.mediainfo.as_ref().is_some_and(|m| !m.is_empty())
            || !self.episodes_info.is_empty()
    }
}

/// 规划后按序执行的一条叶子文件操作。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferPlanItem {
    /// 从 0 开始的连续序号。
    pub sequence: i64,
    /// 源文件项快照。
    pub source_fileitem: JsonMap,
    /// 目标存储。
    pub target_storage: String,
    /// 目标路径。
    pub target_path: String,
    /// 动作（默认 `transfer`）。
    pub action: String,
}

impl TransferPlanItem {
    /// `__post_init__`。
    pub fn validate(&self) -> TransferResult<()> {
        if self.sequence < 0 {
            return Err(TransferError::invalid("整理计划项序号不能小于零"));
        }
        if self.target_storage.is_empty() || self.target_path.is_empty() || self.action.is_empty() {
            return Err(TransferError::invalid("整理计划项缺少目标身份或动作"));
        }
        if !truthy(self.source_fileitem.get("storage")) || !truthy(self.source_fileitem.get("path"))
        {
            return Err(TransferError::invalid("整理计划项缺少源文件身份"));
        }
        Ok(())
    }

    /// `from_payload`。
    pub fn from_payload(payload: &JsonMap) -> TransferResult<Self> {
        let source_fileitem = read_json_mapping(payload, "source_fileitem")?
            .ok_or_else(|| TransferError::invalid("整理计划项缺少 source_fileitem"))?;
        let sequence = match payload.get("sequence") {
            None => -1,
            Some(Value::Number(number)) if number.is_i64() => number.as_i64().unwrap_or(-1),
            Some(_) => return Err(field_type_error(ITEM_OWNER, "sequence")),
        };
        let text = |key: &str, default: &str| {
            optional_text(payload, key, Some(default), ITEM_OWNER)?
                .ok_or_else(|| field_type_error(ITEM_OWNER, key))
        };
        let item = Self {
            sequence,
            source_fileitem,
            target_storage: text("target_storage", "")?,
            target_path: text("target_path", "")?,
            action: text("action", "transfer")?,
        };
        item.validate()?;
        Ok(item)
    }

    /// `to_payload`。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("sequence".into(), Value::from(self.sequence));
        out.insert(
            "source_fileitem".into(),
            Value::Object(self.source_fileitem.clone()),
        );
        out.insert(
            "target_storage".into(),
            Value::String(self.target_storage.clone()),
        );
        out.insert(
            "target_path".into(),
            Value::String(self.target_path.clone()),
        );
        out.insert("action".into(), Value::String(self.action.clone()));
        out
    }
}

/// 可持久化的旧 transfer 提供方引用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProviderReference {
    /// 插件标识。
    pub plugin_id: String,
    /// 插件展示名称。
    pub plugin_name: String,
    /// 调用方法（固定为 `transfer`）。
    pub method: String,
}

impl TransferProviderReference {
    /// `from_payload`。
    pub fn from_payload(payload: &Value) -> TransferResult<Self> {
        let Value::Object(payload) = payload else {
            return Err(TransferError::invalid(
                "旧 transfer provider 引用必须是 JSON 对象",
            ));
        };
        let nonblank = |key: &str| -> TransferResult<String> {
            match payload.get(key) {
                Some(Value::String(text)) if !mp_media::text::py_strip(text).is_empty() => {
                    Ok(text.clone())
                }
                _ => Err(TransferError::invalid(format!(
                    "旧 transfer provider 的 {key} 必须是非空字符串"
                ))),
            }
        };
        let plugin_id = nonblank("plugin_id")?;
        let plugin_name = nonblank("plugin_name")?;
        match payload.get("method") {
            None => {}
            Some(Value::String(method)) if method == "transfer" => {}
            Some(_) => {
                return Err(TransferError::invalid(
                    "旧 transfer provider 的 method 必须是 transfer",
                ));
            }
        }
        Ok(Self {
            plugin_id,
            plugin_name,
            method: "transfer".into(),
        })
    }

    /// `to_payload`。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("plugin_id".into(), Value::String(self.plugin_id.clone()));
        out.insert(
            "plugin_name".into(),
            Value::String(self.plugin_name.clone()),
        );
        out.insert("method".into(), Value::String(self.method.clone()));
        out
    }
}

/// 冻结旧 transfer ABI 中可跨重启恢复的参数值。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferProviderInvocationSnapshot {
    /// 源文件项快照。
    pub fileitem: JsonMap,
    /// 元数据快照。
    pub meta: Option<JsonMap>,
    /// 元数据对象种类。
    pub meta_kind: Option<String>,
    /// 媒体快照。
    pub mediainfo: Option<JsonMap>,
    /// 媒体对象种类。
    pub mediainfo_kind: Option<String>,
    /// 目标目录配置快照。
    pub target_directory: Option<JsonMap>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 目标路径。
    pub target_path: Option<String>,
    /// 整理方式。
    pub transfer_type: Option<String>,
    /// 是否刮削（保留 `None` 与 `false` 的差异）。
    pub scrape: Option<bool>,
    /// 是否按类型建目录。
    pub library_type_folder: Option<bool>,
    /// 是否按分类建目录。
    pub library_category_folder: Option<bool>,
    /// 剧集详情快照。
    pub episodes_info: Vec<JsonMap>,
    /// 是否仅预览。
    pub preview: bool,
    /// 结构版本。
    pub schema_version: i64,
}

impl TransferProviderInvocationSnapshot {
    /// `from_payload`：严格恢复调用快照。
    pub fn from_payload(payload: &Value) -> TransferResult<Self> {
        let Value::Object(payload) = payload else {
            return Err(TransferError::invalid(
                "旧 transfer provider 调用快照必须是 JSON 对象",
            ));
        };
        let fileitem = read_json_mapping(payload, "fileitem")?
            .ok_or_else(|| TransferError::invalid("旧 transfer provider 调用快照缺少 fileitem"))?;
        let meta = read_json_mapping(payload, "meta")?;
        let mediainfo = read_json_mapping(payload, "mediainfo")?;
        let target_directory = read_json_mapping(payload, "target_directory")?;
        let episodes_info = read_json_tuple(payload, "episodes_info")?;
        let version = version_field(payload, "schema_version").map_err(|raw| {
            TransferError::invalid(format!("不支持的旧 transfer provider 调用快照版本: {raw}"))
        })?;
        if version != TRANSFER_PROVIDER_INVOCATION_VERSION {
            return Err(TransferError::invalid(format!(
                "不支持的旧 transfer provider 调用快照版本: {version}"
            )));
        }
        if !truthy(fileitem.get("storage")) || !truthy(fileitem.get("path")) {
            return Err(TransferError::invalid(
                "旧 transfer provider 调用快照缺少源文件身份",
            ));
        }
        let kind = |key: &str| -> TransferResult<Option<String>> {
            match payload.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
                Some(_) => Err(TransferError::invalid(
                    "旧 transfer provider 调用快照类型必须是非空字符串",
                )),
            }
        };
        let meta_kind = kind("meta_kind")?;
        let mediainfo_kind = kind("mediainfo_kind")?;
        let text = |key: &str| -> TransferResult<Option<String>> {
            match payload.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(TransferError::invalid(
                    "旧 transfer provider 可选文本参数必须是字符串或 None",
                )),
            }
        };
        let target_storage = text("target_storage")?;
        let target_path = text("target_path")?;
        let transfer_type = text("transfer_type")?;
        let flag = |key: &str| -> TransferResult<Option<bool>> {
            match payload.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Bool(flag)) => Ok(Some(*flag)),
                Some(_) => Err(TransferError::invalid(
                    "旧 transfer provider 可选布尔参数必须是 bool 或 None",
                )),
            }
        };
        let scrape = flag("scrape")?;
        let library_type_folder = flag("library_type_folder")?;
        let library_category_folder = flag("library_category_folder")?;
        let preview = match payload.get("preview") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(TransferError::invalid(
                    "旧 transfer provider preview 参数必须是 bool",
                ));
            }
        };
        Ok(Self {
            fileitem,
            meta,
            meta_kind,
            mediainfo,
            mediainfo_kind,
            target_directory,
            target_storage,
            target_path,
            transfer_type,
            scrape,
            library_type_folder,
            library_category_folder,
            episodes_info,
            preview,
            schema_version: version,
        })
    }

    /// `to_payload`。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("schema_version".into(), Value::from(self.schema_version));
        out.insert("fileitem".into(), Value::Object(self.fileitem.clone()));
        out.insert("meta".into(), map_value(self.meta.as_ref()));
        out.insert("meta_kind".into(), text_value(self.meta_kind.as_deref()));
        out.insert("mediainfo".into(), map_value(self.mediainfo.as_ref()));
        out.insert(
            "mediainfo_kind".into(),
            text_value(self.mediainfo_kind.as_deref()),
        );
        out.insert(
            "target_directory".into(),
            map_value(self.target_directory.as_ref()),
        );
        out.insert(
            "target_storage".into(),
            text_value(self.target_storage.as_deref()),
        );
        out.insert(
            "target_path".into(),
            text_value(self.target_path.as_deref()),
        );
        out.insert(
            "transfer_type".into(),
            text_value(self.transfer_type.as_deref()),
        );
        out.insert("scrape".into(), bool_value(self.scrape));
        out.insert(
            "library_type_folder".into(),
            bool_value(self.library_type_folder),
        );
        out.insert(
            "library_category_folder".into(),
            bool_value(self.library_category_folder),
        );
        out.insert("episodes_info".into(), maps_value(&self.episodes_info));
        out.insert("preview".into(), Value::Bool(self.preview));
        out
    }
}

/// 无需重触发识别或重命名即可执行的完整有序计划。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq)]
pub struct TransferPlanCheckpoint {
    /// 生成该计划的输入快照。
    pub planning_input: TransferPlanningInput,
    /// 目标存储（`None` 对应持久 `null`）。
    pub target_storage: Option<String>,
    /// 目标根路径。
    pub root_target_path: Option<String>,
    /// 最终整理路径。
    pub final_target_path: Option<String>,
    /// 已解析的整理方式。
    pub resolved_transfer_type: Option<String>,
    /// 按执行顺序的计划项。
    pub items: Vec<TransferPlanItem>,
    /// 规划时确定的最终分类。
    pub classification_snapshot: ClassificationSnapshot,
    /// 已解析元数据快照。
    pub resolved_meta: Option<JsonMap>,
    /// 元数据对象种类。
    pub resolved_meta_kind: Option<String>,
    /// 已识别媒体快照。
    pub resolved_mediainfo: Option<JsonMap>,
    /// 媒体对象种类。
    pub resolved_mediainfo_kind: Option<String>,
    /// 剧集详情快照。
    pub resolved_episodes_info: Vec<JsonMap>,
    /// 本轮规划选定的旧插件提供方。
    pub legacy_transfer_providers: Vec<TransferProviderReference>,
    /// 调用旧提供方所需的完整输入。
    pub provider_invocation: Option<TransferProviderInvocationSnapshot>,
    /// 执行前清理是否已完成。
    pub pre_execution_cleanup_completed: bool,
    /// 是否刮削。
    pub need_scrape: bool,
    /// 是否重命名。
    pub need_rename: bool,
    /// 是否通知。
    pub need_notify: bool,
    /// 覆盖策略。
    pub overwrite_mode: Option<String>,
    /// 是否仅预览。
    pub preview: bool,
    /// 未产生外部操作的原因。
    pub skip_reason: Option<String>,
    /// 业务拒绝原因。
    pub rejection_error: Option<String>,
    /// 结构版本。
    pub schema_version: i64,
}

fn nonempty(value: Option<&String>) -> bool {
    value.is_some_and(|text| !text.is_empty())
}

impl TransferPlanCheckpoint {
    /// 以当前版本构造的宿主计划（其余字段为 Python 默认值，构造后须经 [`Self::validate`]）。
    #[must_use]
    pub fn new(planning_input: TransferPlanningInput) -> Self {
        Self {
            planning_input,
            target_storage: Some(String::new()),
            root_target_path: Some(String::new()),
            final_target_path: Some(String::new()),
            resolved_transfer_type: Some(String::new()),
            items: Vec::new(),
            classification_snapshot: ClassificationSnapshot::default(),
            resolved_meta: None,
            resolved_meta_kind: None,
            resolved_mediainfo: None,
            resolved_mediainfo_kind: None,
            resolved_episodes_info: Vec::new(),
            legacy_transfer_providers: Vec::new(),
            provider_invocation: None,
            pre_execution_cleanup_completed: false,
            need_scrape: false,
            need_rename: false,
            need_notify: true,
            overwrite_mode: None,
            preview: false,
            skip_reason: None,
            rejection_error: None,
            schema_version: TRANSFER_PLAN_CHECKPOINT_VERSION,
        }
    }

    /// 是否只冻结了提供方调用、尚未生成宿主计划。
    #[must_use]
    pub fn is_provider_pending(&self) -> bool {
        self.provider_invocation.is_some()
    }

    /// `__post_init__`：版本、目标身份与计划项顺序组成完整检查点。
    pub fn validate(&self) -> TransferResult<()> {
        if !matches!(
            self.schema_version,
            TRANSFER_PLAN_CHECKPOINT_LEGACY_VERSION
                | TRANSFER_PLAN_CHECKPOINT_CLASSIFICATION_VERSION
                | TRANSFER_PLAN_CHECKPOINT_VERSION
        ) {
            return Err(TransferError::invalid(format!(
                "不支持的整理计划检查点版本: {}",
                self.schema_version
            )));
        }
        let mut seen = std::collections::HashSet::new();
        if !self
            .legacy_transfer_providers
            .iter()
            .all(|provider| seen.insert(provider.plugin_id.as_str()))
        {
            return Err(TransferError::invalid(
                "整理计划的旧 transfer provider plugin_id 不能重复",
            ));
        }
        if [&self.resolved_meta_kind, &self.resolved_mediainfo_kind]
            .iter()
            .any(|kind| kind.as_ref().is_some_and(String::is_empty))
        {
            return Err(TransferError::invalid(
                "整理计划的已解析上下文类型必须是非空字符串",
            ));
        }
        if let Some(invocation) = &self.provider_invocation {
            if self.legacy_transfer_providers.is_empty() {
                return Err(TransferError::invalid(
                    "provider_pending 检查点缺少冻结 provider",
                ));
            }
            if self.pre_execution_cleanup_completed {
                return Err(TransferError::invalid(
                    "provider_pending 提交时 cleanup 尚未执行",
                ));
            }
            if invocation.meta.as_ref().is_none_or(Map::is_empty)
                || !nonempty(invocation.meta_kind.as_ref())
                || invocation.mediainfo.as_ref().is_none_or(Map::is_empty)
                || !nonempty(invocation.mediainfo_kind.as_ref())
            {
                return Err(TransferError::invalid(
                    "provider_pending 检查点缺少可重放的媒体上下文",
                ));
            }
            if nonempty(self.target_storage.as_ref())
                || nonempty(self.root_target_path.as_ref())
                || nonempty(self.final_target_path.as_ref())
                || nonempty(self.resolved_transfer_type.as_ref())
                || !self.items.is_empty()
                || nonempty(self.skip_reason.as_ref())
                || nonempty(self.rejection_error.as_ref())
            {
                return Err(TransferError::invalid(
                    "provider_pending 检查点不得包含宿主执行计划",
                ));
            }
        } else {
            if !nonempty(self.target_storage.as_ref())
                || !nonempty(self.root_target_path.as_ref())
                || !nonempty(self.final_target_path.as_ref())
            {
                return Err(TransferError::invalid("整理计划检查点缺少目标身份"));
            }
            if !nonempty(self.resolved_transfer_type.as_ref()) {
                return Err(TransferError::invalid("整理计划检查点缺少已解析的整理方式"));
            }
        }
        if let Some(error) = &self.rejection_error
            && (mp_media::text::py_strip(error).is_empty() || !self.items.is_empty())
        {
            return Err(TransferError::invalid(
                "整理拒绝检查点必须包含非空错误且不得包含文件步骤",
            ));
        }
        if !self
            .items
            .iter()
            .zip(0_i64..)
            .all(|(item, index)| item.sequence == index)
        {
            return Err(TransferError::invalid(
                "整理计划项必须按从零开始的连续序号保存",
            ));
        }
        if self.provider_invocation.is_none()
            && self.items.is_empty()
            && !self.preview
            && !nonempty(self.skip_reason.as_ref())
            && !nonempty(self.rejection_error.as_ref())
        {
            return Err(TransferError::invalid("非预览空计划必须记录合法跳过原因"));
        }
        Ok(())
    }

    /// `from_payload`：从受版本约束的 JSON 对象恢复完整执行检查点。
    #[allow(clippy::too_many_lines)]
    pub fn from_payload(payload: &Value) -> TransferResult<Self> {
        let Value::Object(payload) = payload else {
            return Err(TransferError::invalid("整理计划检查点必须是 JSON 对象"));
        };
        let input_payload = read_json_mapping(payload, "planning_input")?
            .ok_or_else(|| TransferError::invalid("整理计划检查点缺少 planning_input"))?;
        let item_payloads = match payload.get("items") {
            None => Vec::new(),
            Some(Value::Array(items)) if items.iter().all(Value::is_object) => {
                items.iter().filter_map(Value::as_object).cloned().collect()
            }
            Some(_) => {
                return Err(TransferError::invalid(
                    "整理计划检查点 items 必须是 JSON 对象数组",
                ));
            }
        };
        let provider_payloads = match payload.get("legacy_transfer_providers") {
            None => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => {
                return Err(TransferError::invalid(
                    "整理计划检查点 legacy_transfer_providers 必须是 JSON 对象数组",
                ));
            }
        };
        let invocation_payload = match payload.get("provider_invocation") {
            None | Some(Value::Null) => None,
            Some(value @ Value::Object(_)) => Some(value),
            Some(_) => {
                return Err(TransferError::invalid(
                    "整理计划检查点 provider_invocation 必须是 JSON 对象",
                ));
            }
        };
        let schema_version = version_field(payload, "schema_version")
            .map_err(|raw| TransferError::invalid(format!("不支持的整理计划检查点版本: {raw}")))?;
        let classification_snapshot = match schema_version {
            TRANSFER_PLAN_CHECKPOINT_CLASSIFICATION_VERSION | TRANSFER_PLAN_CHECKPOINT_VERSION => {
                classification::read_snapshot(payload.get("classification_snapshot"), true)?
            }
            TRANSFER_PLAN_CHECKPOINT_LEGACY_VERSION => classification::legacy_snapshot(payload),
            other => {
                return Err(TransferError::invalid(format!(
                    "不支持的整理计划检查点版本: {other}"
                )));
            }
        };
        let planning_input = TransferPlanningInput::from_payload(&Value::Object(input_payload))?;
        let text = |key: &str, default: Option<&str>| {
            optional_text(payload, key, default, CHECKPOINT_OWNER)
        };
        let target_storage = text("target_storage", Some(""))?;
        let root_target_path = text("root_target_path", Some(""))?;
        let final_target_path = text("final_target_path", Some(""))?;
        let resolved_transfer_type = text("resolved_transfer_type", Some(""))?;
        let items = item_payloads
            .iter()
            .map(TransferPlanItem::from_payload)
            .collect::<TransferResult<Vec<_>>>()?;
        let resolved_meta = read_json_mapping(payload, "resolved_meta")?;
        let resolved_meta_kind = kind_field(payload, "resolved_meta_kind")?;
        let resolved_mediainfo = read_json_mapping(payload, "resolved_mediainfo")?;
        let resolved_mediainfo_kind = kind_field(payload, "resolved_mediainfo_kind")?;
        let resolved_episodes_info = read_json_tuple(payload, "resolved_episodes_info")?;
        let legacy_transfer_providers = provider_payloads
            .iter()
            .map(TransferProviderReference::from_payload)
            .collect::<TransferResult<Vec<_>>>()?;
        let provider_invocation = invocation_payload
            .map(TransferProviderInvocationSnapshot::from_payload)
            .transpose()?;
        let pre_execution_cleanup_completed = match payload.get("pre_execution_cleanup_completed") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(TransferError::invalid(
                    "整理计划预执行 cleanup 完成标记必须是 bool",
                ));
            }
        };
        let checkpoint = Self {
            planning_input,
            target_storage,
            root_target_path,
            final_target_path,
            resolved_transfer_type,
            items,
            classification_snapshot,
            resolved_meta,
            resolved_meta_kind,
            resolved_mediainfo,
            resolved_mediainfo_kind,
            resolved_episodes_info,
            legacy_transfer_providers,
            provider_invocation,
            pre_execution_cleanup_completed,
            need_scrape: bool_field(payload, "need_scrape", false, CHECKPOINT_OWNER)?,
            need_rename: bool_field(payload, "need_rename", false, CHECKPOINT_OWNER)?,
            need_notify: bool_field(payload, "need_notify", true, CHECKPOINT_OWNER)?,
            overwrite_mode: text("overwrite_mode", None)?,
            preview: bool_field(payload, "preview", false, CHECKPOINT_OWNER)?,
            skip_reason: text("skip_reason", None)?,
            rejection_error: text("rejection_error", None)?,
            schema_version,
        };
        checkpoint.validate()?;
        Ok(checkpoint)
    }

    /// `to_payload`：可原子落库的完整版本化 JSON。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("schema_version".into(), Value::from(self.schema_version));
        out.insert(
            "planning_input".into(),
            Value::Object(self.planning_input.to_payload()),
        );
        out.insert(
            "target_storage".into(),
            text_value(self.target_storage.as_deref()),
        );
        out.insert(
            "root_target_path".into(),
            text_value(self.root_target_path.as_deref()),
        );
        out.insert(
            "final_target_path".into(),
            text_value(self.final_target_path.as_deref()),
        );
        out.insert(
            "resolved_transfer_type".into(),
            text_value(self.resolved_transfer_type.as_deref()),
        );
        out.insert(
            "items".into(),
            Value::Array(
                self.items
                    .iter()
                    .map(|item| Value::Object(item.to_payload()))
                    .collect(),
            ),
        );
        out.insert(
            "resolved_meta".into(),
            map_value(self.resolved_meta.as_ref()),
        );
        out.insert(
            "resolved_meta_kind".into(),
            text_value(self.resolved_meta_kind.as_deref()),
        );
        out.insert(
            "resolved_mediainfo".into(),
            map_value(self.resolved_mediainfo.as_ref()),
        );
        out.insert(
            "resolved_mediainfo_kind".into(),
            text_value(self.resolved_mediainfo_kind.as_deref()),
        );
        out.insert(
            "resolved_episodes_info".into(),
            maps_value(&self.resolved_episodes_info),
        );
        out.insert(
            "legacy_transfer_providers".into(),
            Value::Array(
                self.legacy_transfer_providers
                    .iter()
                    .map(|provider| Value::Object(provider.to_payload()))
                    .collect(),
            ),
        );
        out.insert(
            "provider_invocation".into(),
            self.provider_invocation
                .as_ref()
                .map_or(Value::Null, |invocation| {
                    Value::Object(invocation.to_payload())
                }),
        );
        out.insert(
            "pre_execution_cleanup_completed".into(),
            Value::Bool(self.pre_execution_cleanup_completed),
        );
        out.insert("need_scrape".into(), Value::Bool(self.need_scrape));
        out.insert("need_rename".into(), Value::Bool(self.need_rename));
        out.insert("need_notify".into(), Value::Bool(self.need_notify));
        out.insert(
            "overwrite_mode".into(),
            text_value(self.overwrite_mode.as_deref()),
        );
        out.insert("preview".into(), Value::Bool(self.preview));
        out.insert(
            "skip_reason".into(),
            text_value(self.skip_reason.as_deref()),
        );
        out.insert(
            "rejection_error".into(),
            text_value(self.rejection_error.as_deref()),
        );
        if matches!(
            self.schema_version,
            TRANSFER_PLAN_CHECKPOINT_CLASSIFICATION_VERSION | TRANSFER_PLAN_CHECKPOINT_VERSION
        ) {
            out.insert(
                "classification_snapshot".into(),
                Value::Object(self.classification_snapshot.to_payload()),
            );
        }
        out
    }

    /// 完整冻结计划的规范 JSON 指纹。
    #[must_use]
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.to_payload())
    }

    /// 规范 JSON 文本。
    #[must_use]
    pub fn canonical(&self) -> String {
        canonical_json(&self.to_payload())
    }
}

/// 已解析上下文种类：`None` 或字符串（空串在 `validate` 中拒绝）。
fn kind_field(payload: &JsonMap, key: &str) -> TransferResult<Option<String>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(TransferError::invalid(
            "整理计划的已解析上下文类型必须是非空字符串",
        )),
    }
}

/// 已持久化、可在进程退出后恢复的整理任务准入事实。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferAdmission {
    /// 稳定任务标识。
    pub task_id: String,
    /// 源存储。
    pub storage: String,
    /// 源路径。
    pub src_path: String,
    /// 规划准入状态。
    pub state: String,
    /// 首次登记时间（缺省用 `updated_at`）。
    pub created_at: String,
    /// 最近更新时间。
    pub updated_at: String,
    /// 规划输入。
    pub planning_input: TransferPlanningInput,
    /// 最近失败原因。
    pub last_error: Option<String>,
    /// 输入指纹。
    pub input_fingerprint: Option<String>,
    /// 已完成的整理计划。
    pub checkpoint: Option<TransferPlanCheckpoint>,
    /// 租约所属执行者。
    pub lease_owner: Option<String>,
    /// 租约令牌。
    pub lease_token: Option<String>,
    /// 租约到期时间。
    pub lease_expires_at: Option<String>,
    /// 最近续租时间。
    pub heartbeat_at: Option<String>,
    /// 累计认领次数。
    pub attempt_count: i64,
}

impl TransferAdmission {
    /// 契约比较用的 JSON 投影（检查点与输入为完整载荷）。
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("task_id".into(), Value::String(self.task_id.clone()));
        out.insert("storage".into(), Value::String(self.storage.clone()));
        out.insert("src_path".into(), Value::String(self.src_path.clone()));
        out.insert("state".into(), Value::String(self.state.clone()));
        out.insert("created_at".into(), Value::String(self.created_at.clone()));
        out.insert("updated_at".into(), Value::String(self.updated_at.clone()));
        out.insert("last_error".into(), text_value(self.last_error.as_deref()));
        out.insert(
            "input_fingerprint".into(),
            text_value(self.input_fingerprint.as_deref()),
        );
        out.insert(
            "planning_input".into(),
            Value::Object(self.planning_input.to_payload()),
        );
        out.insert(
            "checkpoint".into(),
            self.checkpoint.as_ref().map_or(Value::Null, |checkpoint| {
                Value::Object(checkpoint.to_payload())
            }),
        );
        out.insert(
            "lease_owner".into(),
            text_value(self.lease_owner.as_deref()),
        );
        out.insert(
            "lease_token".into(),
            text_value(self.lease_token.as_deref()),
        );
        out.insert(
            "lease_expires_at".into(),
            text_value(self.lease_expires_at.as_deref()),
        );
        out.insert(
            "heartbeat_at".into(),
            text_value(self.heartbeat_at.as_deref()),
        );
        out.insert("attempt_count".into(), Value::from(self.attempt_count));
        Value::Object(out)
    }
}
