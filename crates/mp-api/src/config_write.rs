//! 系统设置与系统配置的写入（Python `app/application/system.py`、`app/application/settings/service.py`、
//! `app/application/configuration.py`）。
//!
//! 部署设置写回 `app.env` 并更新内存配置，系统配置写 `systemconfig` 表。写入提交后发布 `ConfigChanged` 并等
//! 全部处理器完成；值没有变化时只让异常的宿主模块重试（`change_type` 为 `recover`）。
//!
//! 与 Python 版不同：
//!
//! - 读出当前值、计算新值与写入在同一个事务里完成（键级 advisory lock 加行锁），多个进程或请求同时增删列表项、
//!   合并字典时不丢更新；Python 版不带 `expected_revision` 时先读后写。
//! - 处理函数在独立任务里执行，客户端中途断开也会走完“提交后发布事件”。
//! - 类型不符的部署设置直接报失败，不写进 `app.env`；`SECRET_KEY`、`RESOURCE_SECRET_KEY` 不接受空值；密钥类字段的
//!   转换提示不带值（见 `mp-config`）。
//! - 请求体校验错误的提示不带用户提交的值。
//!
//! # 保存后何时生效
//!
//! 多数设置每次使用时读取，或由 `ConfigChanged` 处理器重载（见 `moviepilot` 的 `config_reload`），保存成功返回时
//! 已经生效。下面这些只在启动时读取，保存后要重启：
//!
//! | 设置 | 原因 |
//! |---|---|
//! | `HOST`、`PORT`、`API_V1_STR` | 监听地址与路由前缀在启动时确定 |
//! | `DB_POSTGRESQL_*`、`DB_POOL_*`、`DB_CONNECT_ARGS`、`DB_ECHO` | 数据库连接池只建一次；`DB_POOL_TYPE` 为 `NullPool` 时 `BIG_MEMORY_MODE` 对连接数上限的影响同样要重启 |
//! | `TRANSFER_THREADS` | 整理队列的 worker 在启动时创建（Python 会等队列空闲后重建） |
//! | `ASYNC_FILE_QUEUE_SIZE` | 日志写队列只建一次，其余日志设置立即生效 |
//!
//! `AUTO_UPDATE_RESOURCE` 打开后立即登记周期检查，但“启动一分钟后的首次检查”只在启动时安排。`CONFIG_DIR`、
//! `MOVIEPILOT_SECRETS_DIR`、`FORWARDED_ALLOW_IPS` 只能由环境变量设置。对应功能还没有移植的设置（插件、订阅定时
//! 任务、数据清理、数据库备份、智能体等）可以保存，由各自的工单接入。

use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_auth::lax::py_truthy;
use mp_auth::service::AuthService;
use mp_config::{PyValue, Settings, py_strip};
use mp_message::config::TEMPLATES_KEY;
use mp_message::template::{editable, storable};
use mp_meta::identity::MUSIC_TYPE;
use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tracing::Instrument as _;

use crate::AppState;
use crate::json::{py_eq, setting_revision};
use crate::response::ApiError;
use crate::routes::settings::{load, redact_setting_value, resolve_spec, should_redact, spec_str};
use crate::routes::system::{setting_json, system_config};
use crate::store::{ConfigTx, delete_system_config};
use crate::{catalog, config_schema, rules_write};

/// 模块管理器配置处理器的标识：值没有变化时只定向通知它。
pub const MODULE_CONFIG_HANDLER_ID: &str =
    "app.runtime.extensions.module.manager.ModuleManager.handle_config_changed";

/// 影响数据库备份的部署设置。
const DATABASE_BACKUP_KEYS: &[&str] = &[
    "DB_BACKUP_ENABLE",
    "DB_BACKUP_CRON",
    "DB_BACKUP_ON_UPGRADE",
    "DB_BACKUP_PATH",
    "DB_BACKUP_RETENTION_DAYS",
    "DB_BACKUP_MAX_COUNT",
];

