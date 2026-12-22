//! 资料服务响应的逐项校验（Python `app/schemas/knowledge.py`）。

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// 按模型字段顺序收集校验过的值；任一字段不符合时整个响应无效。
struct Checker<'a> {
    source: &'a Map<String, Value>,
    out: Map<String, Value>,
}

fn chars(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| text.chars().count() <= max)
}

fn hex32(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() == 32
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn integer(value: &Value, min: i64, max: i64) -> bool {
    value
        .as_i64()
        .is_some_and(|number| (min..=max).contains(&number))
}

fn one_of(value: &Value, options: &[&str]) -> bool {
    value.as_str().is_some_and(|text| options.contains(&text))
}

fn center_reference(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|text| text.strip_prefix("ke_"))
        .is_some_and(|id| {
            id.len() == 43
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
}

fn section(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() <= 32
            && text.strip_prefix("chunk:").is_some_and(|number| {
                !number.starts_with('0')
                    && !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

/// 规范成 pydantic 的输出写法：`T` 分隔、UTC 写作 `Z`、小数秒补足六位。
fn timestamp(text: &str) -> Option<String> {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(\d{4})-(\d{2})-(\d{2})",
            r"[Tt _](\d{2}):(\d{2})(?::(\d{2})(?:[.,](\d{1,6})\d*)?)?([Zz]|[+-]\d{2}:?\d{2})?$",
        ))
        .expect("固定的正则")
    });
    let found = PATTERN
        .captures(text)
        .filter(|_| !text.starts_with("0000"))?;
    let part = |index: usize| found.get(index).map_or("0", |part| part.as_str());
    let number = |index: usize| part(index).parse::<i8>().ok();
    jiff::civil::Date::new(part(1).parse().ok()?, number(2)?, number(3)?).ok()?;
    let time = jiff::civil::Time::new(number(4)?, number(5)?, number(6)?, 0).ok()?;
    let fraction = found
        .get(7)
        .map(|digits| format!(".{:0<6}", digits.as_str()))
        .filter(|digits| digits != ".000000")
        .unwrap_or_default();
    let offset = match found.get(8).map(|offset| offset.as_str().replace(':', "")) {
        None => String::new(),
        Some(offset) if offset.len() == 1 || offset[1..] == *"0000" => "Z".to_owned(),
        Some(offset) => {
            if offset[1..3].parse::<u8>().ok()? > 23 || offset[3..].parse::<u8>().ok()? > 59 {
                return None;
            }
            format!("{}:{}", &offset[..3], &offset[3..])
        }
    };
    Some(format!(
        "{}-{}-{}T{:02}:{:02}:{:02}{fraction}{offset}",
        part(1),
        part(2),
        part(3),
        time.hour(),
        time.minute(),
        time.second()
    ))
}

impl<'a> Checker<'a> {
    fn new(value: &'a Value) -> Option<Self> {
        Some(Self {
            source: value.as_object()?,
            out: Map::new(),
        })
    }

    fn put(&mut self, key: &str, value: Value) {
        self.out.insert(key.to_owned(), value);
    }

    fn required(&mut self, key: &str, check: impl Fn(&Value) -> bool) -> Option<&mut Self> {
        let value = self.source.get(key).filter(|value| check(value))?.clone();
        self.put(key, value);
        Some(self)
    }

    fn nullable(&mut self, key: &str, check: impl Fn(&Value) -> bool) -> Option<&mut Self> {
        self.required(key, |value| value.is_null() || check(value))
    }

    fn time(&mut self, key: &str) -> Option<&mut Self> {
        let value = match self.source.get(key)? {
            Value::Null => Value::Null,
            value => timestamp(value.as_str()?)?.into(),
        };
        self.put(key, value);
        Some(self)
    }
}

fn versions(value: &Value) -> Option<Value> {
    let mut item = Checker::new(value)?;
    item.required("scope", |value| one_of(value, &["unknown", "all", "range"]))?
        .nullable("min", |value| chars(value, 32))?
        .nullable("max", |value| chars(value, 32))?;
    Some(Value::Object(item.out))
}

fn evidence(value: &Value) -> Option<Value> {
    let mut item = Checker::new(value)?;
    item.required("document_id", hex32)?
        .required("revision", |value| integer(value, 1, i64::MAX))?
        .required("title", |value| chars(value, 512))?
        .required("excerpt", |value| chars(value, 4000))?
        .required("source_label", |value| chars(value, 512))?
        .required("collection_label", |value| chars(value, 512))?
        .nullable("source_url", |value| chars(value, 2048))?
        .nullable("source_commit", |value| chars(value, 128))?
        .required("domain", |value| one_of(value, &["mp", "pt"]))?
        .required("product", |value| chars(value, 64))?
        .nullable("site_id", |value| chars(value, 64))?;
    let site_name = item.source.get("site_name").unwrap_or(&Value::Null);
    if !site_name.is_null() && !chars(site_name, 120) {
        return None;
    }
    item.put("site_name", site_name.clone());
    let versions = versions(item.source.get("applicable_versions")?)?;
    item.put("applicable_versions", versions);
    item.time("fetched_at")?
        .time("valid_until")?
        .required("freshness", |value| {
            one_of(value, &["valid", "dated", "unknown"])
        })?
        .nullable("stale", Value::is_boolean)?
        .required("kind", |value| chars(value, 64))?
        .required("section", section)?
        .required("evidence_id", center_reference)?;
    Some(Value::Object(item.out))
}

fn length(item: &Value) -> usize {
    item["excerpt"]
        .as_str()
        .map_or(0, |text| text.chars().count())
}

/// 校验响应并核对它回答的就是这次请求；不符合协议时为 `None`。
pub(crate) fn validate(body: &Value, request: &Value) -> Option<Map<String, Value>> {
    let mut reply = Checker::new(body)?;
    reply
        .required("protocol_version", |value| value == 1 || value == true)?
        .required("request_id", hex32)?
        .nullable("corpus_revision", |value| integer(value, 0, i64::MAX))?
        .required("status", |value| {
            one_of(
                value,
                &["matched", "no_match", "not_applicable", "conflicting"],
            )
        })?;
    let items: Vec<Value> = reply
        .source
        .get("evidence")?
        .as_array()
        .filter(|items| items.len() <= 5)?
        .iter()
        .map(evidence)
        .collect::<Option<_>>()?;
    let matched = one_of(&reply.out["status"], &["matched", "conflicting"]);
    if items.iter().map(length).sum::<usize>() > 6000 || items.is_empty() == matched {
        return None;
    }
    let answers = match request.get("evidence_id") {
        Some(id) => items.len() <= 1 && items.iter().all(|item| item["evidence_id"] == *id),
        None => {
            items.len() <= 3
                && items.iter().all(|item| {
                    length(item) <= 1600
                        && (item["product"] == "" || item["product"] == request["product"])
                        && (request["domain"].is_null() || item["domain"] == request["domain"])
                })
        }
    };
    if !answers {
        return None;
    }
    reply.put("evidence", items.into());
    reply
        .required("notices", |value| {
            value
                .as_array()
                .is_some_and(|items| items.len() <= 32 && items.iter().all(|item| chars(item, 180)))
        })?
        .required("retention", |value| value == "ephemeral")?
        .required("content_trust", |value| value == "reference_only")?
        .required("reference_seconds", |value| integer(value, 1, 600))?;
    Some(reply.out)
}
