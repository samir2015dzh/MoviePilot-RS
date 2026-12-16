//! 存储实例配置（Python `app/application/storage.py`）：`normalize_storage_configurations`、
//! 旧配置的确定性 ID、`StorageSnapshot` 身份快照，以及 `StorageHelper` 的读写变换。
//!
//! 配置值为系统配置 `Storages` 的 JSON 数组，每项是保留扩展字段的对象
//! （`id`、`type`、`name`、`config` 与插件自定义字段）。

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::fileitem::LOCAL;

/// 生成 ID 的前缀。
pub const GENERATED_ID_PREFIX: &str = "storage-";

/// 实例 ID：1 至 48 位字母、数字、点、下划线或连字符，首字符为字母或数字。
static INSTANCE_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.\-]{0,47}$").unwrap_or_else(|_| unreachable!())
});

/// 内置存储类型（`StorageSchema`）。
pub const BUILTIN_TYPES: &[&str] = &[LOCAL];

/// 配置错误（Python `ValueError`，含 pydantic 校验失败）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct StorageConfigError(pub String);

fn err(message: &str) -> StorageConfigError {
    StorageConfigError(message.to_owned())
}

/// 旧配置的确定性 ID：本地为 `local`，其余为 `storage-` + `uuid5(NAMESPACE_URL, "moviepilot/storage/{type}/{n}").hex`。
#[must_use]
pub fn legacy_storage_id(kind: Option<&str>, ordinal: usize) -> String {
    const NAMESPACE_URL: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    if kind == Some(LOCAL) {
        return LOCAL.to_owned();
    }
    let name = format!("moviepilot/storage/{}/{ordinal}", kind.unwrap_or("None"));
    let mut context = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    context.update(&NAMESPACE_URL);
    context.update(name.as_bytes());
    let digest = context.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::from(GENERATED_ID_PREFIX);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 一条配置记录。
pub type StorageRecord = Map<String, Value>;

fn optional_str<'a>(record: &'a StorageRecord, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

/// Python `_storage_record`：按 `StorageConf` 校验（`id`/`type`/`name` 为字符串或空，`config` 为对象或空）。
fn storage_record(value: &Value) -> Result<StorageRecord, StorageConfigError> {
    let Value::Object(record) = value else {
        return Err(err("存储配置项必须是对象"));
    };
    let mut problems = Vec::new();
    for key in ["id", "type", "name"] {
        if let Some(v) = record.get(key)
            && !(v.is_null() || v.is_string())
        {
            problems.push(format!("{key}\n  Input should be a valid string"));
        }
    }
    if let Some(v) = record.get("config")
        && !(v.is_null() || v.is_object())
    {
        problems.push("config\n  Input should be a valid dictionary".to_owned());
    }
    if problems.is_empty() {
        Ok(record.clone())
    } else {
        Err(StorageConfigError(format!(
            "{} validation error{} for StorageConf\n{}",
            problems.len(),
            if problems.len() == 1 { "" } else { "s" },
            problems.join("\n")
        )))
    }
}

fn type_key(record: &StorageRecord) -> Option<String> {
    match record.get("type") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn truthy_str(record: &StorageRecord, key: &str) -> Option<String> {
    optional_str(record, key)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn matching_previous<'a>(
    record: &StorageRecord,
    previous: &'a [StorageRecord],
    used: &HashSet<String>,
) -> Option<&'a StorageRecord> {
    let candidates: Vec<&StorageRecord> = previous
        .iter()
        .filter(|item| {
            item.get("type") == record.get("type")
                && !used.contains(optional_str(item, "id").unwrap_or_default())
        })
        .collect();
    let named: Vec<&&StorageRecord> = candidates
        .iter()
        .filter(|item| {
            item.get("name").unwrap_or(&Value::Null) == record.get("name").unwrap_or(&Value::Null)
        })
        .collect();
    if named.len() == 1 {
        return Some(named[0]);
    }
    candidates.first().copied()
}

fn validate_id(record: &StorageRecord, types: &HashSet<String>) -> Result<(), StorageConfigError> {
    let id = optional_str(record, "id").unwrap_or_default();
    if !INSTANCE_ID.is_match(id) {
        return Err(err(
            "存储实例 ID 必须是 1 至 48 位字母、数字、点、下划线或连字符",
        ));
    }
    if id.len() == 1 && id.as_bytes()[0].is_ascii_alphabetic() {
        return Err(err(
            "存储实例 ID 不能是单个英文字母，避免与 Windows 盘符冲突",
        ));
    }
    if optional_str(record, "type") == Some(LOCAL) {
        if id != LOCAL {
            return Err(err("本地存储实例 ID 必须是 local"));
        }
    } else if id == LOCAL || types.contains(id) {
        return Err(err("远程存储实例 ID 不能与存储类型相同"));
    }
    Ok(())
}

/// Python `normalize_storage_configurations(value, previous)`：补齐稳定 ID，旧客户端省略 ID 时按
/// 同名、同类型顺序找回原记录并合并其字段；`null` 原样返回 `None`。
pub fn normalize_storage_configurations(
    value: &Value,
    previous: Option<&Value>,
) -> Result<Option<Vec<StorageRecord>>, StorageConfigError> {
    let items = match value {
        Value::Null => return Ok(None),
        Value::Array(items) => items,
        _ => return Err(err("存储配置必须是数组或 null")),
    };
    let records = items
        .iter()
        .map(storage_record)
        .collect::<Result<Vec<_>, _>>()?;
    let old = match previous {
        Some(previous) => normalize_storage_configurations(previous, None)?.unwrap_or_default(),
        None => Vec::new(),
    };
    let old_by_id: HashMap<String, &StorageRecord> = old
        .iter()
        .map(|item| {
            (
                optional_str(item, "id").unwrap_or_default().to_owned(),
                item,
            )
        })
        .collect();
    let mut types: HashSet<String> = BUILTIN_TYPES.iter().map(|s| (*s).to_owned()).collect();
    types.extend(records.iter().filter_map(|r| truthy_str(r, "type")));
    let mut ordinals: HashMap<Option<String>, usize> = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut result = Vec::with_capacity(records.len());
    for mut record in records {
        let kind = type_key(&record);
        let ordinal_slot = ordinals.entry(kind.clone()).or_default();
        let ordinal = *ordinal_slot;
        *ordinal_slot += 1;
        let original = match truthy_str(&record, "id") {
            Some(id) => old_by_id.get(&id).copied(),
            None => matching_previous(&record, &old, &used),
        };
        if let Some(original) = original {
            if original.get("type").unwrap_or(&Value::Null)
                != record.get("type").unwrap_or(&Value::Null)
            {
                return Err(err("存储实例的类型不能修改，请新增存储实例"));
            }
            let mut merged = original.clone();
            for (key, value) in record {
                merged.insert(key, value);
            }
            merged.insert(
                "id".into(),
                original.get("id").cloned().unwrap_or(Value::Null),
            );
            record = merged;
        }
        if truthy_str(&record, "id").is_none() {
            record.insert(
                "id".into(),
                Value::String(legacy_storage_id(kind.as_deref(), ordinal)),
            );
        }
        validate_id(&record, &types)?;
        let id = optional_str(&record, "id").unwrap_or_default().to_owned();
        if !used.insert(id) {
            return Err(err("存储实例 ID 不能重复"));
        }
        result.push(record);
    }
    if ordinals.get(&Some(LOCAL.to_owned())).copied().unwrap_or(0) > 1 {
        return Err(err("本地存储只能添加一个实例"));
    }
    Ok(Some(result))
}

/// 规范化后的存储配置列表（Python `StorageHelper.get_storagies`；`null` 为空列表）。
pub fn storages(value: &Value) -> Result<Vec<StorageRecord>, StorageConfigError> {
    Ok(normalize_storage_configurations(value, None)?.unwrap_or_default())
}

/// 一次请求冻结的存储身份（Python `StorageSnapshot`）：实例 ID 与首项类型别名到 ID、类型的映射。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageSnapshot {
    ids: IndexMap<String, String>,
    types: IndexMap<String, String>,
}

