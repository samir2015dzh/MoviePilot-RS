//! 配置表单，与原插件同形；下载器只列 qBittorrent。

use mp_plugin::Form;
use serde_json::{Map, Value, json};

use crate::config::{DEFAULT_CRON, DEFAULT_TRACKER_MAPPINGS, INTERVAL_CRON, UNIT_HOURS};

fn component(name: &str, props: &Value) -> Value {
    json!({"component": name, "props": props})
}

fn row(columns: &[Value]) -> Value {
    json!({"component": "VRow", "content": columns})
}

/// 一列；`md` 为空时占满整行。
fn col(cols: u8, md: Option<u8>, content: &Value) -> Value {
    let mut props = Map::from_iter([("cols".to_owned(), json!(cols))]);
    if let Some(md) = md {
        props.insert("md".to_owned(), json!(md));
    }
    json!({"component": "VCol", "props": props, "content": [content]})
}

fn checkbox(model: &str, label: &str) -> Value {
    component("VCheckboxBtn", &json!({"model": model, "label": label}))
}

fn text_field(model: &str, label: &str, placeholder: &str) -> Value {
    component(
        "VTextField",
        &json!({"model": model, "label": label, "placeholder": placeholder}),
    )
}

fn alert(text: &str) -> Value {
    let alert = component(
        "VAlert",
        &json!({"type": "info", "variant": "tonal", "text": text}),
    );
    row(&[col(12, None, &alert)])
}

fn options(names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|name| json!({"title": name, "value": name}))
        .collect()
}

fn select(model: &str, label: &str, names: &[&str]) -> Value {
    component(
        "VSelect",
        &json!({"model": model, "label": label, "items": options(names)}),
    )
}

fn category(model: &str, kind: &str, default: &str) -> Value {
    let field = component(
        "VTextField",
        &json!({
            "model": model,
            "label": format!("{kind}分类名称(默认: {default})"),
            "placeholder": default,
            "hint": format!("请填写下载器里已创建的{kind}分类名称"),
        }),
    );
    row(&[col(12, None, &field)])
}

/// 生成表单；`downloaders` 是可选的下载器名称。
#[must_use]
pub fn form(downloaders: &[String]) -> Form {
    let names: Vec<&str> = downloaders.iter().map(String::as_str).collect();
    let switch = component("VSwitch", &json!({"model": "enabled", "label": "启用插件"}));
    let prefix_hint = "留空表示不使用前缀，自动识别历史标签并更新";
    let downloader = component(
        "VSelect",
        &json!({
            "multiple": true,
            "chips": true,
            "clearable": true,
            "model": "downloaders",
            "label": "下载器",
            "items": options(&names),
        }),
    );
    let mappings = component(
        "VTextarea",
        &json!({
            "model": "tracker_mappings_str",
            "label": "Tracker域名映射规则",
            "rows": 8,
            "placeholder": "每行一个映射，格式：tracker域名 -> 映射域名\n例如：chdbits.xyz -> ptchdbits.co",
            "hint": "支持的分隔符：->, →, :, ：，空格",
        }),
    );
    let rows = vec![
        row(&[
            col(12, Some(3), &switch),
            col(12, Some(3), &checkbox("enabled_tag", "自动站点标签")),
            col(12, Some(3), &checkbox("enabled_media_tag", "自动剧名标签")),
            col(12, Some(3), &checkbox("enabled_category", "自动设置分类")),
        ]),
        row(&[
            col(
                12,
                Some(6),
                &checkbox("onlyonce", "补全下载历史的标签与分类(一次性任务)"),
            ),
            col(
                12,
                Some(3),
                &checkbox("enabled_del_tags", "自动删除未使用标签"),
            ),
            col(
                12,
                Some(3),
                &checkbox("enabled_media_recognize", "无历史种子识别剧名"),
            ),
        ]),
        alert(
            "无历史种子识别剧名：对下载历史中查不到的种子(辅种/外部添加)，从种子资源名识别媒体标题并打剧名标签。\
             首次会对未识别的资源名调用TMDB识别并持久缓存结果，之后不再重复识别。",
        ),
        row(&[
            col(
                12,
                Some(6),
                &text_field("site_prefix", "站点标签前缀", prefix_hint),
            ),
            col(
                12,
                Some(6),
                &text_field("media_prefix", "剧名标签前缀", prefix_hint),
            ),
        ]),
        row(&[col(12, None, &downloader)]),
        row(&[
            col(
                12,
                Some(3),
                &select("interval", "定时任务", &["禁用", "计划任务", "固定间隔"]),
            ),
            col(
                12,
                Some(3),
                &text_field("interval_cron", "计划任务设置", DEFAULT_CRON),
            ),
            col(
                6,
                Some(3),
                &text_field("interval_time", "固定间隔设置, 间隔每", "6"),
            ),
            col(
                6,
                Some(3),
                &select("interval_unit", "单位", &["小时", "分钟"]),
            ),
        ]),
        alert(
            "定时任务：支持两种定时方式，主要针对辅种刷流等种子补全站点信息。如没有对应的需求建议切换为禁用。",
        ),
        category("category_movie", "电影", "电影"),
        category("category_tv", "电视", "电视"),
        category("category_anime", "动漫", "动漫"),
        alert("以下为tracker映射规则，您可以根据需要修改或添加新的规则。"),
        row(&[col(12, None, &mappings)]),
    ];
    Form {
        conf: vec![json!({"component": "VForm", "content": rows})],
        model: defaults(),
    }
}

/// 还没有保存过配置时表单里的取值。
fn defaults() -> Map<String, Value> {
    let Value::Object(model) = json!({
        "enabled": false,
        "onlyonce": false,
        "enabled_tag": true,
        "enabled_media_tag": false,
        "enabled_media_recognize": false,
        "enabled_category": false,
        "enabled_del_tags": false,
        "category_movie": "电影",
        "category_tv": "电视",
        "category_anime": "动漫",
        "interval": INTERVAL_CRON,
        "interval_cron": DEFAULT_CRON,
        "interval_time": "6",
        "interval_unit": UNIT_HOURS,
        "tracker_mappings_str": DEFAULT_TRACKER_MAPPINGS,
        "site_prefix": "",
        "media_prefix": "",
    }) else {
        unreachable!("默认值是对象")
    };
    model
}
