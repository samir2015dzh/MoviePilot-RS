//! 多个爬虫共用的响应字段规则：列表字段，以及 Rousi.pro 与 `SunnyPT` 相同的促销结构。

use serde_json::{Map, Value};

use super::common::{field, invalid_structure};
use crate::adapter::SearchFailure;
use crate::module::SiteAccess;
use crate::time::{normalize_datetime, now};
use crate::value::truthy;

/// `value or []`：空值视为空列表，其他非列表结构为异常。
pub(crate) fn items(value: Option<&Value>) -> Result<&[Value], SearchFailure> {
    match value {
        Some(Value::Array(items)) => Ok(items),
        value if !truthy(value) => Ok(&[]),
        _ => Err(invalid_structure()),
    }
}

/// 站点原样给出的倍率；整数统一成浮点数，其他类型保留原值。
pub(super) fn factor(item: &Map<String, Value>, name: &str) -> Value {
    let value = field(item, name);
    value.as_f64().map_or(value, Value::from)
}

/// Python `float(value)`。
pub(crate) fn py_float(value: &Value) -> Result<f64, SearchFailure> {
    match value {
        Value::Number(n) => n.as_f64().ok_or_else(invalid_structure),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::String(s) => mp_config::py_strip(s).parse().map_err(|_| {
            SearchFailure::value_error(format!(
                "could not convert string to float: {}",
                mp_config::str_repr(s)
            ))
        }),
        _ => Err(invalid_structure()),
    }
}

/// 生效中的促销：下载、上传系数与到期时间；没有促销时为原始倍率。
pub(super) fn promotion(
    access: &SiteAccess,
    item: &Map<String, Value>,
) -> Result<(f64, f64, Value), SearchFailure> {
    let none = (1.0, 1.0, Value::Null);
    let Some(promotion) = item.get("promotion").filter(|p| truthy(Some(p))) else {
        return Ok(none);
    };
    let promotion = promotion.as_object().ok_or_else(invalid_structure)?;
    if !truthy(promotion.get("is_active")) {
        return Ok(none);
    }
    let factor = |name: &str| promotion.get(name).map_or(Ok(1.0), py_float);
    let until = promotion.get("until").filter(|u| truthy(Some(u)));
    Ok((
        factor("down_multiplier")?,
        factor("up_multiplier")?,
        normalize_datetime(until, now(access.tz()), access.tz()),
    ))
}
