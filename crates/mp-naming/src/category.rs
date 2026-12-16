//! 分类引用解析与安全路径（Python `app/application/classification/reference.py` 与
//! `app/domain/classification/validation.py` 的路径校验部分）。
//!
//! 分类策略以 JSON 给出（系统配置 `MediaClassificationPolicy.active` 的结构）：`revision` 与
//! `categories[{id, media_type, name, path, enabled}]`；规则求值见 `mp-classify`（#43）。

use mp_media::text::py_strip;
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use serde_json::Value;

use crate::pypath;

/// 分类目录最大层级。
pub const MAX_CATEGORY_DEPTH: usize = 4;
/// 单个目录段最大字符数。
pub const MAX_CATEGORY_SEGMENT_LENGTH: usize = 64;
/// 分类路径（`/` 连接）最大字符数。
pub const MAX_CATEGORY_PATH_LENGTH: usize = 240;

const WINDOWS_RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL"];
const ILLEGAL_CHARACTERS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// `classification_media_type`：`电影`/`电视剧` 或 Agent 值（`movie`/`tv`，去空白、不区分大小写）规范为
/// 分类策略媒体类型；其他值为 `None`。
#[must_use]
pub fn classification_media_type(value: Option<&str>) -> Option<&'static str> {
    let text = py_strip(value.unwrap_or_default());
    match text {
        "电影" => Some(MediaType::Movie.as_str()),
        "电视剧" => Some(MediaType::Tv.as_str()),
        _ => mp_recognize::identity::type_from_agent(text).map(MediaType::as_str),
    }
}

/// 路径段是否触发目录穿越、控制字符或跨平台非法文件名。
fn segment_is_illegal(segment: &str) -> bool {
    if segment == "." || segment == ".." || segment != py_strip(segment) {
        return true;
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return true;
    }
    if segment.contains(ILLEGAL_CHARACTERS) || segment.chars().any(|c| (c as u32) < 32) {
        return true;
    }
    let basename = segment.split('.').next().unwrap_or_default().to_uppercase();
    WINDOWS_RESERVED.contains(&basename.as_str())
        || ["COM", "LPT"].iter().any(|prefix| {
            basename
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9'))
        })
}

/// `validate_classification_category_path`：校验并返回分类路径段，错误为第一条违规说明。
pub fn validate_category_path(segments: &[String]) -> Result<Vec<String>, String> {
    if segments.is_empty() {
        return Err("分类目录路径不能为空".into());
    }
    if segments.len() > MAX_CATEGORY_DEPTH {
        return Err(format!("分类目录最多允许 {MAX_CATEGORY_DEPTH} 级"));
    }
    for segment in segments {
        if segment.is_empty() || py_strip(segment).is_empty() {
            return Err("目录路径段不能为空".into());
        }
        if segment.chars().count() > MAX_CATEGORY_SEGMENT_LENGTH {
            return Err(format!(
                "目录路径段最多允许 {MAX_CATEGORY_SEGMENT_LENGTH} 个字符"
            ));
        }
        if segment_is_illegal(segment) {
            return Err(format!("目录路径段 {segment} 包含目录穿越或平台非法文件名"));
        }
    }
    if segments.join("/").chars().count() > MAX_CATEGORY_PATH_LENGTH {
        return Err(format!(
            "分类目录总长度最多允许 {MAX_CATEGORY_PATH_LENGTH} 个字符"
        ));
    }
    Ok(segments.to_vec())
}

/// `_path_snapshot`：兼容字符串（按 `/` 拆分）或路径段数组，去空白、丢弃空段后校验。
fn path_snapshot(value: Option<&Value>) -> (Vec<String>, Option<String>) {
    let raw: Vec<String> = match value {
        None | Some(Value::Null) => return (Vec::new(), None),
        Some(Value::String(text)) if text.is_empty() => return (Vec::new(), None),
        Some(Value::String(text)) => text.split('/').map(str::to_owned).collect(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(text) = item else {
                    return (Vec::new(), Some("目录路径段必须是字符串".into()));
                };
                out.push(text.clone());
            }
            out
        }
        Some(_) => return (Vec::new(), Some("目录路径段必须是字符串".into())),
    };
    let segments: Vec<String> = raw
        .iter()
        .map(|segment| py_strip(segment).to_owned())
        .filter(|segment| !segment.is_empty())
        .collect();
    match validate_category_path(&segments) {
        Ok(path) => (path, None),
        Err(message) => (Vec::new(), Some(message)),
    }
}