impl StorageSnapshot {
    /// 从配置列表（已规范化或原始）提取身份。
    #[must_use]
    pub fn new(storages: &[StorageRecord]) -> Self {
        let mut ordinals: HashMap<Option<String>, usize> = HashMap::new();
        let mut resolved: Vec<(String, Option<String>)> = Vec::new();
        for item in storages {
            let kind = type_key(item);
            let slot = ordinals.entry(kind.clone()).or_default();
            let ordinal = *slot;
            *slot += 1;
            let id = truthy_str(item, "id").or_else(|| {
                kind.as_deref()
                    .filter(|k| !k.is_empty())
                    .map(|k| legacy_storage_id(Some(k), ordinal))
            });
            if let Some(id) = id {
                resolved.push((id, kind));
            }
        }
        let mut snapshot = Self::default();
        for (id, kind) in &resolved {
            snapshot.ids.insert(id.clone(), id.clone());
            snapshot.types.insert(
                id.clone(),
                kind.clone()
                    .filter(|k| !k.is_empty())
                    .unwrap_or_else(|| id.clone()),
            );
        }
        for (id, kind) in &resolved {
            if let Some(kind) = kind.as_deref().filter(|k| !k.is_empty()) {
                snapshot
                    .ids
                    .entry(kind.to_owned())
                    .or_insert_with(|| id.clone());
                snapshot
                    .types
                    .entry(kind.to_owned())
                    .or_insert_with(|| kind.to_owned());
            }
        }
        snapshot
    }

