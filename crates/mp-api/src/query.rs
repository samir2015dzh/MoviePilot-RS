//! 查询参数：按路由声明（[`Param`]）校验，错误与 `FastAPI` + pydantic 的 422 一致。
//!
//! - 同名参数取最后一个值（列表参数取全部）；空串照常交给类型校验（`?page=` 是 `int_parsing`）。
//! - 问题按声明顺序累积，全部列出。
//! - 鉴权依赖先于查询参数校验（`FastAPI` 先解析依赖），所以 401/403 优先于 422，由
//!   [`crate::registry`] 的中间件保证。

use serde_json::Value;

use crate::response::{ApiError, ValidationIssue, int_message};

/// 参数类型。
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// `Optional[int]`，可带 `ge`/`le` 约束。
    Int {
        /// 下限（含）。
        ge: Option<i64>,
        /// 上限（含）。
        le: Option<i64>,
    },
    /// `Optional[bool]`（pydantic 宽松布尔）。
    Bool,
    /// `Optional[str]`。
    Str,
    /// `Optional[str]`，带 `max_length`（按字符计）。
    BoundedStr {
        /// 最大字符数。
        max_length: usize,
    },
    /// `list[str]`（同名参数全部收集）。
    StrList,
    /// `Optional[Literal[...]]`。
    Literal(&'static [&'static str]),
    /// `Optional[Enum]`：`normalize` 把输入换成枚举值（不接受时为 `None`），错误文案列出 `members`。
    Enum {
        /// 枚举成员值（错误文案与 openapi 用）。
        members: &'static [&'static str],
        /// 输入到枚举值的转换（Python 枚举构造，含 `_missing_`）。
        normalize: fn(&str) -> Option<String>,
    },
}

/// 查询参数声明。
#[derive(Debug, Clone, Copy)]
pub struct Param {
    /// 参数名。
    pub name: &'static str,
    /// 类型。
    pub kind: Kind,
    /// 是否必填。
    pub required: bool,
}

impl Param {
    /// 可选整数。
    #[must_use]
    pub const fn int(name: &'static str) -> Self {
        Self {
            name,
            kind: Kind::Int { ge: None, le: None },
            required: false,
        }
    }

    /// 带范围的可选整数。
    #[must_use]
    pub const fn int_range(name: &'static str, ge: Option<i64>, le: Option<i64>) -> Self {
        Self {
            name,
            kind: Kind::Int { ge, le },
            required: false,
        }
    }

    /// 可选布尔。
    #[must_use]
    pub const fn bool(name: &'static str) -> Self {
        Self {
            name,
            kind: Kind::Bool,
            required: false,
        }
    }

    /// 可选字符串。
    #[must_use]
    pub const fn str(name: &'static str) -> Self {
        Self {
            name,
            kind: Kind::Str,
            required: false,
        }
    }

    /// 必填字符串。
    #[must_use]
    pub const fn required_str(name: &'static str) -> Self {
        Self {
            name,
            kind: Kind::Str,
            required: true,
        }
    }

    /// 带最大长度的可选字符串。
    #[must_use]
    pub const fn bounded_str(name: &'static str, max_length: usize) -> Self {
        Self {
            name,
            kind: Kind::BoundedStr { max_length },
            required: false,
        }
    }

    /// 字符串列表。
    #[must_use]
    pub const fn str_list(name: &'static str) -> Self {
        Self {
            name,
            kind: Kind::StrList,
            required: false,
        }
    }

    /// 可选的字面量枚举。
    #[must_use]
    pub const fn literal(name: &'static str, allowed: &'static [&'static str]) -> Self {
        Self {
            name,
            kind: Kind::Literal(allowed),
            required: false,
        }
    }

    /// 可选的枚举。
    #[must_use]
    pub const fn enumeration(
        name: &'static str,
        members: &'static [&'static str],
        normalize: fn(&str) -> Option<String>,
    ) -> Self {
        Self {
            name,
            kind: Kind::Enum { members, normalize },
            required: false,
        }
    }

