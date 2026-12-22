//! 已加载的配置与回写（Python `update_env_config`、`update_setting`、`update_settings`）。

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use tracing::{info, warn};

use crate::convert::{generic_convert, validate};
use crate::dotenv;
use crate::env::Environment;
use crate::fields::{FieldSpec, SettingValues, field};
use crate::load::coerce_checked;
use crate::value::PyValue;

/// 已加载的部署配置。通过 `Deref` 读取字段值，修改只能经由 [`Settings::update_setting`]。
#[derive(Clone)]
pub struct Settings {
    values: SettingValues,
    defaults: SettingValues,
    secret_fields: BTreeSet<String>,
    env: Environment,
    env_file: PathBuf,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("env_file", &self.env_file)
            .field("secret_fields", &self.secret_fields)
            .field("values", &self.values)
            .finish_non_exhaustive()
    }
}

impl Deref for Settings {
    type Target = SettingValues;

    fn deref(&self) -> &SettingValues {
        &self.values
    }
}

/// 单项更新的结果：`success` 为 `Some(true)` 成功、`Some(false)` 失败、`None` 无需更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateResult {
    /// 是否成功
    pub success: Option<bool>,
    /// 提示或错误说明，成功且无提示时为空串
    pub message: String,
}

impl UpdateResult {
    fn new(success: Option<bool>, message: impl Into<String>) -> Self {
        Self {
            success,
            message: message.into(),
        }
    }
}

impl Settings {
    pub(crate) fn from_parts(
        values: SettingValues,
        defaults: SettingValues,
        secret_fields: BTreeSet<String>,
        env: Environment,
        env_file: PathBuf,
    ) -> Self {
        Self {
            values,
            defaults,
            secret_fields,
            env,
            env_file,
        }
    }

    /// 用给定字段值直接构造：不读任何来源、不写回、不建目录（Python `model_construct`）。
    #[must_use]
    pub fn from_values(env: Environment, values: SettingValues) -> Self {
        let defaults = SettingValues::defaults(&env);
        let env_file = env.env_file();
        Self::from_parts(values, defaults, BTreeSet::new(), env, env_file)
    }

    /// 全部字段值。
    #[must_use]
    pub fn values(&self) -> &SettingValues {
        &self.values
    }

    /// 由 secret 文件管理的字段（含被更高优先级来源遮蔽或文件无效的），不允许经接口修改。
    #[must_use]
    pub fn secret_fields(&self) -> &BTreeSet<String> {
        &self.secret_fields
    }

    /// 加载时使用的进程环境。
    #[must_use]
    pub fn environment(&self) -> &Environment {
        &self.env
    }

    /// 回写使用的 `app.env` 路径（由环境变量 `CONFIG_DIR` 决定）。
    #[must_use]
    pub fn env_file(&self) -> &Path {
        &self.env_file
    }

    /// 字段默认值（本次加载生成的随机默认值保持不变）。
    #[must_use]
    pub fn default_value(&self, name: &str) -> Option<PyValue> {
        self.defaults.get(name)
    }

