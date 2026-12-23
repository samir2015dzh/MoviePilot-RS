//! 配置表单，与原插件同形；说明文字只改了不再成立的几句：只写 Emby，只写本地存储。

use mp_plugin::Form;
use serde_json::{Map, Value, json};

use crate::config::{DEFAULT_DELAY, DEFAULT_MAX_MINUTES};

/// 分集图写法的说明。
const IMAGE_HELP: &str = "「落盘存储标识」目前只支持 local（本机目录），填写别的存储时分集图不写入媒体目录。\
    「覆盖已有分集图」关闭时，媒体目录已存在同名图片就跳过不覆盖。\
    「优先写入媒体目录，失败时回退」只有在本地写入不成功时才会向媒体服务器发写图指令，\
    本地写入成功（包括同名图已存在被跳过）就不再惊动媒体服务器；\
    「只写入媒体目录」写入失败也不回退，该集图片保持原样。\
    与视频文件同名的 .jpg 就是媒体服务器读取的条目主图，\
    带 -thumb 后缀的同名图片属于另一个图位，插件只提示不删除。";
const MAPPING_HELP: &str = "注意：分集图按 MoviePilot 命名（视频文件名.jpg）写入媒体目录；\
    媒体服务器与 MoviePilot 挂载路径不一致时，每行配置一条「媒体服务器前缀=MoviePilot前缀」。";

fn component(name: &str, props: &Value) -> Value {
    json!({"component": name, "props": props})
}

fn row(columns: &[Value]) -> Value {
    json!({"component": "VRow", "content": columns})
}

/// 一列；`md` 为空时占满整行。
fn col(md: Option<u8>, content: &Value) -> Value {
    let mut props = Map::from_iter([("cols".to_owned(), json!(12))]);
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

fn text_area(model: &str, label: &str, rows: u8, placeholder: &str) -> Value {
    component(
        "VTextarea",
        &json!({"model": model, "label": label, "rows": rows, "placeholder": placeholder}),
    )
}

fn alert(text: &str) -> Value {
    let props = json!({"type": "info", "variant": "tonal", "text": text});
    row(&[col(None, &component("VAlert", &props))])
}

/// 生成表单。
#[must_use]
pub fn form() -> Form {
    let switch = component("VSwitch", &json!({"model": "enabled", "label": "启用插件"}));
    let image_mode = component(
        "VSelect",
        &json!({
            "model": "local_image_mode",
            "label": "分集图落盘方式",
            "items": [
                {"title": "仅媒体服务器写入（默认）", "value": "off"},
                {"title": "优先写入媒体目录，失败时回退", "value": "auto"},
                {"title": "只写入媒体目录", "value": "local_only"},
            ],
        }),
    );
    let delay = DEFAULT_DELAY.to_string();
    let longest = DEFAULT_MAX_MINUTES.to_string();
    let rows = vec![
        row(&[
            col(Some(3), &switch),
            col(Some(3), &checkbox("autorun", "季集匹配时自动刮削")),
            col(Some(3), &checkbox("ignorelock", "锁定的剧集也刮削")),
            col(Some(3), &checkbox("notify", "开启通知")),
        ]),
        row(&[
            col(Some(6), &text_field("delay", "入库延迟时间（秒）", &delay)),
            col(
                Some(6),
                &text_field("debounce_max", "合并窗口上限（分钟）", &longest),
            ),
        ]),
        row(&[col(
            None,
            &text_area("allowlist", "刮削白名单", 6, "使用,分隔电视剧名称"),
        )]),
        alert("注意：刮削白名单(留空)则全部刮削. 否则仅刮削白名单."),
        alert("注意：如需刮削已经入库的项目, 可通过mp重新整理单集即可."),
        row(&[
            col(Some(4), &image_mode),
            col(
                Some(4),
                &text_field("local_image_storage", "落盘存储标识", "local"),
            ),
            col(
                Some(4),
                &checkbox("local_image_overwrite", "覆盖已有分集图"),
            ),
        ]),
        row(&[col(
            None,
            &text_area(
                "local_image_mapping",
                "分集图落盘路径映射",
                3,
                "/data/media=/media",
            ),
        )]),
        alert(MAPPING_HELP),
        alert(IMAGE_HELP),
    ];
    let model = json!({
        "enabled": false,
        "notify": true,
        "autorun": true,
        "ignorelock": false,
        "allowlist": "",
        "delay": DEFAULT_DELAY,
        "debounce_max": DEFAULT_MAX_MINUTES,
        "local_image_mode": "off",
        "local_image_storage": "local",
        "local_image_overwrite": false,
        "local_image_mapping": "",
    });
    Form {
        conf: vec![json!({"component": "VForm", "content": rows})],
        model: model.as_object().cloned().unwrap_or_default(),
    }
}
