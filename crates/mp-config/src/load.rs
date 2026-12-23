//! 配置来源与加载流程（Python `Settings.__init__` 与 `settings_customise_sources`）。
//!
//! 优先级从高到低：初始化参数、环境变量、`app.env`、secrets 目录、默认值。
//! 列表与字典字段在环境变量和 `app.env` 中按 JSON 解析，三个来源里的字典按键递归合并。

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use tracing::warn;

use crate::convert::generic_convert;
use crate::dotenv;
use crate::env::Environment;
use crate::error::{ConfigError, FieldError, SourceKind};
use crate::fields::{FIELDS, FieldSpec, SettingValues};
use crate::settings::{Settings, update_env_config};
use crate::value::{PyValue, py_strip};

/// 按字段名合并的来源数据，保持插入顺序。
type SourceData = Vec<(&'static str, PyValue)>;

/// 拒绝旧配置中 PostgreSQL 以外的数据库类型。
///
/// `DB_TYPE` 配置项已删除，数据库固定为 PostgreSQL。环境变量优先于 `app.env`；
/// 取值为空或 `postgresql`（不区分大小写）时照常，其余取值报错。
pub fn reject_unsupported_database_type(env: &Environment) -> Result<(), ConfigError> {
    let value = if let Some(value) = env.var("DB_TYPE") {
        Some(value.to_owned())
    } else {
        let path = env.env_file();
        if path.exists() {
            dotenv::read_values(&path, env.vars())
                .map_err(|e| ConfigError::io(&path, e))?
                .into_iter()
                .find(|(key, _)| key == "DB_TYPE")
                .and_then(|(_, value)| value)
        } else {
            None
        }
    };
    let Some(value) = value else { return Ok(()) };
    let stripped = py_strip(&value);
    if stripped.is_empty() || stripped.to_lowercase() == "postgresql" {
        return Ok(());
    }
    Err(ConfigError::UnsupportedDatabaseType {
        value: stripped.to_owned(),
    })
}

impl Settings {
    /// 从当前进程环境加载配置。
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_with(Environment::from_process(), Vec::new())
    }

    /// 从给定环境加载配置；`init` 为最高优先级的初始化参数（Python 的构造参数）。
    ///
    /// 与 Python 版相同，加载过程中被自动修正的值会写回 `app.env`（环境变量或 secret
    /// 提供的字段除外），并创建配置、临时、日志、Cookie 目录。
    pub fn load_with(env: Environment, init: Vec<(String, PyValue)>) -> Result<Self, ConfigError> {
        let settings = Self::resolve(env, init, true)?;
        for path in [
            settings.config_path(),
            settings.temp_path(),
            settings.log_path(),
            settings.cookie_path(),
        ] {
            if !path.exists() {
                fs::create_dir_all(&path).map_err(|e| ConfigError::io(&path, e))?;
            }
        }
        Ok(settings)
    }

    /// 只读加载：取值与 [`Self::load_with`] 相同，但不写回 `app.env`，也不创建任何目录。
    ///
    /// 供切换前检查使用（工单 #109）。返回的配置只应读取，不要再调用会写回的 `update_setting`。
    ///
    /// # Errors
    ///
    /// 与 [`Self::load_with`] 相同，只是没有写入与建目录的错误。
    pub fn load_read_only(env: Environment) -> Result<Self, ConfigError> {
        Self::resolve(env, Vec::new(), false)
    }

    /// 合并各来源、转换并校验；`write_back` 为真时把自动修正的值写回 `app.env`。
    fn resolve(
        env: Environment,
        init: Vec<(String, PyValue)>,
        write_back: bool,
    ) -> Result<Self, ConfigError> {
        reject_unsupported_database_type(&env)?;
        let env_file = env.env_file();

        let init_data: SourceData = init
            .into_iter()
            .filter_map(|(key, value)| Some((crate::fields::field(&key)?.name, value)))
            .collect();
        let env_data = string_source(SourceKind::Env, |name| env.var(name).map(str::to_owned))?;
        let dotenv_values = if env_file.is_file() {
            dotenv::read_values(&env_file, env.vars()).map_err(|e| ConfigError::io(&env_file, e))?
        } else {
            Vec::new()
        };
        let dotenv_data = string_source(SourceKind::DotEnv, |name| {
            dotenv_values
                .iter()
                .find(|(key, _)| key == name)
                .and_then(|(_, value)| value.clone())
        })?;

        // 与 pydantic-settings 的 deep_update 相同：低优先级为底，高优先级覆盖，字典递归合并。
        let mut data = dotenv_data;
        deep_update(&mut data, env_data);
        deep_update(&mut data, init_data);

        let mut secret_fields = BTreeSet::new();
        if let Some(dir) = env.secrets_dir() {
            let present: BTreeSet<&str> = data.iter().map(|(name, _)| *name).collect();
            for (name, value) in read_secrets(&dir, &present, &mut secret_fields) {
                data.push((name, value));
            }
        }

        let defaults = SettingValues::defaults(&env);
        // 通用转换：需要修正的值写回 app.env（受保护字段与环境变量中的字段除外）。
        for spec in FIELDS {
            let Some(slot) = data.iter_mut().find(|(name, _)| *name == spec.name) else {
                continue;
            };
            if slot.1.is_none() {
                continue;
            }
            let default = defaults.get(spec.name).unwrap_or(PyValue::None);
            let (converted, needs_update) = generic_convert(spec, &slot.1, &slot.1, &default, &env);
            if needs_update {
                if write_back {
                    update_env_config(&env_file, &env, &secret_fields, spec, &slot.1, &converted)
                        .map_err(|e| ConfigError::io(&env_file, e))?;
                }
                slot.1 = converted;
            }
        }

        // 类型与约束校验，错误汇总后一起报告。
        let mut values = defaults.clone();
        let mut errors = Vec::new();
        for spec in FIELDS {
            let Some((_, value)) = data.iter().find(|(name, _)| *name == spec.name) else {
                continue;
            };
            if let Err(message) = validate_value(&mut values, spec, value) {
                errors.push(FieldError {
                    field: spec.name,
                    message,
                });
            }
        }
        if !errors.is_empty() {
            return Err(ConfigError::Validation { errors });
        }

        Ok(Self::from_parts(
            values,
            defaults,
            secret_fields,
            env,
            env_file,
        ))
    }
}

