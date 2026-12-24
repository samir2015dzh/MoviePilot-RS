//! 通知模板渲染（Python `app/application/messaging/message.py` 的 `TemplateHelper` 与 `MessageTemplateHelper`）。
//!
//! 模板来自系统配置 `NotificationTemplates`，键为模板类型，值有两种写法，见 [`Template`]。每个字符串字段各自是一个 Jinja 模板。
//! 模板可由用户改写，按不可信输入处理：字面量只接受常量；Jinja 在沙箱环境中渲染（没有文件与导入，指令、递归、长度都有
//! 上限）；渲染结果只能写入内容字段。任何一步失败都保持原消息。

use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_media::text::{py_str, truthy};
use mp_meta::MetaInfo;
use mp_naming::context::build_context;
use mp_naming::jinja;
use mp_notify::py;
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

use crate::literal;
use crate::message::{Message, valid_buttons};

/// 渲染所需的业务对象（`post_message` 的 `meta`、`mediainfo`、`torrentinfo`、`transferinfo` 与其余关键字参数）。
#[derive(Debug, Clone, Default)]
pub struct RenderContext {
    /// 元数据。
    pub meta: Option<MetaInfo>,
    /// 媒体信息。
    pub media: Option<MediaInfo>,
    /// 种子信息（`TorrentInfo.to_dict()`）。
    pub torrent: Option<Map<String, Value>>,
    /// 整理结果（`TransferInfo` 的字段）。
    pub transfer: Option<Map<String, Value>>,
    /// 当前季的全部集详情。
    pub episodes: Option<Vec<Value>>,
    /// 其余变量，覆盖业务对象给出的同名变量。
    pub extra: Map<String, Value>,
}

/// 渲染环境：时刻、时区与主机名。
#[derive(Debug, Clone)]
pub struct RenderEnv {
    /// 当前时刻。
    pub now: Timestamp,
    /// 时区。
    pub tz: TimeZone,
    /// `instance_name`。
    pub hostname: String,
}

/// 海报地址（`MediaInfo.get_poster_image()`），没有时为 `None`。
fn poster_image(media: &MediaInfo) -> Option<String> {
    media
        .get("poster_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| path.replace("original", "w500"))
}

/// 去掉 `<...>` 标签（正则 `<[^>]+>`，执行两次）。
fn strip_tags(text: &str) -> String {
    fn once(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find('<') {
            let inner = &rest[start + 1..];
            match inner.find('>') {
                // `<>` 不是标签：至少要有一个字符。
                Some(0) => {
                    out.push_str(&rest[..=start]);
                    rest = inner;
                }
                Some(end) => {
                    out.push_str(&rest[..start]);
                    rest = &inner[end + 1..];
                }
                None => break,
            }
        }
        out.push_str(rest);
        out
    }
    once(&once(text))
}

/// 种子信息变量（`_add_torrent_info`）；返回清理过说明的种子对象。
fn add_torrent(out: &mut Map<String, Value>, torrent: &Map<String, Value>) -> Map<String, Value> {
    let mut torrent = torrent.clone();
    if let Some(Value::String(text)) = torrent.get("description").filter(|v| truthy(Some(v))) {
        let cleaned = strip_tags(text);
        torrent.insert("description".into(), Value::String(cleaned));
    }
    let get = |name: &str| torrent.get(name).cloned().unwrap_or(Value::Null);
    let size = match torrent.get("size").filter(|size| truthy(Some(size))) {
        None => json!(0),
        Some(size) => {
            let text = py_str(size);
            let digits = text.replace('.', "");
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                Value::String(py::format_compact_size(size))
            } else {
                Value::String(text)
            }
        }
    };
    let labels: Vec<String> = torrent
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(py_str)
        .collect();
    let hit_and_run = if truthy(torrent.get("hit_and_run")) {
        "是"
    } else {
        "否"
    };
    let entries = [
        ("torrent_title", get("title")),
        ("pubdate", get("pubdate")),
        ("freedate", get("freedate_diff")),
        ("seeders", get("seeders")),
        ("volume_factor", get("volume_factor")),
        ("hit_and_run", json!(hit_and_run)),
        ("labels", Value::String(labels.join(" "))),
        ("description", get("description")),
        ("site_name", get("site_name")),
        ("size", size),
    ];
    for (name, value) in entries {
        out.insert(name.into(), value);
    }
    torrent
}

/// 整理结果变量（`_add_transfer_info`）。
fn add_transfer(out: &mut Map<String, Value>, transfer: &Map<String, Value>) {
    let get = |name: &str| transfer.get(name).cloned().unwrap_or(Value::Null);
    let total = Some(get("total_size"))
        .filter(|size| truthy(Some(size)))
        .unwrap_or(json!(0));
    out.insert("transfer_type".into(), get("transfer_type"));
    out.insert("file_count".into(), get("file_count"));
    out.insert(
        "total_size".into(),
        Value::String(py::format_compact_size(&total)),
    );
    out.insert("err_msg".into(), get("message"));
}