/// 写入失败。
#[derive(Debug)]
pub(crate) enum WriteError {
    /// 提交内容不合法或不允许写入（Python `ValueError`）。
    Invalid(String),
    /// 依据的快照已过期（Python `SystemSettingConflictError`）。
    Conflict(String),
    /// 分类策略状态包损坏（Python `ClassificationPolicyStateCorruptError`）。
    Corrupt(String),
    /// 其他错误，按未捕获异常返回 500。
    Internal(ApiError),
}

impl From<ApiError> for WriteError {
    fn from(error: ApiError) -> Self {
        Self::Internal(error)
    }
}

impl From<sqlx::Error> for WriteError {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.into())
    }
}

impl From<String> for WriteError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

/// 一次写命令的结果：是否成功、提示与数据。
pub(crate) type Outcome = (bool, String, Value);

/// 在独立任务里执行写命令：请求被取消时仍走完提交与事件发布。
pub(crate) async fn detached<T, F>(work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    tokio::spawn(work)
        .await
        .map_err(|error| ApiError::internal(&error))?
}

impl AppState {
    /// 发布已提交的配置变更并等全部处理器完成；处理器失败时为 500（数据已经保存）。
    ///
    /// # Errors
    ///
    /// 事件总线未运行，或有处理器失败。
    pub async fn publish_config_changed(
        &self,
        keys: impl IntoIterator<Item = impl Into<String>> + Send,
        value: Value,
    ) -> Result<(), ApiError> {
        self.send_config_changed(keys.into_iter().map(Into::into).collect(), value, "update")
            .await
    }

    /// 值没有变化时，只让模块管理器重试与该键有关的异常模块。
    async fn recover_modules(&self, key: &str) -> Result<(), ApiError> {
        self.send_config_changed(BTreeSet::from([key.to_owned()]), Value::Null, "recover")
            .await
    }

    async fn send_config_changed(
        &self,
        keys: BTreeSet<String>,
        value: Value,
        change_type: &str,
    ) -> Result<(), ApiError> {
        let Some(bus) = self.event_bus() else {
            return Ok(());
        };
        let handler = (change_type == "recover").then_some(MODULE_CONFIG_HANDLER_ID);
        let payload = json!({ "key": keys, "value": value, "change_type": change_type });
        bus.send_event_strict_skip_missing(EventType::ConfigChanged, Some(payload), None, handler)
            .await
            .map(|_| ())
            .map_err(|error| ApiError::internal(&format!("配置已保存，但有模块重载失败：{error}")))
    }
}

/// 在配置写锁内修改部署设置（写文件放到阻塞线程）。
async fn with_settings<T: Send + 'static>(
    service: &Arc<AuthService>,
    work: impl FnOnce(&mut Settings) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let handle = Arc::clone(service.settings_handle());
    tokio::task::spawn_blocking(move || {
        let mut settings = handle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        work(&mut settings)
    })
    .await
    .map_err(|error| ApiError::internal(&error))
}

// ---------------------------------------------------------------------------
// 部署设置批量保存
// ---------------------------------------------------------------------------

/// 校验数据库备份策略（Python `_validate_database_backup_config`）；没有相关键时不检查。
fn backup_error(settings: &Settings, env: &Map<String, Value>) -> Option<String> {
    if !DATABASE_BACKUP_KEYS
        .iter()
        .any(|key| env.contains_key(*key))
    {
        return None;
    }
    let value = |key: &str| {
        env.get(key)
            .cloned()
            .or_else(|| setting_json(settings, key))
            .unwrap_or(Value::Null)
    };
    let cron = value("DB_BACKUP_CRON");
    if py_truthy(&cron) {
        let text = PyValue::from_json(&cron).py_str();
        let expression = py_strip(&text);
        let zone = settings.values().get("TZ").map(|zone| zone.py_str());
        let valid = expression.is_empty()
            || TimeZone::get(&zone.unwrap_or_default()).is_ok_and(|zone| {
                mp_runtime::scheduler::timer::normalize_schedule_trigger(
                    "cron",
                    expression,
                    &zone,
                    false,
                    Timestamp::now(),
                )
                .is_ok()
            });
        if !valid {
            return Some("数据库备份周期格式不正确".to_owned());
        }
    }
    if !matches!(value("DB_BACKUP_PATH"), Value::Null | Value::String(_)) {
        return Some("数据库备份目录必须是路径字符串".to_owned());
    }
    for (key, label) in [
        ("DB_BACKUP_RETENTION_DAYS", "数据库备份过期天数"),
        ("DB_BACKUP_MAX_COUNT", "数据库备份最大保留份数"),
    ] {
        // Python 要求 `str(value).strip() == str(int(value))`：只接受规范写法的非负整数。
        let valid = match value(key) {
            Value::Number(number) => number.is_u64(),
            Value::String(text) => {
                let text = py_strip(&text);
                text.bytes().all(|byte| byte.is_ascii_digit())
                    && (text == "0" || (!text.is_empty() && !text.starts_with('0')))
            }
            _ => false,
        };
        if !valid {
            return Some(format!("{label}必须是大于等于 0 的整数"));
        }
    }
    None
}

