//! 非网关工具的参数校验，错误文案与 Python 版的输入模型一致（`MoviePilotTool.parse_arguments`）。

use serde_json::{Map, Value};

/// 字段的取值要求。
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// 字符串，长度在范围内
    Text(usize, usize),
    /// 固定取值之一
    Choice(&'static [&'static str]),
    /// 对象
    Object,
}

/// 一个字段。
#[derive(Debug, Clone, Copy)]
pub struct Field {
    /// 字段名
    pub name: &'static str,
    /// 取值要求
    pub kind: Kind,
    /// 是否必填
    pub required: bool,
    /// 是否允许 `null`
    pub nullable: bool,
}

impl Field {
    /// 必填字段。
    #[must_use]
    pub const fn required(name: &'static str, kind: Kind) -> Self {
        Self {
            name,
            kind,
            required: true,
            nullable: false,
        }
    }

    /// 可选字段，可以为 `null`。
    #[must_use]
    pub const fn optional(name: &'static str, kind: Kind) -> Self {
        Self {
            name,
            kind,
            required: false,
            nullable: true,
        }
    }

    /// 有默认值的字段，不能为 `null`。
    #[must_use]
    pub const fn defaulted(name: &'static str, kind: Kind) -> Self {
        Self {
            name,
            kind,
            required: false,
            nullable: false,
        }
    }
}

/// 任意长度的字符串。
pub const TEXT: Kind = Kind::Text(0, usize::MAX);

fn problem(kind: Kind, value: &Value) -> Option<String> {
    match (kind, value) {
        (Kind::Text(min, max), Value::String(text)) => {
            let count = text.chars().count();
            let plural = |limit: usize| if limit == 1 { "" } else { "s" };
            if count < min {
                Some(format!(
                    "String should have at least {min} character{}",
                    plural(min)
                ))
            } else if count > max {
                Some(format!(
                    "String should have at most {max} character{}",
                    plural(max)
                ))
            } else {
                None
            }
        }
        (Kind::Text(..), _) => Some("Input should be a valid string".to_owned()),
        (Kind::Choice(options), value) => {
            if value.as_str().is_some_and(|text| options.contains(&text)) {
                return None;
            }
            let quoted: Vec<String> = options.iter().map(|option| format!("'{option}'")).collect();
            let (last, head) = quoted.split_last()?;
            Some(format!("Input should be {} or {last}", head.join(", ")))
        }
        (Kind::Object, Value::Object(_)) => None,
        (Kind::Object, _) => Some("Input should be a valid dictionary".to_owned()),
    }
}

/// 校验参数，返回全部问题；`strict` 时拒绝未声明的字段。
#[must_use]
pub fn problems(fields: &[Field], strict: bool, arguments: &Map<String, Value>) -> Vec<String> {
    let mut found = Vec::new();
    for field in fields {
        let detail = match arguments.get(field.name) {
            None if field.required => Some("Field required".to_owned()),
            None => None,
            Some(Value::Null) if field.nullable => None,
            Some(value) => problem(field.kind, value),
        };
        if let Some(detail) = detail {
            found.push(format!("{}: {detail}", field.name));
        }
    }
    if strict {
        for key in arguments.keys() {
            if !fields.iter().any(|field| field.name == key) {
                found.push(format!("{key}: Extra inputs are not permitted"));
            }
        }
    }
    found
}