/// 一次分类引用解析的结果（Python `ClassificationCategoryResolution`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryResolution {
    /// 调用方提供或成功解析的稳定分类 ID。
    pub category_id: Option<String>,
    /// 可安全拼装的相对目录段；为空表示没有可用路径。
    pub path: Vec<String>,
    /// 解析状态：`resolved`、`legacy`、`missing`、`policy_unavailable`、`category_missing`、
    /// `category_disabled`、`media_type_mismatch`、`invalid_path`。
    pub state: &'static str,
    /// 采用的策略版本；未使用有效策略时为 0。
    pub policy_revision: i64,
    /// 降级或拒绝原因。
    pub message: Option<String>,
}

impl CategoryResolution {
    fn new(category_id: Option<String>, path: Vec<String>, state: &'static str) -> Self {
        Self {
            category_id,
            path,
            state,
            policy_revision: 0,
            message: None,
        }
    }

    /// 是否提供了分类 ID 或路径快照。
    #[must_use]
    pub fn requested(&self) -> bool {
        self.category_id.is_some() || !self.path.is_empty() || self.state == "invalid_path"
    }

    /// 是否包含可用路径。
    #[must_use]
    pub fn usable(&self) -> bool {
        !self.path.is_empty()
    }

    /// 分类 ID 是否已在当前策略中解析成功。
    #[must_use]
    pub fn stable(&self) -> bool {
        self.state == "resolved" && self.category_id.is_some()
    }

    /// 是否从稳定 ID 降级到兼容路径语义。
    #[must_use]
    pub fn downgraded(&self) -> bool {
        !matches!(self.state, "resolved" | "legacy" | "missing")
    }
}

/// 分类引用解析器（Python `ClassificationCategoryResolver`），持有一份活动策略快照。
#[derive(Debug, Clone, Default)]
pub struct CategoryResolver {
    policy: Option<Value>,
}

impl CategoryResolver {
    /// 用活动策略（`None` 表示策略不可用）构造。
    #[must_use]
    pub fn new(policy: Option<Value>) -> Self {
        Self { policy }
    }

    fn categories(&self) -> &[Value] {
        self.policy
            .as_ref()
            .and_then(|p| p["categories"].as_array())
            .map_or(&[], Vec::as_slice)
    }

    fn revision(&self) -> i64 {
        self.policy
            .as_ref()
            .and_then(|p| p["revision"].as_i64())
            .unwrap_or(0)
    }

    /// `resolve`：优先解析稳定 ID；失败时只使用通过安全校验的路径快照。
    #[must_use]
    pub fn resolve(
        &self,
        category_id: Option<&str>,
        path_snapshot_value: Option<&Value>,
        media_type: Option<&str>,
    ) -> CategoryResolution {
        let normalized_id = Some(py_strip(category_id.unwrap_or_default()))
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let (snapshot, snapshot_error) = path_snapshot(path_snapshot_value);
        let normalized_type = classification_media_type(media_type);
        let Some(id) = normalized_id else {
            if let Some(error) = snapshot_error {
                let mut out = CategoryResolution::new(None, Vec::new(), "invalid_path");
                out.message = Some(error);
                return out;
            }
            let state = if snapshot.is_empty() {
                "missing"
            } else {
                "legacy"
            };
            return CategoryResolution::new(None, snapshot, state);
        };
        let downgrade = |state: &'static str, revision: i64, message: String| {
            let (path, state, message) = match &snapshot_error {
                Some(error) => (
                    Vec::new(),
                    "invalid_path",
                    format!("{message}；路径快照无效：{error}"),
                ),
                None => (snapshot.clone(), state, message),
            };
            CategoryResolution {
                category_id: Some(id.clone()),
                path,
                state,
                policy_revision: revision,
                message: Some(message),
            }
        };
        if self.policy.is_none() {
            return downgrade(
                "policy_unavailable",
                0,
                "分类策略不可用，已降级为兼容路径快照".into(),
            );
        }
        let revision = self.revision();
        let Some(category) = self
            .categories()
            .iter()
            .find(|item| item["id"].as_str() == Some(id.as_str()))
        else {
            return downgrade(
                "category_missing",
                revision,
                format!("分类 {id} 已删除或不存在，已降级为兼容路径快照"),
            );
        };
        if category["enabled"] != Value::Bool(true) {
            return downgrade(
                "category_disabled",
                revision,
                format!("分类 {id} 已禁用，已降级为兼容路径快照"),
            );
        }
        let category_type = category["media_type"].as_str().unwrap_or_default();
        if let Some(normalized_type) = normalized_type
            && category_type != normalized_type
        {
            return downgrade(
                "media_type_mismatch",
                revision,
                format!(
                    "分类 {id} 属于 {category_type}，与 {normalized_type} 不一致，已降级为兼容路径快照"
                ),
            );
        }
        match category_segments(category).and_then(|s| validate_category_path(&s)) {
            Ok(path) => CategoryResolution {
                category_id: Some(id.clone()),
                path,
                state: "resolved",
                policy_revision: revision,
                message: None,
            },
            Err(error) => downgrade(
                "invalid_path",
                revision,
                format!("分类 {id} 的当前路径无效：{error}"),
            ),
        }
    }

    /// `resolve_media`：读取媒体生效分类（`classification.effective`/`recommended`）的稳定 ID，
    /// 缺失时兼容 `library_category`、`category` 路径快照。
    #[must_use]
    pub fn resolve_media(&self, media: Option<&MediaInfo>) -> CategoryResolution {
        let Some(media) = media else {
            return CategoryResolution::new(None, Vec::new(), "missing");
        };
        let media_type = media.media_type().map(MediaType::as_str);
        let classification = media.get("classification").filter(|v| v.is_object());
        if let Some(selection) = classification.and_then(|c| {
            [&c["effective"], &c["recommended"]]
                .into_iter()
                .find(|s| s.is_object())
        }) {
            return self.resolve(
                selection["category_id"].as_str(),
                Some(&selection["category_path"]),
                media_type,
            );
        }
        let snapshot = media
            .get("library_category")
            .filter(|v| mp_media::text::truthy(Some(v)))
            .or_else(|| media.get("category"));
        self.resolve(None, snapshot, media_type)
    }

    /// `category_paths`：活动策略中指定媒体类型的启用安全分类路径（去重）。
    #[must_use]
    pub fn category_paths(&self, media_type: Option<&str>) -> Vec<Vec<String>> {
        let normalized_type = classification_media_type(media_type);
        let mut paths: Vec<Vec<String>> = Vec::new();
        for category in self.categories() {
            if category["enabled"] != Value::Bool(true) {
                continue;
            }
            if normalized_type.is_some_and(|t| category["media_type"].as_str() != Some(t)) {
                continue;
            }
            if let Ok(path) = category_segments(category).and_then(|s| validate_category_path(&s))
                && !paths.contains(&path)
            {
                paths.push(path);
            }
        }
        paths
    }
}