/// 批量更新部署设置（Python `SystemService.update_environment`）。逐项写入，部分失败时已成功的项照常生效并发布。
pub(crate) async fn update_environment(
    state: AppState,
    env: Map<String, Value>,
) -> Result<Outcome, ApiError> {
    let service = state.auth()?;
    if let Some(message) = backup_error(&service.settings(), &env) {
        return Ok((false, message, Value::Null));
    }
    let results = with_settings(&service, move |settings| {
        settings.update_settings(
            env.iter()
                .map(|(key, value)| (key.clone(), PyValue::from_json(value))),
        )
    })
    .await?;
    let mut updated = Map::new();
    let mut failed = Map::new();
    let mut failures = Vec::new();
    for (key, result) in results {
        match result.success {
            Some(true) => updated.insert(key, json!([true, result.message])),
            Some(false) => {
                failures.push(result.message.clone());
                failed.insert(key, json!([false, result.message]))
            }
            None => None,
        };
    }
    if updated.contains_key("GITHUB_TOKEN") {
        // 手工更换令牌后，旧的 GitHub 授权信息不再对应当前令牌。
        delete_system_config(service.pool(), "GithubAuth").await?;
    }
    if !updated.is_empty() {
        state
            .publish_config_changed(updated.keys().cloned().collect::<Vec<_>>(), Value::Null)
            .await?;
    }
    let message = if failed.is_empty() {
        "所有配置项更新成功".to_owned()
    } else {
        failures.join(", ")
    };
    Ok((
        failed.is_empty(),
        message,
        json!({ "success_updates": updated, "failed_updates": failed }),
    ))
}

// ---------------------------------------------------------------------------
// 单项设置
// ---------------------------------------------------------------------------

/// 更新一项部署设置或系统配置（Python `SystemService.update_setting`）。
pub(crate) async fn update_setting(
    state: AppState,
    key: String,
    value: Value,
) -> Result<(bool, String), ApiError> {
    let service = state.auth()?;
    if mp_config::field(&key).is_some() {
        let name = key.clone();
        let next = PyValue::from_json(&value);
        let result = with_settings(&service, move |settings| {
            settings.update_setting(&name, &next)
        })
        .await?;
        if result.success == Some(true) {
            state.publish_config_changed([key], value).await?;
        }
        return Ok((result.success != Some(false), result.message));
    }
    let known = key == crate::scraping::SCRAPING_ARTWORK_KEY
        || catalog::system_config_keys()
            .iter()
            .any(|item| item[1] == key.as_str());
    if !known {
        return Ok((false, format!("配置项 '{key}' 不存在")));
    }
    let value = match value {
        Value::Array(items) => {
            let items: Vec<Value> = items.into_iter().filter(py_truthy).collect();
            if items.is_empty() {
                Value::Null
            } else {
                Value::Array(items)
            }
        }
        value => value,
    };
    let written = if key == rules_write::GROUPS_KEY {
        replace_rule_groups(&state, &service, &value)
            .await
            .map(|definitions| (true, definitions))
    } else {
        write_system_config(&service, &key, |current| {
            Ok(restore_placeholders(&key, value, current))
        })
        .await
        .map(|written| (written.changed, written.value))
    };
    match written {
        Ok((true, value)) => state.publish_config_changed([key], value).await?,
        Ok((false, _)) => state.recover_modules(&key).await?,
        Err(WriteError::Invalid(message) | WriteError::Corrupt(message)) => {
            return Ok((false, message));
        }
        Err(WriteError::Conflict(message)) => return Err(ApiError::internal(&message)),
        Err(WriteError::Internal(error)) => return Err(error),
    }
    Ok((true, String::new()))
}