    /// 引用到 ID 的映射副本。
    #[must_use]
    pub fn references(&self) -> IndexMap<String, String> {
        self.ids.clone()
    }

    /// 是否含有非本地实例。
    #[must_use]
    pub fn has_remote_instances(&self) -> bool {
        self.ids.values().any(|id| id != LOCAL)
    }

    /// 旧无 ID 单实例配置的首账号到旧类型的兼容映射。
    #[must_use]
    pub fn legacy_snapshot_aliases(&self) -> IndexMap<String, String> {
        self.ids
            .iter()
            .filter(|(reference, id)| {
                reference == id
                    && reference.as_str() != LOCAL
                    && **reference == legacy_storage_id(Some(&self.types[reference.as_str()]), 0)
            })
            .map(|(reference, _)| (reference.clone(), self.types[reference.as_str()].clone()))
            .collect()
    }

    /// 版本化载荷 `{"version": 1, "references", "types"}`。
    #[must_use]
    pub fn to_payload(&self) -> Value {
        let map = |m: &IndexMap<String, String>| {
            Value::Object(
                m.iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect(),
            )
        };
        let mut out = Map::new();
        out.insert("version".into(), Value::from(1));
        out.insert("references".into(), map(&self.ids));
        out.insert("types".into(), map(&self.types));
        Value::Object(out)
    }

