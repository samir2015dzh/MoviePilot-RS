//! 配置表单，与原插件同形；下载器只列 qBittorrent。

use mp_plugin::Form;
use serde_json::{Map, Value, json};

use crate::config::{
    DEFAULT_DOWNLOADER, DEFAULT_FIELDS, DEFAULT_NOT_ALL_TAG, DEFAULT_TAG_PREFIX, STRATEGY_DELAYED,
    STRATEGY_EARLY,
};
use crate::fields::Field;

const HELP_URL: &str =
    "https://github.com/hotlcc/MoviePilot-Plugins-Third/tree/main/plugins.v2/downloaderhelper";
const STRATEGIES: [(&str, &str, &str); 2] = [
    (
        STRATEGY_EARLY,
        "提前删种",
        "当监听到源文件删除事件时立即删除种子，但不删除数据文件",
    ),
    (
        STRATEGY_DELAYED,
        "延迟删种",
        "当监听到源文件删除事件时会判断种子数据文件是否存在，只有数据文件不存在时才会删种，比如剧集这种多文件种子，只有当最后一集源文件被删除时才会删种",
    ),
];
const REFRESH_HINT: &str =
    "组件刷新时间间隔，单位为秒，缺省时不刷新。请合理配置，间隔太短可能会导致下载器假死。";

const TRACKER_DIALOG: &str = "_config_tracker_mappings_dialog_closed";
const ACTIVE_DIALOG: &str = "_config_dashboard_active_torrent_dialog_closed";
const SPEED_DIALOG: &str = "_config_dashboard_speed_dialog_closed";

fn row(columns: &[Value]) -> Value {
    json!({"component": "VRow", "content": columns})
}

/// 一列；宽屏占 `wide` 格，窄屏占半行或整行。
fn col(wide: u8, narrow: u8, content: &Value) -> Value {
    json!({
        "component": "VCol",
        "props": {"cols": 12, "xxl": wide, "xl": wide, "lg": wide, "md": wide, "sm": narrow, "xs": 12},
        "content": [content],
    })
}

fn full(content: &Value) -> Value {
    json!({"component": "VCol", "props": {"cols": 12}, "content": content})
}

fn switch(model: &str, label: &str, hint: &str) -> Value {
    json!({"component": "VSwitch", "props": {"model": model, "label": label, "hint": hint}})
}

/// 文字输入框；`more` 是另外的属性。
fn field(model: &str, label: &str, hint: &str, more: &Value) -> Value {
    with("VTextField", model, label, hint, more)
}

fn select(model: &str, label: &str, hint: &str, more: &Value) -> Value {
    with("VSelect", model, label, hint, more)
}

fn with(component: &str, model: &str, label: &str, hint: &str, more: &Value) -> Value {
    let mut props = json!({"model": model, "label": label, "hint": hint});
    if let (Some(props), Some(more)) = (props.as_object_mut(), more.as_object()) {
        props.extend(more.clone());
    }
    json!({"component": component, "props": props})
}

fn dialog(model: &str, title: &str, rows: &[Value]) -> Value {
    let mut content = vec![json!({"component": "VDialogCloseBtn", "props": {"model": model}})];
    content.extend_from_slice(rows);
    json!({
        "component": "VDialog", "props": {"model": model, "max-width": "40rem"},
        "content": [{
            "component": "VCard", "props": {"title": title, "style": {"padding": "0 20px 20px 20px"}},
            "content": content,
        }],
    })
}