/// 通知渠道配置里仍是占位值的凭据还原为已保存的值；其余配置不变。
fn restore_placeholders(key: &str, value: Value, current: &Value) -> Value {
    match (value, current.as_array()) {
        (Value::Array(mut items), Some(saved)) if key == mp_message::config::NOTIFICATIONS_KEY => {
            mp_message::config::restore_redacted(&mut items, saved);
            Value::Array(items)
        }
        (value, _) => value,
    }
}

/// 整体替换规则组定义，并清理全局配置与订阅里的悬空引用。
async fn replace_rule_groups(
    state: &AppState,
    service: &AuthService,
    value: &Value,
) -> Result<Value, WriteError> {
    let objects = |value: &Value| -> Vec<Value> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item.is_object())
            .cloned()
            .collect()
    };
    let current = system_config(service, rules_write::GROUPS_KEY).await?;
    let definitions = objects(value);
    rules_write::apply(
        service.pool(),
        rules_write::RuleMutation::groups(definitions.clone(), objects(&current)),
        state.subscriptions().clock.now(),
    )
    .await?;
    Ok(Value::Array(definitions))
}

/// 一次系统配置写入的前后值。
pub(crate) struct Written {
    pub(crate) previous: Value,
    pub(crate) value: Value,
    pub(crate) changed: bool,
}

impl AppState {
    /// 内置插件改写一项系统配置（工单 #101）：在事务里锁定后由 `edit` 按当前值算出新值，`edit` 可以在同一个事务里读写
    /// 别的表；返回 `None` 或原值时配置不变，事务照常提交。提交后发布 `ConfigChanged` 并等处理器完成。
    ///
    /// 只用于没有专门规范化规则的键。调用方中途取消时照样做完，不会出现已经保存却没有生效的情况。
    ///
    /// # Errors
    ///
    /// `edit` 返回错误、读写数据库失败（都没有改动），或已保存但有处理器失败。
    pub async fn edit_system_config<F>(&self, key: &'static str, edit: F) -> Result<(), String>
    where
        F: for<'c> FnOnce(
                &'c mut sqlx::PgConnection,
                Value,
            )
                -> mp_runtime::event::BoxFuture<'c, Result<Option<Value>, String>>
            + Send
            + 'static,
    {
        let state = self.clone();
        let work = async move {
            let service = state.auth().map_err(|error| error.message)?;
            let text = |error: sqlx::Error| error.to_string();
            let mut tx = ConfigTx::begin(service.pool()).await.map_err(text)?;
            let current = tx.lock(key).await.map_err(text)?;
            let value = edit(tx.connection(), current.value.clone()).await?;
            let value = value.filter(|value| *value != current.value);
            if let Some(value) = &value {
                tx.set(key, value).await.map_err(text)?;
            }
            tx.commit().await.map_err(text)?;
            match value {
                Some(value) => state
                    .publish_config_changed([key], value)
                    .await
                    .map_err(|error| error.message),
                None => Ok(()),
            }
        };
        // 日志仍归到发起的插件。
        tokio::spawn(work.instrument(tracing::Span::current()))
            .await
            .map_err(|_| "改写配置时发生内部错误".to_owned())?
    }
}