/// `TemplateContextBuilder.build` 的变量与原始对象。
fn template_values(context: &RenderContext, env: &RenderEnv) -> mp_naming::NamingContext {
    let mut values = Map::new();
    let mut raw = Map::new();
    if let Some(transfer) = context.transfer.as_ref() {
        add_transfer(&mut values, transfer);
        raw.insert("__transferinfo__".into(), json!(transfer));
    }
    if let Some(torrent) = context.torrent.as_ref() {
        let cleaned = add_torrent(&mut values, torrent);
        raw.insert("__torrentinfo__".into(), Value::Object(cleaned));
    }
    let now = env.now.to_zoned_datetime(env.tz.clone());
    values.insert(
        "current_time".into(),
        Value::String(now.strftime("%Y-%m-%d %H:%M:%S").to_string()),
    );
    for (name, value) in &context.extra {
        values.insert(name.clone(), value.clone());
    }
    let mut built = build_context(
        context.meta.as_ref(),
        context.media.as_ref(),
        None,
        context.episodes.as_deref(),
        &values,
        &env.hostname,
    );
    built.values.append(&mut raw);
    built
}

/// `restore_chars`：把字面的 `\n`、`\r`、`\t`、`\b`、`\f` 还原为控制字符。
fn restore_chars(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(
            text.replace("\\n", "\n")
                .replace("\\r", "\r")
                .replace("\\t", "\t")
                .replace("\\b", "\u{8}")
                .replace("\\f", "\u{c}"),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(restore_chars).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, restore_chars(value)))
                .collect(),
        ),
        other => other,
    }
}

/// 官方版 v3.3.9 的默认模板（`app/application/messaging/template/defaults.py`，不含只用于预览的 `pluginMessage`）。
static DEFAULTS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("default_templates.json")).unwrap_or_default()
});

/// 官方版模板对象接受的字段。
const FIELDS: [&str; 3] = ["title", "text", "rich_message"];

/// 一个模板类型的全部字段。
///
/// - 官方版 v3.3 起存对象 `{title, text, rich_message}`：省略的字段用默认模板，空串表示清空，没改过的类型是 `{}`；
/// - 更早的版本存一段字典字面量，字段以字面量为准，没有默认值，渲染结果里的字面 `\n` 等再还原一次。
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    fields: Map<String, Value>,
    literal: bool,
}

impl Template {
    /// 解析一段字典字面量。
    ///
    /// # Errors
    ///
    /// 不是字典字面量，或为空字典；说明不含模板内容。
    pub fn parse(source: &str) -> Result<Self, String> {
        let error = match literal::parse(source) {
            Ok(Value::Object(fields)) if !fields.is_empty() => {
                return Ok(Self {
                    fields,
                    literal: true,
                });
            }
            Ok(Value::Object(_)) => "解析结果是空字典".to_owned(),
            Ok(_) => "解析结果必须是一个字典".to_owned(),
            Err(error) => error,
        };
        Err(format!("无效的Python字面量格式: {error}"))
    }

    /// 官方版的模板对象，补上省略的默认字段。
    ///
    /// 官方的 `rich_message` 是 Telegram 专用 HTML，Rust 版不支持富文本，照抄会把标签发给用户；官方版保存时要求标题或
    /// 正文至少有一个，所以这里不取它，按标题和正文发送。
    fn object(ctype: &str, custom: &Map<String, Value>) -> Self {
        let mut fields = default_fields(ctype);
        for (name, value) in custom {
            if name != "rich_message" && value.is_string() {
                fields.insert(name.clone(), value.clone());
            }
        }
        Self {
            fields,
            literal: false,
        }
    }

    /// 各字段的模板源码。
    #[must_use]
    pub const fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }
}

