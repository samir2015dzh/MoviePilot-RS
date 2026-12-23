//! 配置表单，与原插件同形。

use mp_plugin::Form;
use serde_json::{Map, Value, json};

use crate::config::DETAILS;

const PLACEHOLDER: &str = "category:日番#include:.*(CR.*简繁|简繁英).RLWeb|ADWeb.#sites:观众,红叶PT\n\
                           category:港台剧,日韩剧#include:国粤";

fn component(name: &str, props: &Value) -> Value {
    json!({"component": name, "props": props})
}

/// 一列；`md` 为空时占满整行。
fn col(md: Option<u8>, content: &Value) -> Value {
    let mut props = Map::from_iter([("cols".to_owned(), json!(12))]);
    if let Some(md) = md {
        props.insert("md".to_owned(), json!(md));
    }
    json!({"component": "VCol", "props": props, "content": [content]})
}

fn row(columns: &[Value]) -> Value {
    json!({"component": "VRow", "content": columns})
}

fn switch(model: &str, label: &str) -> Value {
    col(
        Some(3),
        &component("VSwitch", &json!({"model": model, "label": label})),
    )
}

fn alert(kind: &str, text: &str) -> Value {
    let alert = component(
        "VAlert",
        &json!({"type": kind, "variant": "tonal", "text": text}),
    );
    row(&[col(None, &alert)])
}

/// 表单与默认值。
#[must_use]
pub fn form() -> Form {
    let options: Vec<Value> = DETAILS
        .iter()
        .map(|name| json!({"title": name, "value": name}))
        .collect();
    let details = component(
        "VSelect",
        &json!({
            "multiple": true,
            "chips": true,
            "model": "update_details",
            "label": "种子下载填充内容",
            "items": options,
        }),
    );
    let rules = component(
        "VTextarea",
        &json!({
            "model": "update_confs",
            "label": "二级分类自定义填充",
            "rows": 3,
            "placeholder": PLACEHOLDER,
        }),
    );
    let content = [
        row(&[
            switch("enabled", "种子下载自定义填充"),
            switch("category", "二级分类自定义填充"),
            switch("clear", "清理历史记录"),
            switch("clear_handle", "清理已处理记录"),
        ]),
        row(&[col(None, &details)]),
        row(&[col(None, &rules)]),
        alert(
            "error",
            "种子下载自定义填充：需要下载种子才会填充订阅属性，且不会覆盖原有属性！",
        ),
        alert(
            "info",
            "电视剧订阅未配置包含关键词、订阅站点等配置时，订阅或搜索下载后，将下载种子的制作组、站点等信息填充到订阅信息中，\
             以保证后续订阅资源的统一性。（订阅新出的电视剧效果更佳。）",
        ),
        alert(
            "error",
            "二级分类自定义填充：添加订阅才会填充订阅属性，会替换来自默认订阅设置的值，不会覆盖添加订阅时自己填写的属性！\
             用于根据二级分类自定义订阅规则，具体属性明细请查看电视剧订阅设置页面。",
        ),
        alert(
            "info",
            "category:二级分类名称（多个分类名称逗号拼接）,resolution:分辨率,quality:质量,effect:特效,include:包含关键词,\
             exclude:排除关键词,sites:站点名称（多个站点用逗号拼接）,filter_groups:优先级规则组（多个规则组名称用逗号拼接）,\
             savepath:保存路径/{name}（{name}为当前订阅的名称和年份）。category必填，多组属性用#分割。\
             例如category:动漫#resolution:1080p（添加的动漫订阅，指定分辨率为1080p）。",
        ),
    ];
    let model = json!({
        "enabled": false,
        "category": false,
        "clear": false,
        "clear_handle": false,
        "update_details": [],
        "update_confs": "",
    });
    let Value::Object(model) = model else {
        return Form::default();
    };
    Form {
        conf: vec![json!({"component": "VForm", "content": content})],
        model,
    }
}