fn main_rows() -> Vec<Value> {
    let options: Vec<Value> = STRATEGIES
        .iter()
        .map(|(value, title, _)| json!({"title": title, "value": value}))
        .collect();
    let about: Vec<String> = STRATEGIES
        .iter()
        .map(|(_, title, desc)| format!("{title}：{desc}"))
        .collect();
    let strategy = format!(
        "事件触发删种时以何种策略删种，缺省时为【延迟删种】。{}。",
        about.join("；")
    );
    let line = |items: &[Value]| row(&items.iter().map(|item| col(4, 6, item)).collect::<Vec<_>>());
    vec![
        line(&[
            switch("enable", "启用插件", "插件总开关"),
            switch("enable_notify", "发送通知", "执行插件任务后是否发送通知"),
            switch(
                "run_once",
                "立即运行一次",
                "保存插件配置后是否立即触发一次插件任务运行",
            ),
        ]),
        line(&[
            switch(
                "listen_download_event",
                "监听下载事件",
                "监听下载添加事件。当MoviePilot添加下载任务时，会触发本插件进行自动标签和自动做种。",
            ),
            switch(
                "listen_source_file_event",
                "监听源文件事件",
                "监听源文件删除事件以及原种删除事件。当在【历史记录】中删除源文件时，会触发本插件进行自动删种。",
            ),
            switch(
                "site_name_priority",
                "站点名称优先",
                "给种子添加站点标签时，是否优先以站点名称作为标签内容（否则将使用域名关键字）？MoviePilot需要认证，否则将不生效。",
            ),
        ]),
        line(&[
            field(
                "cron",
                "定时执行周期",
                "设置插件任务执行周期。支持5位cron表达式，应避免任务执行过于频繁，例如：0/30 * * * *。缺省时不执行定时任务，但不影响监听任务的执行。",
                &json!({"placeholder": "0/30 * * * *"}),
            ),
            field(
                "not_select_all_tag",
                "非全选标签",
                &format!("种子未全选文件时添加的标签，默认值为“{DEFAULT_NOT_ALL_TAG}”"),
                &json!({"placeholder": DEFAULT_NOT_ALL_TAG}),
            ),
            field(
                "tag_prefix",
                "站点标签前缀",
                &format!("给种子添加站点标签时的标签前缀，默认值为“{DEFAULT_TAG_PREFIX}”"),
                &json!({"placeholder": DEFAULT_TAG_PREFIX}),
            ),
            field(
                "exclude_tags",
                "排除种子标签",
                "下载器中的种子有这些标签时不进行任何操作，多个标签使用英文“,”分割",
                &json!({}),
            ),
            select(
                "event_delete_torrent_strategy",
                "事件删种策略",
                &strategy,
                &json!({"items": options}),
            ),
        ]),
        line(&[
            switch(
                TRACKER_DIALOG,
                "配置Tracker映射",
                "点击展开Tracker映射配置窗口。",
            ),
            switch(
                ACTIVE_DIALOG,
                "配置仪表板活动种子组件",
                "点击展开仪表板活动种子组件配置窗口。",
            ),
            switch(
                SPEED_DIALOG,
                "配置仪表板实时速率组件",
                "点击展开仪表板实时速率组件配置窗口。",
            ),
        ]),
    ]
}

fn mappings() -> Value {
    json!({"component": "VTextarea", "props": {
        "model": "tracker_mappings",
        "label": "Tracker映射",
        "placeholder": "格式：\n<tracker-domain>:<site-domain>\n\n例如：\nchdbits.xyz:ptchdbits.co",
        "hint": "Tracker映射。用于在站点标签时，指定tracker和站点域名不同的种子的域名对应关系；前面为tracker域名（完整域名或者主域名皆可），中间是英文冒号，后面是站点域名。",
    }})
}

fn dialogs(downloaders: &[&str]) -> Vec<Value> {
    let mut targets = vec![json!({"title": "[系统默认]", "value": DEFAULT_DOWNLOADER})];
    targets.extend(
        downloaders
            .iter()
            .map(|name| json!({"title": name, "value": name})),
    );
    let several = |items: &[Value]| json!({"multiple": true, "chips": true, "items": items});
    let refresh = |model: &str| {
        let item = field(
            model,
            "刷新间隔(秒)",
            REFRESH_HINT,
            &json!({"placeholder": "5", "type": "number"}),
        );
        col(6, 6, &item)
    };
    let target = |model: &str| {
        col(
            6,
            6,
            &select(
                model,
                "目标下载器",
                "选择要展示的目标下载器。",
                &several(&targets),
            ),
        )
    };
    let sizes = json!({"items": [
        {"title": "100%", "value": 12}, {"title": "2/3", "value": 8}, {"title": "50%", "value": 6}, {"title": "1/3", "value": 4},
    ]});
    let fields: Vec<Value> = Field::ALL
        .iter()
        .map(|field| json!({"title": field.title(), "value": field.key()}))
        .collect();
    vec![
        dialog(
            TRACKER_DIALOG,
            "配置Tracker映射",
            &[row(&[full(&json!([mappings()]))])],
        ),
        dialog(
            ACTIVE_DIALOG,
            "配置仪表板活动种子组件",
            &[row(&[
                col(
                    6,
                    6,
                    &switch(
                        "enable_dashboard_widget",
                        "启用组件",
                        "是否启用仪表板活动种子组件。",
                    ),
                ),
                col(
                    6,
                    6,
                    &select(
                        "dashboard_widget_size",
                        "组件尺寸",
                        "选择仪表板组件尺寸。",
                        &sizes,
                    ),
                ),
                refresh("dashboard_widget_refresh"),
                target("dashboard_widget_target_downloaders"),
                col(
                    12,
                    12,
                    &select(
                        "dashboard_widget_display_fields",
                        "展示的字段",
                        "选择要展示的字段，展示顺序以选择的顺序为准。",
                        &several(&fields),
                    ),
                ),
            ])],
        ),
        dialog(
            SPEED_DIALOG,
            "配置仪表板实时速率组件",
            &[
                row(&[col(
                    6,
                    6,
                    &switch(
                        "enable_dashboard_speed_widget",
                        "启用组件",
                        "是否启用仪表板实时速率组件。",
                    ),
                )]),
                row(&[
                    refresh("dashboard_speed_widget_refresh"),
                    target("dashboard_speed_widget_target_downloaders"),
                ]),
            ],
        ),
    ]
}