    /// 更新单个配置项并写回 `app.env`。
    ///
    /// 与 Python 版一致：未声明的字段（包括派生属性）报“不存在”；secret 管理的字段只接受
    /// 与当前值相等的值；按通用转换规则规范化后执行字段校验；需要时写回 `app.env`，
    /// 字段已由环境变量提供时不写并报失败；写回成功才修改内存中的值。
    ///
    /// 与 Python 版不同：转换后的值不符合字段类型或 `ge`/`le` 约束时直接报失败、不写回
    /// （Python 版会把它写进 `app.env`，导致下次启动校验失败）；`SECRET_KEY`、`RESOURCE_SECRET_KEY` 不接受空值
    /// （Python 版会写入空串，之后用空密钥签发令牌）；提示与日志不带出密钥类字段的值（见
    /// [`FieldSpec::hides_value`](crate::fields::FieldSpec::hides_value)）。
    pub fn update_setting(&mut self, key: &str, value: &PyValue) -> UpdateResult {
        let Some(spec) = field(key) else {
            return UpdateResult::new(Some(false), format!("配置项 '{key}' 不存在"));
        };
        let original = self.values.get(key).unwrap_or(PyValue::None);
        if self.secret_fields.contains(key) {
            if value.py_eq(&original) {
                return UpdateResult::new(None, "");
            }
            return UpdateResult::new(
                Some(false),
                format!("配置项 '{key}' 由 secret 文件管理，请修改文件并重启"),
            );
        }
        let default = self.defaults.get(key).unwrap_or(PyValue::None);
        let (converted, needs_update) =
            generic_convert(spec, value, &original, &default, &self.env);
        if let Some(validator) = spec.policy.validate
            && let Some(message) = validate(validator, &converted)
        {
            return UpdateResult::new(Some(false), message);
        }
        if matches!(key, "SECRET_KEY" | "RESOURCE_SECRET_KEY") && converted.py_str().is_empty() {
            return UpdateResult::new(Some(false), format!("配置项 '{key}' 不能为空"));
        }
        if !needs_update && value.py_str() == converted.py_str() {
            return UpdateResult::new(None, "");
        }
        let coerced = match coerce_checked(spec, &converted) {
            Ok(coerced) => coerced,
            Err(_) if spec.hides_value() => {
                return UpdateResult::new(
                    Some(false),
                    format!("配置项 '{key}' 的值无法转换成正确的类型"),
                );
            }
            Err(reason) => {
                return UpdateResult::new(
                    Some(false),
                    format!(
                        "配置项 '{key}' 的值 '{}' 无法转换成正确的类型：{reason}",
                        value.py_str()
                    ),
                );
            }
        };
        match update_env_config(
            &self.env_file,
            &self.env,
            &self.secret_fields,
            spec,
            value,
            &converted,
        ) {
            Ok((true, message)) => {
                // coerce_checked 已确认类型可以转换。
                let _ = self.values.set(key, &coerced);
                UpdateResult::new(Some(true), message)
            }
            Ok((false, message)) => UpdateResult::new(Some(false), message),
            Err(e) => UpdateResult::new(Some(false), e.to_string()),
        }
    }

    /// 依次更新多个配置项，返回逐项结果（顺序与输入相同）。
    pub fn update_settings<K: Into<String>>(
        &mut self,
        items: impl IntoIterator<Item = (K, PyValue)>,
    ) -> Vec<(String, UpdateResult)> {
        items
            .into_iter()
            .map(|(key, value)| {
                let key = key.into();
                let result = self.update_setting(&key, &value);
                (key, result)
            })
            .collect()
    }
}

/// 按字段策略序列化并写回 `app.env`，返回 `(是否写入, 提示)`。
///
/// secret 管理的字段与环境变量中已设置的字段不写；值为 `None` 时删除该键；
/// 列表与字典写成 `json.dumps` 的结果，其余写成 Python `str()`，一律用单引号包裹。
pub(crate) fn update_env_config(
    env_file: &Path,
    env: &Environment,
    protected: &BTreeSet<String>,
    spec: &FieldSpec,
    original: &PyValue,
    converted: &PyValue,
) -> io::Result<(bool, String)> {
    let name = spec.name;
    if protected.contains(name) {
        let message = format!("配置项 '{name}' 由 secret 文件管理，请修改文件并重启");
        warn!("{message}");
        return Ok((false, message));
    }
    let mut message = String::new();
    let is_converted = !original.is_none() && original.py_str() != converted.py_str();
    if is_converted {
        message = if spec.policy.sensitive || (spec.hides_value() && !original.py_str().is_empty())
        {
            format!("配置项 '{name}' 的值无效，已替换为安全值")
        } else {
            format!(
                "配置项 '{name}' 的值 '{}' 无效，已替换为 '{}'",
                original.py_str(),
                converted.py_str()
            )
        };
        warn!("{message}");
    }
    if env.var(name).is_some() {
        let message = format!("配置项 '{name}' 已在环境变量中设置，请手动更新以保持一致性");
        warn!("{message}");
        return Ok((false, message));
    }
    if converted.is_none() {
        dotenv::unset_key(env_file, name)?;
        info!("配置项 '{name}' 已清空，从 'app.env' 中移除");
        return Ok((true, message));
    }
    let text = match converted {
        PyValue::List(_) | PyValue::Dict(_) => converted.json_dumps(),
        other => other.py_str(),
    };
    dotenv::set_key(env_file, name, &text)?;
    if is_converted {
        info!("配置项 '{name}' 已自动修正并写入到 'app.env' 文件");
    }
    Ok((true, message))
}