fn category_segments(category: &Value) -> Result<Vec<String>, String> {
    category["path"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .and_then(|segments| segments)
        .ok_or_else(|| "目录路径段不能为空".to_owned())
}

/// `category_path_below_media_type`：开启类型目录时去掉分类快照首段重复的媒体类型目录。
pub fn category_path_below_media_type(
    segments: &[String],
    media_type: Option<&str>,
    type_folder_enabled: bool,
) -> Result<Vec<String>, String> {
    let path = validate_category_path(segments)?;
    if !type_folder_enabled {
        return Ok(path);
    }
    match classification_media_type(media_type) {
        Some(normalized) if path[0] == normalized => Ok(path[1..].to_vec()),
        _ => Ok(path),
    }
}

/// `append_classification_category_path`：把安全分类路径段逐级追加到根目录。
pub fn append_category_path(root: &str, segments: &[String]) -> Result<String, String> {
    let segments = validate_category_path(segments)?;
    Ok(segments
        .iter()
        .fold(root.to_owned(), |acc, segment| pypath::join(&acc, segment)))
}

/// 纯路径的比较形式：POSIX 或 Windows 盘符（不区分大小写）。
fn comparable(path: &str, windows: bool) -> Vec<String> {
    if windows {
        let normalized = path.replace('\\', "/");
        let mut parts = Vec::new();
        let mut rest = normalized.as_str();
        if normalized.len() >= 2
            && normalized.as_bytes()[1] == b':'
            && normalized.as_bytes()[0].is_ascii_alphabetic()
        {
            let anchor = if normalized[2..].starts_with('/') {
                "/"
            } else {
                ""
            };
            parts.push(format!("{}{anchor}", &normalized[..2]).to_lowercase());
            rest = &normalized[2..];
        } else if normalized.starts_with('/') {
            parts.push("/".into());
        }
        parts.extend(
            rest.split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .map(str::to_lowercase),
        );
        return parts;
    }
    let mut parts = Vec::new();
    if path.starts_with('/') {
        parts.push("/".to_owned());
    }
    parts.extend(
        path.split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(str::to_owned),
    );
    parts
}

fn is_windows_root(root: &str) -> bool {
    let bytes = root.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// `ensure_path_within_root`：拒绝越出已选定根目录的目标路径（含 `..` 段一律拒绝）。
pub fn ensure_path_within_root(root: &str, target: &str) -> Result<String, String> {
    let windows = is_windows_root(root);
    let root_parts = comparable(root, windows);
    let target_parts = comparable(target, windows);
    if target_parts.iter().any(|part| part == "..") {
        return Err(format!(
            "目标路径包含上级目录，不能越过目标根目录：{target}"
        ));
    }
    if !target_parts.starts_with(&root_parts) {
        return Err(format!("目标路径不在已选定目录内：{target}"));
    }
    Ok(target.to_owned())
}