/// 事务内改写一项系统配置（Python `set_with_normalized_value`）：`next` 由当前值算出候选值，存储与目录配置再按
/// 各自规则规范化；已有记录且值相同时不写。
pub(crate) async fn write_system_config(
    service: &AuthService,
    key: &str,
    next: impl FnOnce(&Value) -> Result<Value, WriteError> + Send,
) -> Result<Written, WriteError> {
    let mut tx = ConfigTx::begin(service.pool()).await?;
    let (current, value) = if key == mp_classify::store::DIRECTORIES_KEY {
        // 与发布分类策略相同的行锁顺序：先策略、后目录。
        tx.queue(key).await?;
        let policy = tx.lock_row(mp_classify::store::POLICY_KEY).await?;
        let current = tx.lock_row(key).await?;
        let policy = mp_classify::store::decode(&policy.value)
            .map_err(|error| WriteError::Corrupt(error.to_string()))?;
        let value = next(&current.value)?;
        let value = normalize_directories(&value, policy.as_ref().map(|state| &state.active))?;
        (current, value)
    } else {
        let current = tx.lock(key).await?;
        let value = next(&current.value)?;
        let value = match key {
            "Storages" => normalize_storages(&value, &current.value)?,
            TEMPLATES_KEY => storable(value),
            _ => value,
        };
        (current, value)
    };
    let changed = !(current.exists && py_eq(&current.value, &value));
    if changed {
        tx.set(key, &value).await?;
        tx.commit().await?;
    }
    Ok(Written {
        previous: current.value,
        value,
        changed,
    })
}

fn normalize_storages(value: &Value, previous: &Value) -> Result<Value, String> {
    mp_storage::instances::normalize_storage_configurations(value, Some(previous))
        .map(|records| {
            records.map_or(Value::Null, |records| {
                Value::Array(records.into_iter().map(Value::Object).collect())
            })
        })
        .map_err(|error| error.0)
}

/// 校验目录配置，把媒体类型、分类标识与分类路径刷新成当前策略的写法（Python `normalize_directory_configurations`）。
/// 其他字段原样保留。
fn normalize_directories(
    value: &Value,
    policy: Option<&mp_classify::model::Policy>,
) -> Result<Value, String> {
    use mp_classify::reference::{classification_media_type, resolve_category_reference};
    let items = match value {
        Value::Null => return Ok(Value::Null),
        Value::Array(items) => items,
        _ => return Err("目录配置必须是数组或 null".to_owned()),
    };
    let mut normalized = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let position = index + 1;
        let mut directory = match item {
            Value::Null => continue,
            Value::Object(object) => object.clone(),
            _ => return Err(format!("第 {position} 项目录配置必须是对象")),
        };
        // 官方版的音乐目录：Rust 版不使用，原样保存，不因它挡住其他目录。
        if directory.get("media_type").and_then(Value::as_str) == Some(MUSIC_TYPE) {
            normalized.push(Value::Object(directory));
            continue;
        }
        if let Some(raw) = directory
            .get("media_type")
            .filter(|raw| py_truthy(raw))
            .cloned()
        {
            let Some(kind) = classification_media_type(Some(&raw)) else {
                return Err(format!(
                    "第 {position} 项目录配置的媒体类型 {} 不受支持",
                    PyValue::from_json(&raw).py_repr()
                ));
            };
            directory.insert("media_type".to_owned(), json!(kind));
        }
        if let Some(detail) =
            config_schema::first_list_item_error("Directories", &Value::Object(directory.clone()))
        {
            return Err(format!("第 {position} 项目录配置无效：{detail}"));
        }
        let text = |field: &str| directory.get(field).and_then(Value::as_str);
        let category_id = text("media_category_id")
            .map(py_strip)
            .filter(|id| !id.is_empty());
        let path = text("media_category").filter(|path| !path.is_empty());
        let resolution = resolve_category_reference(
            policy,
            category_id.map(|id| json!(id)).as_ref(),
            directory.get("media_category"),
            directory.get("media_type"),
        );
        let reason = |fallback: &str| {
            resolution
                .message
                .clone()
                .unwrap_or_else(|| fallback.to_owned())
        };
        if let Some(id) = category_id
            && !resolution.stable()
        {
            return Err(format!(
                "第 {position} 项目录配置的分类 ID 无效：{}",
                reason(id)
            ));
        }
        if let Some(path) = path
            && resolution.path.is_empty()
        {
            return Err(format!(
                "第 {position} 项目录配置的分类路径无效：{}",
                reason(path)
            ));
        }
        let path = resolution.path.join("/");
        directory.insert(
            "media_category_id".to_owned(),
            json!(resolution.category_id),
        );
        directory.insert(
            "media_category".to_owned(),
            json!((!path.is_empty()).then_some(path)),
        );
        normalized.push(Value::Object(directory));
    }
    Ok(if normalized.is_empty() {
        Value::Null
    } else {
        Value::Array(normalized)
    })
}

