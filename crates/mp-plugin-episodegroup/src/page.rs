//! 数据页：待处理的剧，每部可以选一个剧集组刮削，或者忽略。形状同原插件 `get_page`。

use mp_downloader::pyfmt::{py_str, truthy};
use mp_recognize::identity::TMDB;
use serde_json::{Map, Value, json};
use tracing::error;

use crate::record::{self, GROUPS, MEDIA};

/// 按钮调用的接口，要登录为超级管理员。
fn click(path: &str, params: &Value) -> Value {
    json!({"click": {"api": format!("plugin/EpisodeGroupMeta/{path}"), "method": "get", "params": params}})
}

fn field(fields: &Map<String, Value>, key: &str) -> Value {
    fields.get(key).cloned().unwrap_or_default()
}

/// 一个剧集组的菜单项。
fn menu_item(index: usize, group: &Value, id: &str) -> Value {
    let text = |key: &str| py_str(group.get(key).unwrap_or(&Value::Null));
    let index = (index + 1).to_string();
    let params = json!({
        "media_source": TMDB,
        "media_id": id,
        "group_id": group.get("id").cloned().unwrap_or_default(),
    });
    json!({
        "component": "VListItem",
        "props": {":key": index, ":value": index},
        "events": click("start_rt", &params),
        "content": [
            {"component": "VListItemTitle", "text": group.get("name").cloned().unwrap_or_default()},
            {
                "component": "VListItemSubtitle",
                "text": format!("{}组, {}集", text("group_count"), text("episode_count")),
            },
        ],
    })
}

/// 一部剧的卡片；内容不对的没有卡片。
fn card(value: &Value) -> Option<Value> {
    let saved = record::decode(value)?;
    let fields = saved.get(MEDIA)?.as_object()?;
    let id = record::tmdb_id(fields)?;
    let groups = saved.get(GROUPS)?.as_array()?;
    let menu: Vec<Value> = groups
        .iter()
        .enumerate()
        .map(|(index, group)| menu_item(index, group, &id))
        .collect();
    let picture = Some(field(fields, "backdrop_path")).filter(truthy);
    let picture = picture.unwrap_or_else(|| field(fields, "poster_path"));
    let link = format!("{}/episode_groups", py_str(&field(fields, "detail_link")));
    let anchor = |text: Value| json!({"component": "a", "props": {"href": link, "target": "_blank"}, "text": text});
    let year = py_str(&field(fields, "year"));
    let choose = json!({
        "component": "VBtn",
        "props": {
            "class": "ms-2",
            "size": "small",
            "rounded": "xl",
            "elevation": "20",
            "append-icon": "mdi-chevron-right",
        },
        "text": "选择剧集组",
        "content": [{
            "component": "VMenu",
            "props": {"activator": "parent"},
            "content": [{"component": "VList", "content": menu}],
        }],
    });
    let ignore = json!({
        "component": "VBtn",
        "props": {"class": "ms-2", "size": "small", "elevation": "20", "rounded": "xl"},
        "text": "忽略",
        "events": click("delete_media_database", &json!({"media_source": TMDB, "media_id": id})),
    });
    Some(json!({
        "component": "VCard",
        "content": [
            {"component": "VImg", "props": {"src": picture, "height": "120px", "cover": true}},
            {"component": "VCardTitle", "content": [anchor(field(fields, "title"))]},
            {
                "component": "VCardSubtitle",
                "content": [anchor(format!("{year} | 共{}个剧集组", groups.len()).into())],
            },
            {
                "component": "VCardActions",
                "props": {"style": "min-height:64px;"},
                "content": [choose, ignore],
            },
        ],
    }))
}

/// 生成数据页；`records` 是全部插件数据。
#[must_use]
pub fn page<'a>(records: impl Iterator<Item = (&'a String, &'a Value)>) -> Vec<Value> {
    let cards: Vec<Value> = records
        .filter_map(|(key, value)| {
            let card = card(value);
            if card.is_none() {
                error!("解析媒体信息失败: {key}");
            }
            card
        })
        .collect();
    if cards.is_empty() {
        return vec![json!({
            "component": "div",
            "text": "暂无待处理数据",
            "props": {"class": "text-center"},
        })];
    }
    let hint = json!({
        "component": "VAlert",
        "props": {
            "type": "info",
            "variant": "tonal",
            "text": "注意：1. 点击名字可跳转tmdb剧集组页面。2. 选择剧集组时后台已经开始执行，请通过日志查看进度，不要重复执行。",
        },
    });
    vec![
        json!({
            "component": "VRow",
            "props": {"class": "mb-3"},
            "content": [{"component": "VCol", "props": {"cols": 12}, "content": [hint]}],
        }),
        json!({
            "component": "div",
            "props": {"class": "grid gap-6 grid-info-card"},
            "content": cards,
        }),
    ]
}