fn default_fields(ctype: &str) -> Map<String, Value> {
    DEFAULTS
        .get(ctype)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `_get_template`：当前配置中该模板类型的模板，没有可用的模板时为 `None`。
///
/// 没有保存过，或配置是官方版的对象写法而缺这个类型时，用默认模板；配置是旧的字面量写法时，缺少或为空表示不套模板。
///
/// # Errors
///
/// 字面量解析失败；说明不含模板内容。
pub fn template_for(templates: &Value, ctype: &str) -> Result<Option<Template>, String> {
    let custom = match templates {
        Value::Null => None,
        Value::Object(all) => match all.get(ctype) {
            Some(Value::String(source)) if matches!(py::strip(source), "" | "{}" | "{ }") => {
                return Ok(None);
            }
            Some(Value::String(source)) => return Template::parse(source).map(Some),
            Some(Value::Object(custom)) => Some(custom),
            Some(_) => return Ok(None),
            None if all.values().any(Value::is_string) => return Ok(None),
            None => None,
        },
        _ => return Ok(None),
    };
    let template = Template::object(ctype, custom.unwrap_or(&Map::new()));
    Ok((!template.fields.is_empty()).then_some(template))
}

/// 设置页面用的写法：每个类型一段字典字面量，默认字段也写出来，供用户直接修改。
#[must_use]
pub fn editable(templates: &Value) -> Value {
    let Some(saved) = templates.as_object() else {
        return templates.clone();
    };
    let source = |ctype: &str, custom: &Map<String, Value>| {
        let mut fields = default_fields(ctype);
        fields.extend(custom.clone());
        let lines: Vec<String> = fields
            .iter()
            .map(|(name, value)| format!("    {}: {}", py::repr_str(name), py::py_repr(value)))
            .collect();
        Value::String(if lines.is_empty() {
            "{}".to_owned()
        } else {
            format!("{{\n{}\n}}", lines.join(",\n"))
        })
    };
    let out = saved.iter().map(|(ctype, value)| {
        let value = match value {
            Value::Object(custom) => source(ctype, custom),
            other => other.clone(),
        };
        (ctype.clone(), value)
    });
    Value::Object(out.collect())
}

/// 保存用的写法：字面量转成官方版的对象，与默认相同的字段省略，去掉的默认字段记为空串，回退到官方版后照样生效。
///
/// 官方版不接受的内容（解析不了、有别的字段、标题和正文都为空）保持字面量原样。
#[must_use]
pub fn storable(templates: Value) -> Value {
    let Value::Object(all) = templates else {
        return templates;
    };
    let convert = |ctype: &str, source: &str| -> Option<Map<String, Value>> {
        if matches!(py::strip(source), "" | "{}" | "{ }") {
            return Some(Map::new());
        }
        let mut fields = Template::parse(source).ok()?.fields;
        if !fields
            .iter()
            .all(|(name, value)| FIELDS.contains(&name.as_str()) && value.is_string())
        {
            return None;
        }
        let blank = |name: &str| {
            let text = fields.get(name).and_then(Value::as_str).unwrap_or_default();
            py::strip(text).is_empty()
        };
        if blank("title") && blank("text") {
            return None;
        }
        for (name, default) in default_fields(ctype) {
            if fields.get(&name) == Some(&default) {
                fields.shift_remove(&name);
            } else {
                fields.entry(name).or_insert_with(|| json!(""));
            }
        }
        Some(fields)
    };
    let out = all.into_iter().map(|(ctype, value)| {
        let converted = value.as_str().and_then(|source| convert(&ctype, source));
        let value = converted.map_or(value, Value::Object);
        (ctype, value)
    });
    Value::Object(out.collect())
}

/// `TemplateHelper().render(template, ...)`：逐字段渲染。
///
/// # Errors
///
/// 某个字段渲染失败。
pub fn render_template(
    template: &Template,
    context: &RenderContext,
    env: &RenderEnv,
) -> Result<Map<String, Value>, String> {
    let values = template_values(context, env).template_value();
    template
        .fields
        .iter()
        .map(|(key, value)| {
            let rendered = match value {
                Value::String(text) => jinja::render_sandboxed(text, values.clone())
                    .map(Value::String)
                    .map_err(|error| format!("模板处理失败: {error}"))?,
                other => other.clone(),
            };
            let rendered = if template.literal {
                restore_chars(rendered)
            } else {
                rendered
            };
            Ok((key.clone(), rendered))
        })
        .collect()
}

/// 把渲染结果写回消息。
///
/// 只接受内容字段：模板由用户配置，不得改变接收人、渠道与路由，也不得指定要读取的本地文件。
fn apply(message: &mut Message, rendered: Map<String, Value>) {
    for (key, value) in rendered {
        let field = match key.as_str() {
            "title" => &mut message.title,
            "text" => &mut message.text,
            "image" => &mut message.image,
            "poster" => &mut message.poster,
            "link" => &mut message.link,
            "voice_caption" => &mut message.voice_caption,
            "parse_mode" => &mut message.parse_mode,
            "rich_message" => &mut message.rich_message,
            "date" => &mut message.date,
            "disable_web_page_preview" => {
                message.disable_web_page_preview = value.as_bool();
                continue;
            }
            "buttons" => {
                message.buttons = Some(value).filter(valid_buttons);
                continue;
            }
            other => {
                if message.model_dump().contains_key(other) {
                    tracing::warn!("通知模板不能设置 {other}，已忽略");
                }
                continue;
            }
        };
        *field = match value {
            Value::Null => None,
            other => Some(py_str(&other)),
        };
    }
}

/// `MessageTemplateHelper.render`：补充海报；标题与正文都为空时按模板类型渲染。
///
/// `templates` 为系统配置 `NotificationTemplates` 的当前值。
pub fn render_message(
    message: &mut Message,
    templates: &Value,
    context: &RenderContext,
    env: &RenderEnv,
) {
    let present = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    if !present(&message.poster)
        && let Some(media) = &context.media
    {
        message.poster = poster_image(media);
    }
    if present(&message.title) || present(&message.text) {
        return;
    }
    let Some(ctype) = message.ctype.clone().filter(|ctype| !ctype.is_empty()) else {
        return;
    };
    tracing::info!("将使用模板渲染消息内容");
    let template = match template_for(templates, &ctype) {
        Ok(Some(template)) => template,
        Ok(None) => return,
        Err(error) => {
            tracing::error!("通知模板 {ctype} 解析失败，消息保持原样：{error}");
            return;
        }
    };
    let rendered = render_template(&template, context, env).or_else(|error| {
        // 官方版的写法：自定义内容不可用时改用默认模板。
        let default = Template::object(&ctype, &Map::new());
        if template.literal || default.fields.is_empty() || default == template {
            return Err(error);
        }
        tracing::warn!("通知模板 {ctype} 渲染失败，改用默认模板：{error}");
        render_template(&default, context, env)
    });
    match rendered {
        Ok(rendered) => apply(message, rendered),
        Err(error) => {
            tracing::warn!("通知模板 {ctype} 渲染失败，消息保持原样：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{editable, storable, strip_tags, template_for};

    fn field(templates: &Value, ctype: &str, name: &str) -> Option<String> {
        let template = template_for(templates, ctype).unwrap()?;
        Some(template.fields().get(name)?.as_str()?.to_owned())
    }

    #[test]
    fn official_objects_inherit_defaults() {
        let default = field(&Value::Null, "downloadAdded", "title").unwrap();
        assert!(default.contains("开始下载"));
        let saved = json!({"downloadAdded": {}, "organizeSuccess": {"text": "", "rich_message": "<b>x</b>"}});
        assert_eq!(field(&saved, "downloadAdded", "title"), Some(default));
        assert_eq!(field(&saved, "organizeSuccess", "text").unwrap(), "");
        assert_eq!(field(&saved, "organizeSuccess", "rich_message"), None);
        assert!(
            field(&saved, "organizeSuccess", "title")
                .unwrap()
                .contains("已入库")
        );
        assert!(
            field(&saved, "subscribeAdded", "title")
                .unwrap()
                .contains("已添加订阅")
        );
        assert_eq!(template_for(&saved, "pluginMessage"), Ok(None));
        // 旧的字面量写法没有默认值。
        assert_eq!(
            template_for(&json!({"downloadAdded": "{}"}), "downloadAdded"),
            Ok(None)
        );
        assert_eq!(
            template_for(
                &json!({"downloadAdded": "{'title': 'x'}"}),
                "organizeSuccess"
            ),
            Ok(None)
        );
    }

    #[test]
    fn page_edits_round_trip() {
        let saved = json!({
            "organizeSuccess": {}, "downloadAdded": {"title": "it's \"{{ title }}\"\n"},
            "subscribeAdded": {}, "subscribeComplete": {"text": ""}, "pluginMessage:Demo": {"text": "x"},
        });
        let page = editable(&saved);
        assert!(page.as_object().unwrap().values().all(Value::is_string));
        assert!(page["organizeSuccess"].as_str().unwrap().contains("已入库"));
        assert_eq!(storable(page), saved);
        // 删掉的默认字段记为空串；清空整段恢复默认。
        assert_eq!(
            storable(json!({"downloadAdded": "{'title': 'x'}", "organizeSuccess": "{}"})),
            json!({"downloadAdded": {"title": "x", "text": ""}, "organizeSuccess": {}})
        );
        // 官方版不接受的内容原样保留。
        let kept = json!({"downloadAdded": "{'title': 'x', 'link': 'y'}", "organizeSuccess": "{'title': ''}", "subscribeAdded": "{{"});
        assert_eq!(storable(kept.clone()), kept);
        assert_eq!(storable(json!(null)), json!(null));
    }

    #[test]
    fn tags() {
        assert_eq!(strip_tags("a<b>c</b>d"), "acd");
        assert_eq!(strip_tags("<<b>i>x"), "i>x");
        assert_eq!(strip_tags("a <> b <c> d"), "a <> b  d");
        assert_eq!(strip_tags("a<><b>"), "a<>");
        assert_eq!(strip_tags("a < b"), "a < b");
        assert_eq!(strip_tags("<>"), "<>");
    }
}