// ---------------------------------------------------------------------------
// 统一设置接口
// ---------------------------------------------------------------------------

/// 按合同更新一项设置的参数（Python `SystemSettingsService.update`）。
#[derive(Debug, Default)]
pub(crate) struct SettingUpdate {
    /// 设置键或别名。
    pub key: String,
    /// 新值、合并内容或列表项。
    pub value: Value,
    /// 更新方式。
    pub operation: String,
    /// `merge_dict` 时删除的键。
    pub remove_keys: Vec<String>,
    /// 列表项匹配字段。
    pub match_field: Option<String>,
    /// 列表项匹配值。
    pub match_value: Value,
    /// 期望的当前修订标识。
    pub expected_revision: Option<String>,
    /// 期望的当前值；给出时要求与当前值相同。
    pub expected_value: Option<Value>,
    /// 专用接口：允许写入禁止通用写入的设置，值没有变化时不重试异常模块。
    pub managed: bool,
}

/// 只含空项的列表折叠为空配置。
fn fold_list(value: Value) -> Value {
    match value {
        Value::Array(items) => {
            let items: Vec<Value> = items.into_iter().filter(|item| !item.is_null()).collect();
            if items.is_empty() {
                Value::Null
            } else {
                Value::Array(items)
            }
        }
        value => value,
    }
}

/// 条件更新比较用的值：识别词只比较文本项。
fn comparable(key: &str, value: &Value) -> Value {
    match fold_list(value.clone()) {
        Value::Array(items) if key == "CustomIdentifiers" => {
            let items: Vec<Value> = items.into_iter().filter(Value::is_string).collect();
            if items.is_empty() {
                Value::Null
            } else {
                Value::Array(items)
            }
        }
        value => value,
    }
}

/// 折叠、校验并规范化一项系统配置候选值（Python `_prepare_systemconfig_value` 的后半段）。
pub(crate) fn prepare_value(key: &str, current: &Value, next: Value) -> Result<Value, String> {
    let value = config_schema::setting_value(key, &fold_list(next))?;
    if key == "Storages" {
        normalize_storages(&value, current)
    } else {
        Ok(value)
    }
}

