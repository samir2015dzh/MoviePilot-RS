//! 网页用户权限：Python `app/domain/authorization.py` 的 `normalize_web_permissions`、
//! `has_web_permission`，以及登录响应里 `UserPermissions`（TypedDict）的序列化投影。

use serde_json::{Map, Value};

use crate::lax;

/// 网页权限顶层分类。
pub const WEB_PERMISSION_CATEGORIES: [&str; 3] = ["search", "subscribe", "manage"];

/// 归一化权限：三个分类只认 `true`，`features` 只保留布尔值。
#[must_use]
pub fn normalize_web_permissions(permissions: Option<&Value>) -> Map<String, Value> {
    let source = permissions.and_then(Value::as_object);
    let mut features = Map::new();
    if let Some(raw) = source
        .and_then(|s| s.get("features"))
        .and_then(Value::as_object)
    {
        for (key, value) in raw {
            if let Value::Bool(b) = value {
                features.insert(key.clone(), Value::Bool(*b));
            }
        }
    }
    let mut normalized = Map::new();
    for category in WEB_PERMISSION_CATEGORIES {
        let granted = source.and_then(|s| s.get(category)) == Some(&Value::Bool(true));
        normalized.insert(category.to_owned(), Value::Bool(granted));
    }
    normalized.insert("features".to_owned(), Value::Object(features));
    normalized
}

/// 是否具备分类权限及可选功能权限（超级管理员始终放行；未配置的功能键继承分类权限）。
#[must_use]
pub fn has_web_permission(
    is_superuser: bool,
    permissions: Option<&Value>,
    category: &str,
    feature: Option<&str>,
) -> bool {
    if is_superuser {
        return true;
    }
    if !WEB_PERMISSION_CATEGORIES.contains(&category) {
        return false;
    }
    let normalized = normalize_web_permissions(permissions);
    if normalized.get(category) != Some(&Value::Bool(true)) {
        return false;
    }
    if let Some(feature) = feature.filter(|f| !f.is_empty())
        && normalized["features"].get(feature) == Some(&Value::Bool(false))
    {
        return false;
    }
    true
}

/// 登录响应 `Token.permissions` 的投影（pydantic 校验 `UserPermissions` 后的输出）。
///
/// 只保留 `search/subscribe/manage/admin/features`，按声明顺序输出，布尔值按宽松规则转换。
/// 与 Python 不同：值无法转换成布尔时 Python 版整个请求 500，这里丢弃该键。
#[must_use]
pub fn project_token_permissions(permissions: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(source) = permissions.and_then(Value::as_object) else {
        return out;
    };
    for key in ["search", "subscribe", "manage", "admin"] {
        if let Some(value) = source.get(key)
            && let Ok(b) = lax::lax_bool(value)
        {
            out.insert(key.to_owned(), Value::Bool(b));
        }
    }
    if let Some(raw) = source.get("features").and_then(Value::as_object) {
        let mut features = Map::new();
        for (key, value) in raw {
            if let Ok(b) = lax::lax_bool(value) {
                features.insert(key.clone(), Value::Bool(b));
            }
        }
        out.insert("features".to_owned(), Value::Object(features));
    }
    out
}