    /// Python `StorageSnapshot.from_payload`：严格恢复。
    pub fn from_payload(payload: &Value) -> Result<Self, StorageConfigError> {
        let version_ok = payload
            .get("version")
            .is_some_and(|v| v.as_i64() == Some(1) && v.is_i64());
        if !payload.is_object() || !version_ok {
            return Err(err("整理存储身份快照版本无效"));
        }
        let (Some(Value::Object(references)), Some(Value::Object(types))) =
            (payload.get("references"), payload.get("types"))
        else {
            return Err(err("整理存储身份快照必须包含字符串映射"));
        };
        let strings = |m: &Map<String, Value>| -> Option<IndexMap<String, String>> {
            m.iter()
                .map(|(k, v)| match v {
                    Value::String(s) if !k.is_empty() && !s.is_empty() => {
                        Some((k.clone(), s.clone()))
                    }
                    _ => None,
                })
                .collect()
        };
        let (Some(ids), Some(kinds)) = (strings(references), strings(types)) else {
            return Err(err("整理存储身份快照必须包含字符串映射"));
        };
        let id_keys: HashSet<&String> = ids.keys().collect();
        let type_keys: HashSet<&String> = kinds.keys().collect();
        if id_keys != type_keys {
            return Err(err("整理存储身份快照的身份与类型不完整"));
        }
        for (reference, id) in &ids {
            let kind = &kinds[reference];
            let invalid = (reference == id && !INSTANCE_ID.is_match(reference))
                || ids.get(id) != Some(id)
                || kinds.get(id) != Some(kind)
                || (reference != id && reference != kind)
                || kinds.get(kind) != Some(kind)
                || ids.get(kind).and_then(|first| kinds.get(first)) != Some(kind)
                || ((id == LOCAL) != (kind == LOCAL));
            if invalid {
                return Err(err("整理存储身份快照的首项或提供方关系无效"));
            }
        }
        Ok(Self { ids, types: kinds })
    }

    /// 解析引用；未登记的原样返回。
    #[must_use]
    pub fn get_id(&self, storage: &str) -> String {
        self.ids
            .get(storage)
            .cloned()
            .unwrap_or_else(|| storage.to_owned())
    }

    /// 提供方类型；未登记的原样返回。
    #[must_use]
    pub fn get_type(&self, storage: &str) -> String {
        self.types
            .get(storage)
            .cloned()
            .unwrap_or_else(|| storage.to_owned())
    }

    /// 兼容查找键：精确 ID 在前，首实例再附带其类型。
    #[must_use]
    pub fn get_aliases(&self, storage: &str) -> Vec<String> {
        let id = self.get_id(storage);
        let kind = self.get_type(storage);
        if kind != id && self.get_id(&kind) == id {
            vec![id, kind]
        } else {
            vec![id]
        }
    }

    /// 引用是否已登记。
    #[must_use]
    pub fn contains(&self, storage: &str) -> bool {
        self.ids.contains_key(storage)
    }
}

/// Python `StorageHelper.get_storage`：先按 ID 精确匹配，再取同类型首项。
#[must_use]
pub fn find_storage<'a>(records: &'a [StorageRecord], storage: &str) -> Option<&'a StorageRecord> {
    records
        .iter()
        .find(|r| optional_str(r, "id") == Some(storage))
        .or_else(|| {
            records
                .iter()
                .find(|r| optional_str(r, "type") == Some(storage))
        })
}

/// Python `StorageHelper.get_storage_id`。
#[must_use]
pub fn storage_id(records: &[StorageRecord], storage: &str) -> String {
    find_storage(records, storage)
        .and_then(|r| truthy_str(r, "id"))
        .unwrap_or_else(|| storage.to_owned())
}

/// Python `StorageHelper.is_same_storage`。
#[must_use]
pub fn is_same_storage(records: &[StorageRecord], left: Option<&str>, right: Option<&str>) -> bool {
    if left == right {
        return true;
    }
    let (Some(left), Some(right)) = (
        left.filter(|s| !s.is_empty()),
        right.filter(|s| !s.is_empty()),
    ) else {
        return false;
    };
    let snapshot = StorageSnapshot::new(records);
    snapshot.get_id(left) == snapshot.get_id(right)
}

/// 存储引用的解析结果（Python `StorageModuleCallPolicy` 的身份部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStorage {
    /// 稳定实例 ID。
    pub id: String,
    /// 提供方类型。
    pub kind: String,
    /// 引用是否可用（已删除或换型的实例不可用）。
    pub valid: bool,
}

impl ResolvedStorage {
    /// 是否由本地存储处理。
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.valid && self.kind == LOCAL
    }
}