fn switches(downloader: &str) -> Value {
    let columns: Vec<Value> = [
        ("enable", "任务开关", "该下载器子任务的开关"),
        (
            "enable_tagging",
            "自动标签",
            "是否开启自动标签功能；包含BT/PT标签和站点标签（仅PT有效）；不受【排除种子标签】限制。",
        ),
        (
            "enable_seeding",
            "自动做种",
            "是否开启自动做种功能；受【排除种子标签】限制。",
        ),
        (
            "enable_delete",
            "自动删种",
            "是否开启自动删种功能；受【排除种子标签】限制。",
        ),
    ]
    .iter()
    .map(|(key, label, hint)| col(3, 6, &switch(&format!("{downloader}_{key}"), label, hint)))
    .collect();
    json!({"component": "VRow", "props": {"style": {"margin-top": "0"}}, "content": columns})
}

/// 每个下载器一页的开关。
fn tabs(downloaders: &[&str]) -> Value {
    if downloaders.is_empty() {
        return json!([{
            "component": "div",
            "props": {"style": {"color": "red", "text-align": "center", "height": "50px", "line-height": "50px"}},
            "text": "您尚未配置任何下载器，请先配置！",
        }]);
    }
    let heads: Vec<Value> = downloaders
        .iter()
        .map(|name| {
            json!({"component": "VTab", "props": {"style": {"text-transform": "none"}, "value": name}, "text": name})
        })
        .collect();
    let pages: Vec<Value> = downloaders
        .iter()
        .map(|name| json!({"component": "VWindowItem", "props": {"value": name}, "content": [switches(name)]}))
        .collect();
    let nested = |component: &str, props: &Value, content: &[Value]| {
        let inner = json!({"component": component, "props": props, "content": content});
        json!({"component": component, "props": props, "content": [inner]})
    };
    let style = json!({"model": "_tabs", "height": 72, "style": {"margin-top-": "20px", "margin-bottom-": "20px"}});
    json!([
        nested("VTabs", &style, &heads),
        nested("VWindow", &json!({"model": "_tabs"}), &pages)
    ])
}

/// 生成表单；`downloaders` 是全部 qBittorrent 的名称，包括停用的。
#[must_use]
pub fn form(downloaders: &[String]) -> Form {
    let names: Vec<&str> = downloaders
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    let mut content = main_rows();
    content.extend(dialogs(&names));
    content.push(row(&[full(&tabs(&names))]));
    content.push(json!({"component": "VRow", "content": [{
        "component": "VCol", "props": {"cols": 12, "style": {"margin-top": "20px"}},
        "content": [{
            "component": "VAlert", "props": {"type": "info", "variant": "tonal"},
            "content": [{"component": "a", "props": {"href": HELP_URL, "target": "_blank"}, "text": "点此查看详细的插件使用说明"}],
        }],
    }]}));
    let fields: Vec<&str> = DEFAULT_FIELDS.iter().map(|field| field.key()).collect();
    let model = Map::from_iter(
        [
            ("listen_download_event", json!(true)),
            ("listen_source_file_event", json!(true)),
            ("cron", json!("0/30 * * * *")),
            ("exclude_tags", json!("BT,刷流")),
            ("dashboard_widget_refresh", json!(5)),
            ("dashboard_speed_widget_refresh", json!(5)),
            ("site_name_priority", json!(true)),
            ("not_select_all_tag", json!(DEFAULT_NOT_ALL_TAG)),
            ("tag_prefix", json!(DEFAULT_TAG_PREFIX)),
            ("dashboard_widget_size", json!(12)),
            (
                "dashboard_widget_target_downloaders",
                json!([DEFAULT_DOWNLOADER]),
            ),
            ("dashboard_widget_display_fields", json!(fields)),
            (
                "dashboard_speed_widget_target_downloaders",
                json!([DEFAULT_DOWNLOADER]),
            ),
            ("event_delete_torrent_strategy", json!(STRATEGY_DELAYED)),
        ]
        .map(|(key, value)| (key.to_owned(), value)),
    );
    Form {
        conf: vec![json!({"component": "VForm", "content": content})],
        model,
    }
}