fn check_allowed(spec: &Value, operation: &str, managed: bool) -> Result<(), String> {
    let key = spec_str(spec, "key");
    let names = |field: &str| -> Vec<&str> {
        spec[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    if spec["generic_write_allowed"] != true && !managed {
        let preferred = names("preferred_operation_ids").join(", ");
        return Err(if preferred.is_empty() {
            format!("系统设置 {key} 是内部状态，禁止通过通用设置接口写入")
        } else {
            format!("系统设置 {key} 禁止通用写入，请改用专用 operation: {preferred}")
        });
    }
    let mut operations = names("update_operations");
    if managed && operations.is_empty() {
        operations.push("replace");
    }
    if operations.contains(&operation) {
        return Ok(());
    }
    let supported = if operations.is_empty() {
        "无".to_owned()
    } else {
        operations.join(", ")
    };
    Err(format!(
        "系统设置 {key} 不允许 {operation}，支持的更新操作: {supported}"
    ))
}

/// 列表项的匹配字段与匹配值（Python `_resolve_list_match`）。
fn list_match<'a>(
    spec: &'a Value,
    update: &'a SettingUpdate,
) -> Result<(Option<&'a str>, &'a Value), String> {
    let operation = &update.operation;
    let field = update
        .match_field
        .as_deref()
        .filter(|field| !field.is_empty())
        .or_else(|| spec["default_match_field"].as_str())
        .filter(|field| !field.is_empty());
    if let Value::Object(object) = &update.value {
        let field = field.ok_or_else(|| {
            format!("{operation} 需要提供 match_field，或使用带默认匹配字段的系统配置项")
        })?;
        let expected = if update.match_value.is_null() {
            object.get(field).unwrap_or(&Value::Null)
        } else {
            &update.match_value
        };
        if expected.is_null() {
            return Err(format!(
                "{operation} 缺少匹配值，请在 value.{field} 或 match_value 中提供"
            ));
        }
        return Ok((Some(field), expected));
    }
    Ok((
        field,
        if update.match_value.is_null() {
            &update.value
        } else {
            &update.match_value
        },
    ))
}

/// 按更新方式由当前值构造候选值（Python `_prepare_next_value`）。
fn next_value(spec: &Value, current: &Value, update: &SettingUpdate) -> Result<Value, String> {
    let operation = update.operation.as_str();
    match operation {
        "replace" => return Ok(update.value.clone()),
        "merge_dict" => {
            let mut merged = match current {
                Value::Null => Map::new(),
                Value::Object(object) => object.clone(),
                _ => return Err("merge_dict 仅支持当前值为 dict 的设置项".to_owned()),
            };
            match &update.value {
                Value::Null => {}
                Value::Object(object) => {
                    merged.extend(
                        object
                            .iter()
                            .map(|(key, value)| (key.clone(), value.clone())),
                    );
                }
                _ => return Err("merge_dict 的 value 必须是 dict 或 null".to_owned()),
            }
            for key in &update.remove_keys {
                merged.shift_remove(key);
            }
            return Ok(Value::Object(merged));
        }
        "upsert_list_item" | "remove_list_item" => {}
        _ => return Err(format!("不支持的操作: {operation}")),
    }
    let mut items = match current {
        Value::Null => Vec::new(),
        Value::Array(items) => items.clone(),
        _ => return Err(format!("{operation} 仅支持当前值为 list 的设置项")),
    };
    let (field, expected) = list_match(spec, update)?;
    let matches = |item: &Value| match field {
        Some(field) => item
            .as_object()
            .is_some_and(|item| py_eq(item.get(field).unwrap_or(&Value::Null), expected)),
        None => py_eq(item, expected),
    };
    if operation == "remove_list_item" {
        items.retain(|item| !matches(item));
        return Ok(Value::Array(items));
    }
    if update.value.is_null() {
        return Err("upsert_list_item 必须提供 value".to_owned());
    }
    match items.iter().position(matches) {
        Some(index) => items[index] = update.value.clone(),
        None => items.push(update.value.clone()),
    }
    Ok(Value::Array(items))
}

fn check_revision(key: &str, current: &Value, expected: Option<&str>) -> Result<(), WriteError> {
    if expected.is_some_and(|expected| expected != setting_revision(current)) {
        return Err(WriteError::Conflict(format!(
            "系统设置 {key} 的 expected_revision 已过期，请重新读取后再保存"
        )));
    }
    Ok(())
}

/// 按合同、修订标识或期望值更新一项设置，发布变更并返回脱敏后的前后值。
pub(crate) async fn update_by_contract(
    state: AppState,
    update: SettingUpdate,
) -> Result<Map<String, Value>, WriteError> {
    let service = state.auth()?;
    let spec =
        resolve_spec(&update.key).ok_or_else(|| format!("系统设置项 '{}' 不存在", update.key))?;
    let key = spec_str(spec, "key");
    let operation = update.operation.clone();
    let managed = update.managed;
    check_allowed(spec, &operation, managed)?;
    let (previous, event_value, changed, message) = if spec["source"] == "settings" {
        with_settings(&service, move |settings| {
            update_deployment_setting(settings, spec, &update)
        })
        .await??
    } else {
        let written = update_database_setting(&service, spec, &update).await?;
        (
            written.previous,
            written.value,
            written.changed,
            String::new(),
        )
    };
    if changed {
        state.publish_config_changed([key], event_value).await?;
    } else if !managed {
        state.recover_modules(key).await?;
    }
    let saved = load(&service, spec).await?;
    let redacted = should_redact(spec, &previous) || should_redact(spec, &saved);
    let shown = |value: &Value| {
        if should_redact(spec, value) {
            redact_setting_value(spec, value)
        } else {
            value.clone()
        }
    };
    let message = if !message.is_empty() {
        message
    } else if changed {
        format!("系统设置 {key} 已更新")
    } else {
        "配置值未发生变化".to_owned()
    };
    let out = json!({
        "message": message,
        "changed": changed,
        "operation": operation,
        "setting": {
            "setting_key": key,
            "source": spec["source"],
            "group": spec["group"],
            "label": spec["label"],
        },
        "previous_revision": setting_revision(&previous),
        "revision": setting_revision(&saved),
        "values_redacted": redacted,
        "previous_value": shown(&previous),
        "saved_value": shown(&saved),
    });
    match out {
        Value::Object(out) => Ok(out),
        _ => Ok(Map::new()),
    }
}

/// 更新部署设置，返回 `(旧值, 新值, 是否变化, 提示)`；在配置写锁内执行。
fn update_deployment_setting(
    settings: &mut Settings,
    spec: &Value,
    update: &SettingUpdate,
) -> Result<(Value, Value, bool, String), WriteError> {
    let key = spec_str(spec, "key");
    let previous = setting_json(settings, key).unwrap_or(Value::Null);
    check_revision(key, &previous, update.expected_revision.as_deref())?;
    let next = next_value(spec, &previous, update)?;
    let result = settings.update_setting(key, &PyValue::from_json(&next));
    if result.success == Some(false) {
        return Err(WriteError::Invalid(if result.message.is_empty() {
            format!("更新设置 {key} 失败")
        } else {
            result.message
        }));
    }
    let value = setting_json(settings, key).unwrap_or(Value::Null);
    Ok((
        previous,
        value,
        result.success == Some(true),
        result.message,
    ))
}

/// 更新系统配置。带修订标识或期望值时，比较与写入在同一事务里完成。
async fn update_database_setting(
    service: &AuthService,
    spec: &Value,
    update: &SettingUpdate,
) -> Result<Written, WriteError> {
    let key = spec_str(spec, "systemconfig_key");
    // 读出的存储配置总是补齐标识后的写法，修订标识与旧值都按它计算。
    let shown = |value: &Value| match key {
        "Storages" => normalize_storages(value, &Value::Null).unwrap_or_else(|_| value.clone()),
        TEMPLATES_KEY => editable(value),
        _ => value.clone(),
    };
    let candidate = |current: &Value| -> Result<Value, WriteError> {
        let next = next_value(spec, current, update)?;
        Ok(prepare_value(key, current, next)?)
    };
    if update.expected_revision.is_none() && update.expected_value.is_none() {
        let mut written =
            write_system_config(service, key, |current| candidate(&shown(current))).await?;
        written.previous = shown(&written.previous);
        return Ok(written);
    }
    let mut tx = ConfigTx::begin(service.pool()).await?;
    let stored = tx.lock(key).await?.value;
    let current = shown(&stored);
    check_revision(key, &current, update.expected_revision.as_deref())?;
    if let Some(expected) = &update.expected_value
        && !py_eq(&comparable(key, &current), &comparable(key, expected))
    {
        return Err(WriteError::Conflict(format!(
            "系统设置 {key} 已被其他会话更新，请重新加载后再保存"
        )));
    }
    let mut value = candidate(&current)?;
    let changed = if key == TEMPLATES_KEY {
        value = storable(value);
        !py_eq(&stored, &value)
    } else {
        !py_eq(&current, &value)
    };
    tx.set(key, &value).await?;
    tx.commit().await?;
    Ok(Written {
        changed,
        previous: current,
        value,
    })
}