/// 按类型转换并检查约束，成功时写入 `values`。
pub(crate) fn validate_value(
    values: &mut SettingValues,
    spec: &FieldSpec,
    value: &PyValue,
) -> Result<(), String> {
    let coerced = coerce_checked(spec, value)?;
    values.set(spec.name, &coerced)
}

/// 按类型做宽松转换并检查 `ge`/`le` 约束（pydantic 校验）。
pub(crate) fn coerce_checked(spec: &FieldSpec, value: &PyValue) -> Result<PyValue, String> {
    let coerced = SettingValues::coerce(spec.name, value)?;
    if let PyValue::Int(number) = coerced {
        if let Some(ge) = spec.ge
            && number < i128::from(ge)
        {
            return Err(format!("应大于或等于 {ge}"));
        }
        if let Some(le) = spec.le
            && number > i128::from(le)
        {
            return Err(format!("应小于或等于 {le}"));
        }
    }
    Ok(coerced)
}

/// 环境变量或 `app.env`：列表、字典字段按 JSON 解析，失败即报错；其余保持字符串。
fn string_source(
    origin: SourceKind,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<SourceData, ConfigError> {
    let mut data = Vec::new();
    for spec in FIELDS {
        let Some(raw) = lookup(spec.name) else {
            continue;
        };
        let value = if spec.kind.is_complex() {
            PyValue::parse_json(&raw).map_err(|_| ConfigError::Source {
                field: spec.name,
                origin,
            })?
        } else {
            PyValue::Str(raw)
        };
        data.push((spec.name, value));
    }
    Ok(data)
}

fn deep_update(base: &mut SourceData, overrides: SourceData) {
    for (name, value) in overrides {
        match base.iter_mut().find(|(key, _)| *key == name) {
            Some(slot) => merge_value(&mut slot.1, value),
            None => base.push((name, value)),
        }
    }
}

fn merge_value(base: &mut PyValue, value: PyValue) {
    match (base, value) {
        (PyValue::Dict(base_items), PyValue::Dict(items)) => {
            for (key, item) in items {
                match base_items.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => merge_value(&mut slot.1, item),
                    None => base_items.push((key, item)),
                }
            }
        }
        (slot, value) => *slot = value,
    }
}

/// 读取 secrets 目录（Python `_DeploymentSecretsSource`）。
///
/// 按字段名精确匹配文件名；存在文件的字段都记入 `protected`（即使被更高优先级来源遮蔽
/// 或文件无效），不再允许写回 `app.env`。空文件、不足 16 个字符的 `API_TOKEN`、
/// 解析或校验失败的文件跳过并只告警字段名。目录不存在时静默跳过。
fn read_secrets(
    dir: &Path,
    present: &BTreeSet<&str>,
    protected: &mut BTreeSet<String>,
) -> SourceData {
    let mut values = Vec::new();
    let entries = match list_directory(dir) {
        Ok(Some(entries)) => entries,
        Ok(None) => return values,
        Err(_) => {
            warn!("secrets 目录不可用，请检查目录类型与读取权限");
            return values;
        }
    };
    for spec in FIELDS {
        if !entries.contains(spec.name) {
            continue;
        }
        protected.insert(spec.name.to_owned());
        if present.contains(spec.name) {
            continue;
        }
        if let Some(value) = read_secret(&dir.join(spec.name), spec) {
            values.push((spec.name, value));
        } else {
            warn!(
                "配置项 '{}' 的 secret 无法读取或格式无效，已跳过，请检查文件与字段格式",
                spec.name
            );
        }
    }
    values
}

fn list_directory(dir: &Path) -> io::Result<Option<BTreeSet<String>>> {
    let meta = match fs::metadata(dir) {
        Ok(meta) => meta,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return Err(io::Error::from(io::ErrorKind::NotADirectory));
    }
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        if let Ok(name) = entry?.file_name().into_string() {
            names.insert(name);
        }
    }
    Ok(Some(names))
}

fn read_secret(path: &Path, spec: &FieldSpec) -> Option<PyValue> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let text = dotenv::normalize_newlines(text);
    let raw = py_strip(&text);
    if raw.is_empty() || (spec.name == "API_TOKEN" && raw.chars().count() < 16) {
        return None;
    }
    let value = if spec.kind.is_complex() {
        PyValue::parse_json(raw).ok()?
    } else {
        PyValue::str(raw)
    };
    coerce_checked(spec, &value).ok()
}
