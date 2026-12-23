//! 通知模板渲染（Python `app/application/messaging/message.py` 的 `TemplateHelper` 与 `MessageTemplateHelper`）。
//!
//! 模板来自系统配置 `NotificationTemplates`：键为模板类型，值是一段字典字面量，每个字符串字段各自是一个 Jinja 模板。
//! 模板可由用户改写，按不可信输入处理：字面量只接受常量；Jinja 在沙箱环境中渲染（没有文件与导入，指令、递归、长度都有
//! 上限）；渲染结果只能写入内容字段。任何一步失败都保持原消息。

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

/// `TemplateHelper().render(template, ...)`：解析字典字面量并逐字段渲染。
///
/// # Errors
///
/// 模板不是字典字面量、为空，或某个字段渲染失败。
pub fn render_template(
    template: &str,
    context: &RenderContext,
    env: &RenderEnv,
) -> Result<Map<String, Value>, String> {
    let parsed = match literal::parse(template) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            tracing::error!("模板解析失败: 无效的Python字面量格式: 解析结果必须是一个字典");
            Map::new()
        }
        Err(error) => {
            tracing::error!("模板解析失败: 无效的Python字面量格式: {error}");
            Map::new()
        }
    };
    if parsed.is_empty() {
        return Err("模板处理失败: 模板解析失败".into());
    }
    let values = template_values(context, env).template_value();
    parsed
        .into_iter()
        .map(|(key, value)| {
            let rendered = match value {
                Value::String(text) => jinja::render_sandboxed(&text, values.clone())
                    .map(Value::String)
                    .map_err(|error| format!("模板处理失败: {error}"))?,
                other => other,
            };
            Ok((key, restore_chars(rendered)))
        })
        .collect()
}

/// `_get_template`：当前配置中该模板类型的模板；未配置或为空字典时为 `None`。
#[must_use]
pub fn template_for<'a>(templates: &'a Value, ctype: &str) -> Option<&'a str> {
    let template = templates.get(ctype)?.as_str()?;
    (!matches!(py::strip(template), "" | "{}" | "{ }")).then_some(template)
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
    let Some(template) = template_for(templates, &ctype) else {
        return;
    };
    match render_template(template, context, env) {
        Ok(rendered) => apply(message, rendered),
        Err(error) => {
            tracing::warn!("通知模板 {ctype} 渲染失败，消息保持原样：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::strip_tags;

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