/// 按当前配置解析一个存储引用（实例 ID 或旧类型别名）。
#[must_use]
pub fn resolve_storage(records: &[StorageRecord], storage: &str) -> ResolvedStorage {
    let snapshot = StorageSnapshot::new(records);
    let reference = snapshot.get_id(storage);
    let conf = records
        .iter()
        .find(|r| optional_str(r, "id") == Some(reference.as_str()));
    let id = conf
        .and_then(|c| truthy_str(c, "id"))
        .unwrap_or_else(|| reference.clone());
    let mut kind = conf.map_or_else(
        || storage.to_owned(),
        |c| truthy_str(c, "type").unwrap_or_else(|| storage.to_owned()),
    );
    if snapshot.contains(storage) {
        kind = snapshot.get_type(storage);
    }
    let configured = conf.is_some() || snapshot.contains(storage);
    let mut valid = conf.is_some() || !storage.starts_with(GENERATED_ID_PREFIX);
    if valid && configured {
        valid = records.iter().any(|item| {
            optional_str(item, "id") == Some(id.as_str())
                && truthy_str(item, "type")
                    .or_else(|| truthy_str(item, "id"))
                    .as_deref()
                    == Some(kind.as_str())
        });
    }
    ResolvedStorage { id, kind, valid }
}

fn find_record_mut<'a>(
    records: &'a mut [StorageRecord],
    storage: &str,
) -> Option<&'a mut StorageRecord> {
    let index = records
        .iter()
        .position(|r| optional_str(r, "id") == Some(storage))
        .or_else(|| {
            records
                .iter()
                .position(|r| optional_str(r, "type") == Some(storage))
        })?;
    records.get_mut(index)
}

/// Python `StorageHelper.set_storage` 的变换：替换目标实例的 `config`；未登记的类型追加新记录
/// （未知的 `storage-*` 实例报“存储实例不存在”）。返回应写入的新列表。
pub fn set_storage_config(
    current: &Value,
    storage: &str,
    conf: &Value,
) -> Result<Value, StorageConfigError> {
    let mut records = storages(current)?;
    if let Some(record) = find_record_mut(&mut records, storage) {
        record.insert("config".into(), conf.clone());
    } else {
        if storage.starts_with(GENERATED_ID_PREFIX) {
            return Err(err("存储实例不存在"));
        }
        let mut record = Map::new();
        record.insert("type".into(), Value::String(storage.to_owned()));
        record.insert("config".into(), conf.clone());
        records.push(record);
    }
    reconcile(current, &records_value(records))
}

/// Python `StorageHelper.reset_storage` 的变换：清空目标实例的 `config`（保留名称、ID 与扩展字段）。
pub fn reset_storage_config(current: &Value, storage: &str) -> Result<Value, StorageConfigError> {
    let mut records = storages(current)?;
    if let Some(record) = find_record_mut(&mut records, storage) {
        record.insert("config".into(), Value::Object(Map::new()));
    }
    reconcile(current, &records_value(records))
}

/// 保存一份完整列表（`POST /storage/instances`）：在最新值上协调身份与省略字段。
pub fn save_storages(current: &Value, value: &Value) -> Result<Value, StorageConfigError> {
    let normalized = normalize_storage_configurations(value, Some(current))?;
    let normalized = normalize_storage_configurations(&option_value(normalized), None)?;
    Ok(option_value(normalized))
}

fn records_value(records: Vec<StorageRecord>) -> Value {
    Value::Array(records.into_iter().map(Value::Object).collect())
}

fn option_value(records: Option<Vec<StorageRecord>>) -> Value {
    records.map_or(Value::Null, records_value)
}

/// `StorageAwareSystemConfigService.update_atomically` 的收尾：变换结果规范化后，再按写锁内的原值协调。
fn reconcile(current: &Value, mutated: &Value) -> Result<Value, StorageConfigError> {
    let mutated = option_value(normalize_storage_configurations(mutated, None)?);
    Ok(option_value(normalize_storage_configurations(
        &mutated,
        Some(current),
    )?))
}