    /// 兼容分页的 `page`（`ge=1`）。
    pub const PAGE: Self = Self::int_range("page", Some(1), None);
    /// 兼容分页的 `count`（`1..=200`）。
    pub const COUNT: Self = Self::int_range("count", Some(1), Some(200));
}

/// 兼容分页参数对。
pub const PAGINATION: &[Param] = &[Param::PAGE, Param::COUNT];

/// 校验后的参数值。
#[derive(Debug, Clone, PartialEq)]
enum Parsed {
    Int(i64),
    Bool(bool),
    Str(String),
    List(Vec<String>),
}

/// 一次请求的查询参数（原始值与按声明校验后的值）。
#[derive(Debug, Clone, Default)]
pub struct Query {
    raw: Vec<(String, String)>,
    parsed: Vec<(&'static str, Parsed)>,
}

impl Query {
    /// 解析查询串（`application/x-www-form-urlencoded`）。
    #[must_use]
    pub fn from_query_string(query: Option<&str>) -> Self {
        let raw = query
            .map(|q| {
                form_urlencoded::parse(q.as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            raw,
            parsed: Vec::new(),
        }
    }

    /// 按声明校验；有问题时返回 422。
    pub fn validate(mut self, params: &[Param]) -> Result<Self, ApiError> {
        let mut issues = Vec::new();
        for param in params {
            if let Kind::StrList = param.kind {
                let values: Vec<String> = self
                    .raw
                    .iter()
                    .filter(|(k, _)| k == param.name)
                    .map(|(_, v)| v.clone())
                    .collect();
                if !values.is_empty() {
                    self.parsed.push((param.name, Parsed::List(values)));
                } else if param.required {
                    issues.push(missing(param.name));
                }
                continue;
            }
            let Some(raw) = self.last(param.name).map(str::to_owned) else {
                if param.required {
                    issues.push(missing(param.name));
                }
                continue;
            };
            match parse_value(param, &raw) {
                Ok(value) => self.parsed.push((param.name, value)),
                Err(issue) => issues.push(issue),
            }
        }
        if issues.is_empty() {
            Ok(self)
        } else {
            Err(ApiError::validation(issues))
        }
    }

    /// 原始值（同名取最后一个）。
    #[must_use]
    pub fn last(&self, name: &str) -> Option<&str> {
        self.raw
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// 请求里是否出现任一参数（Python `name in request.query_params`）。
    #[must_use]
    pub fn present_any(&self, names: &[&str]) -> bool {
        self.raw.iter().any(|(k, _)| names.contains(&k.as_str()))
    }

    /// 原始值按 Python `int()` 解释（集合响应头用；无法解释时为 `None`）。
    #[must_use]
    pub fn raw_int(&self, name: &str) -> Option<i64> {
        let raw = self.last(name)?;
        mp_config::parse_py_int(raw.trim()).and_then(|v| i64::try_from(v).ok())
    }

    fn parsed(&self, name: &str) -> Option<&Parsed> {
        self.parsed.iter().find(|(k, _)| *k == name).map(|(_, v)| v)
    }

    /// 校验后的整数。
    #[must_use]
    pub fn int(&self, name: &str) -> Option<i64> {
        match self.parsed(name) {
            Some(Parsed::Int(n)) => Some(*n),
            _ => None,
        }
    }

    /// 校验后的布尔。
    #[must_use]
    pub fn bool(&self, name: &str) -> Option<bool> {
        match self.parsed(name) {
            Some(Parsed::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    /// 校验后的字符串。
    #[must_use]
    pub fn str(&self, name: &str) -> Option<&str> {
        match self.parsed(name) {
            Some(Parsed::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// 校验后的字符串列表。
    #[must_use]
    pub fn list(&self, name: &str) -> Option<&[String]> {
        match self.parsed(name) {
            Some(Parsed::List(items)) => Some(items),
            _ => None,
        }
    }
}

fn missing(name: &str) -> ValidationIssue {
    ValidationIssue::new(&["query", name], "Field required", "missing")
}

fn parse_value(param: &Param, raw: &str) -> Result<Parsed, ValidationIssue> {
    let location = ["query", param.name];
    match param.kind {
        Kind::Int { ge, le } => {
            match mp_auth::lax::optional_int(Some(&Value::String(raw.to_owned()))) {
                Ok(Some(n)) => {
                    if let Some(ge) = ge.filter(|ge| n < *ge) {
                        return Err(ValidationIssue::new(
                            &location,
                            format!("Input should be greater than or equal to {ge}"),
                            "greater_than_equal",
                        ));
                    }
                    if let Some(le) = le.filter(|le| n > *le) {
                        return Err(ValidationIssue::new(
                            &location,
                            format!("Input should be less than or equal to {le}"),
                            "less_than_equal",
                        ));
                    }
                    Ok(Parsed::Int(n))
                }
                Ok(None) => Err(ValidationIssue::new(
                    &location,
                    int_message("int_parsing"),
                    "int_parsing",
                )),
                Err(e) => Err(ValidationIssue::new(&location, int_message(e.0), e.0)),
            }
        }
        Kind::Bool => mp_auth::lax::lax_bool(&Value::String(raw.to_owned()))
            .map(Parsed::Bool)
            .map_err(|_| {
                ValidationIssue::new(
                    &location,
                    "Input should be a valid boolean, unable to interpret input",
                    "bool_parsing",
                )
            }),
        Kind::Str | Kind::StrList => Ok(Parsed::Str(raw.to_owned())),
        Kind::BoundedStr { max_length } => {
            if raw.chars().count() > max_length {
                Err(ValidationIssue::new(
                    &location,
                    format!(
                        "String should have at most {max_length} character{}",
                        if max_length == 1 { "" } else { "s" }
                    ),
                    "string_too_long",
                ))
            } else {
                Ok(Parsed::Str(raw.to_owned()))
            }
        }
        Kind::Literal(allowed) => {
            if allowed.contains(&raw) {
                Ok(Parsed::Str(raw.to_owned()))
            } else {
                Err(ValidationIssue::new(
                    &location,
                    format!("Input should be {}", expected_values(allowed)),
                    "literal_error",
                ))
            }
        }
        Kind::Enum { members, normalize } => normalize(raw).map(Parsed::Str).ok_or_else(|| {
            ValidationIssue::new(
                &location,
                format!("Input should be {}", expected_values(members)),
                "enum",
            )
        }),
    }
}

/// pydantic 的候选值列表：`'a', 'b' or 'c'`。
pub(crate) fn expected_values(allowed: &[&str]) -> String {
    let expected: Vec<String> = allowed.iter().map(|a| format!("'{a}'")).collect();
    match expected.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => expected.join(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_value_wins_and_errors_follow_declaration_order() {
        let query = Query::from_query_string(Some("page=2&page=3&flag=yes&tag=a&tag=b"))
            .validate(&[Param::PAGE, Param::bool("flag"), Param::str_list("tag")])
            .unwrap();
        assert_eq!(query.int("page"), Some(3));
        assert_eq!(query.bool("flag"), Some(true));
        assert_eq!(query.list("tag").unwrap(), ["a", "b"]);

        let error = Query::from_query_string(Some("count=0&page=x&flag=maybe"))
            .validate(&[
                Param::PAGE,
                Param::COUNT,
                Param::bool("flag"),
                Param::required_str("token"),
            ])
            .unwrap_err();
        let types: Vec<_> = error
            .data
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["error_type"].clone())
            .collect();
        assert_eq!(
            types,
            [
                "int_parsing",
                "greater_than_equal",
                "bool_parsing",
                "missing"
            ]
        );
    }

    #[test]
    fn lax_integers_and_raw_int() {
        let query = Query::from_query_string(Some("page=1.0&count=%201"))
            .validate(PAGINATION)
            .unwrap();
        assert_eq!((query.int("page"), query.int("count")), (Some(1), Some(1)));
        assert_eq!(query.raw_int("page"), None);
        assert_eq!(query.raw_int("count"), Some(1));
    }
}
