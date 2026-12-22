//! 通用类型转换（Python `Settings.generic_type_converter`）与字段专用策略。

use tracing::{error, warn};

use crate::env::Environment;
use crate::fields::{Converter, FieldKind, FieldSpec, Validator};
use crate::value::{PyValue, parse_py_float, parse_py_int, py_strip};

/// 已删除的内置媒体元数据来源；旧配置里残留的这些值在加载与保存时剔除。
const REMOVED_MEDIA_SOURCES: [&str; 4] = ["bangumi", "anilist", "imdb", "tvdb"];

/// 把配置值转换成字段期望的类型，返回 `(转换后的值, 是否需要回写)`。
///
/// 语义与 Python 一致：先走字段专用转换；`None` 取默认值；字符串先去两端空白；
/// `Optional` 字段的空串取默认值；布尔、整数、浮点、字符串按各自规则转换，
/// 转换失败取默认值并要求回写；其余类型原样保留。
#[must_use]
pub fn generic_convert(
    spec: &FieldSpec,
    value: &PyValue,
    original: &PyValue,
    default: &PyValue,
    env: &Environment,
) -> (PyValue, bool) {
    match spec.policy.converter {
        Some(Converter::ApiToken) => return normalize_api_token(value, original, env),
        Some(Converter::MediaSources) => return drop_removed_media_sources(value, original),
        None => {}
    }
    let original_str = original.py_str();
    if value.is_none() {
        return (default.clone(), "None" != original_str);
    }
    let value = match value {
        PyValue::Str(s) => PyValue::Str(py_strip(s).to_owned()),
        other => other.clone(),
    };
    if spec.kind.is_optional() && matches!(&value, PyValue::Str(s) if s.is_empty()) {
        return (default.clone(), default.py_str() != original_str);
    }
    let changed = |converted: &PyValue| converted.py_str() != original_str;
    match spec.kind {
        FieldKind::Bool => match &value {
            PyValue::Bool(b) => (value.clone(), b_str(*b) != original_str.to_lowercase()),
            PyValue::Str(s) => match s.to_lowercase().as_str() {
                "false" | "no" | "0" | "off" => {
                    (PyValue::Bool(false), "false" != original_str.to_lowercase())
                }
                "true" | "yes" | "1" | "on" => {
                    (PyValue::Bool(true), "true" != original_str.to_lowercase())
                }
                _ => (default.clone(), true),
            },
            PyValue::Int(_) | PyValue::Float(_) => {
                let b = value.truthy();
                (PyValue::Bool(b), b_str(b) != original_str.to_lowercase())
            }
            _ => (default.clone(), true),
        },
        FieldKind::Int => match &value {
            PyValue::Int(_) | PyValue::Bool(_) => {
                let changed = changed(&value);
                (value, changed)
            }
            PyValue::Str(s) => match parse_py_int(s) {
                Some(i) => {
                    let converted = PyValue::Int(i);
                    let changed = changed(&converted);
                    (converted, changed)
                }
                None => conversion_failed(spec, &value, default, "invalid literal for int()"),
            },
            _ => (default.clone(), true),
        },
        FieldKind::Float => match &value {
            #[allow(clippy::cast_precision_loss)]
            PyValue::Int(i) => {
                let converted = PyValue::Float(*i as f64);
                let changed = changed(&converted);
                (converted, changed)
            }
            PyValue::Float(_) => {
                let changed = changed(&value);
                (value, changed)
            }
            PyValue::Str(s) => match parse_py_float(s) {
                Some(f) => {
                    let converted = PyValue::Float(f);
                    let changed = changed(&converted);
                    (converted, changed)
                }
                None => {
                    conversion_failed(spec, &value, default, "could not convert string to float")
                }
            },
            _ => (default.clone(), true),
        },
        FieldKind::Str => {
            let converted = py_strip(&value.py_str()).to_owned();
            let changed = converted != original_str;
            (PyValue::Str(converted), changed)
        }
        _ => {
            let changed = changed(&value);
            (value, changed)
        }
    }
}

fn b_str(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

fn conversion_failed(
    spec: &FieldSpec,
    value: &PyValue,
    default: &PyValue,
    reason: &str,
) -> (PyValue, bool) {
    if spec.hides_value() {
        error!(
            "配置项 '{}' 的值无法转换成正确的类型，使用默认值，错误信息: {reason}",
            spec.name
        );
        return (default.clone(), true);
    }
    error!(
        "配置项 '{}' 的值 '{}' 无法转换成正确的类型，使用默认值 '{}'，错误信息: {reason}",
        spec.name,
        value.py_str(),
        default.py_str()
    );
    (default.clone(), true)
}

/// 校验并规范化 `API_TOKEN`：去两端空白，空值为 `None`，不足 16 个字符时随机生成新令牌。
fn normalize_api_token(value: &PyValue, original: &PyValue, env: &Environment) -> (PyValue, bool) {
    let original_str = original.py_str();
    let token = match value {
        PyValue::Str(s) => py_strip(s),
        _ => "",
    };
    if token.is_empty() {
        return (PyValue::None, !matches!(original_str.as_str(), "" | "None"));
    }
    if token.chars().count() < 16 {
        warn!("'API_TOKEN' 长度不足 16 个字符，存在安全隐患，已随机生成新的安全令牌");
        return (PyValue::Str(env.token_urlsafe(16)), true);
    }
    (PyValue::str(token), token != original_str)
}

/// 从媒体来源中剔除已删除的内置来源，剔除后为空时回到 `themoviedb`。
fn drop_removed_media_sources(value: &PyValue, original: &PyValue) -> (PyValue, bool) {
    let text = if value.truthy() {
        value.py_str()
    } else {
        String::new()
    };
    let kept: Vec<&str> = py_strip(&text)
        .split(',')
        .map(py_strip)
        .filter(|item| !item.is_empty())
        .filter(|item| !REMOVED_MEDIA_SOURCES.contains(&item.to_lowercase().as_str()))
        .collect();
    let normalized = if kept.is_empty() {
        "themoviedb".to_owned()
    } else {
        kept.join(",")
    };
    let changed = normalized != original.py_str();
    (PyValue::Str(normalized), changed)
}

/// 执行字段的额外校验，返回错误说明。
#[must_use]
pub fn validate(validator: Validator, value: &PyValue) -> Option<String> {
    match validator {
        // Python 版只在 free-threaded 解释器上要求启用 Rust 加速，Rust 进程不存在这个约束。
        Validator::RustAccel => None,
        Validator::SiteUserAgent => validate_site_user_agent(value),
    }
}

fn validate_site_user_agent(value: &PyValue) -> Option<String> {
    let illegal = || Some("站点默认浏览器标识(UA)包含非法字符，请检查配置".to_owned());
    match value {
        PyValue::None => None,
        PyValue::Str(s) => {
            if s != py_strip(s)
                || s.chars().any(|c| {
                    (u32::from(c) < 0x20 && c != '\t') || c == '\u{7f}' || u32::from(c) > 0xff
                })
            {
                illegal()
            } else {
                None
            }
        }
        _ => Some("站点默认浏览器标识(UA)格式无效".to_owned()),
    }
}
