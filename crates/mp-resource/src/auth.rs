//! 站点认证参数的规范化（Python `app/application/site/auth.py`）。
//!
//! 认证资源的公共入口按 `站点_字段` 大写形态读取参数，旧版 API、CLI 配置与外部调用方可能提交资源清单里的原始
//! 字段名；这里补成前缀形态，并去掉其他认证站点的前缀字段（切换表单后不再保存旧凭据），未知扩展字段保留。

use serde_json::{Map, Value};

/// Python `str.upper()`（认证站点与字段名都是 ASCII，按 Unicode 大写即可）。
fn upper(text: &str) -> String {
    text.to_uppercase()
}

/// `normalize_site_auth_params(site, params, auth_sites)`。
#[must_use]
pub fn normalize_site_auth_params(
    site: Option<&str>,
    params: Option<&Map<String, Value>>,
    auth_sites: &Value,
) -> Map<String, Value> {
    let mut normalized = params.cloned().unwrap_or_default();
    let (Some(site), Some(params)) = (site.filter(|s| !s.is_empty()), params) else {
        return normalized;
    };
    if params.is_empty() {
        return normalized;
    }
    let Value::Object(auth_sites) = auth_sites else {
        return normalized;
    };
    let Some(Value::Object(site_config)) = auth_sites.get(site) else {
        return normalized;
    };
    let Some(Value::Object(definitions)) = site_config.get("params") else {
        return normalized;
    };
    let other_prefixes: Vec<String> = auth_sites
        .keys()
        .filter(|name| name.as_str() != site)
        .map(|name| format!("{}_", upper(name)))
        .collect();
    normalized.retain(|key, _| !other_prefixes.iter().any(|prefix| key.starts_with(prefix)));
    for raw_key in definitions.keys() {
        let env_key = format!("{}_{}", upper(site), upper(raw_key));
        if let Some(value) = params.get(&env_key) {
            normalized.insert(env_key.clone(), value.clone());
        } else if let Some(value) = params.get(raw_key) {
            normalized.insert(env_key.clone(), value.clone());
        }
        if *raw_key != env_key {
            normalized.shift_remove(raw_key);
        }
    }
    normalized
}

/// `normalize_site_auth_config(auth_config, auth_sites)`：持久化的 `UserSiteAuthParams`（`{site, params}`）
/// 规范化；配置缺失、`site` 不是文本或 `params` 不是对象时返回 `None`。
#[must_use]
pub fn normalize_site_auth_config(
    config: &Value,
    auth_sites: &Value,
) -> Option<Map<String, Value>> {
    let Value::Object(config) = config else {
        return None;
    };
    if config.is_empty() {
        return None;
    }
    let site = config.get("site")?.as_str()?;
    let params = config.get("params")?.as_object()?;
    let mut normalized = config.clone();
    normalized.insert(
        "params".into(),
        Value::Object(normalize_site_auth_params(
            Some(site),
            Some(params),
            auth_sites,
        )),
    );
    Some(normalized)
}
