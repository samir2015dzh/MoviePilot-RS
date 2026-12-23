//! 决定往一条订阅里写哪些字段。只看当前的订阅行，在行锁里调用。

use mp_filter::{TorrentSnapshot, normalize_filter_pattern};
use mp_media::text::truthy;
use mp_subscribe::SubscriptionSnapshot;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use crate::config::Config;
use crate::pattern;

/// 新增订阅时要写的字段与值，次序同原插件。
pub type Wanted = Vec<(&'static str, Value)>;

/// 刚下载的种子。
#[derive(Debug, Default)]
pub struct Downloaded<'a> {
    /// 识别信息 `meta_info`。
    pub meta: Option<&'a Value>,
    /// 站点编号；不在订阅站点范围内时为空。
    pub site: Option<&'a Value>,
    /// 过滤用的种子信息。
    pub torrent: TorrentSnapshot,
}

fn unmatched(name: &str, found: &str) {
    warn!("订阅记录:{name} {found} 匹配不到种子标题，写进订阅会找不到后续资源，不填充");
}

/// 种子下载之后要写的字段：只填空着的，已有内容的一律不动。
#[must_use]
pub fn from_download(
    row: &SubscriptionSnapshot,
    config: &Config,
    downloaded: &Downloaded<'_>,
) -> Map<String, Value> {
    let text = |key: &str| {
        let value = downloaded.meta.and_then(|meta| meta.get(key));
        value.and_then(Value::as_str).unwrap_or_default()
    };
    let is_empty = |value: &Option<String>| value.as_deref().is_none_or(str::is_empty);
    let mut update = Map::new();
    for (detail, field, current, found) in [
        (
            "分辨率",
            "resolution",
            &row.resolution,
            text("resource_pix"),
        ),
        ("资源质量", "quality", &row.quality, text("resource_type")),
        ("特效", "effect", &row.effect, text("resource_effect")),
    ] {
        if !config.fills(detail) || !is_empty(current) || found.is_empty() {
            continue;
        }
        if let Some(value) = pattern::resource(field, found, &downloaded.torrent) {
            update.insert(field.to_owned(), Value::from(value));
        } else {
            unmatched(&row.name, &format!("{detail} {found}"));
        }
    }
    let (team, customization) = (text("resource_team"), text("customization"));
    if config.fills("制作组")
        && is_empty(&row.include)
        && !(team.is_empty() && customization.is_empty())
    {
        if let Some(value) = pattern::include(team, customization, &downloaded.torrent) {
            update.insert("include".to_owned(), Value::from(value));
        } else {
            unmatched(&row.name, &format!("制作组 {customization} {team}"));
        }
    }
    if config.fills("站点")
        && !truthy(row.sites.as_ref())
        && let Some(site) = downloaded.site
    {
        update.insert("sites".to_owned(), json!([site]));
    }
    update
}

fn same(left: &Value, right: &Value) -> bool {
    left == right || (!truthy(Some(left)) && !truthy(Some(right)))
}

/// 新增订阅之后要写的字段。
///
/// 空着的、来自默认订阅设置 `defaults` 的，换成二级分类的规则；其他内容是添加订阅时自己填的，保留。
/// `created` 是事件里的媒体信息：从 Outbox 恢复的事件带着新增时写入的各列，现在的值已经不同，说明用户后来改过，也保留。
#[must_use]
pub fn from_category(
    row: &SubscriptionSnapshot,
    wanted: Wanted,
    defaults: &Value,
    created: &Value,
) -> Map<String, Value> {
    let fields = row.to_dict();
    let mut update = Map::new();
    for (field, value) in wanted {
        let current = fields.get(field).unwrap_or(&Value::Null);
        let edited = created.get(field).is_some_and(|old| !same(old, current));
        let default = &defaults[field];
        let expanded = normalize_filter_pattern(field, default.as_str()).map(Value::from);
        let replaceable = !truthy(Some(current))
            || *current == value
            || current == default
            || Some(current) == expanded.as_ref();
        if replaceable && !edited {
            update.insert(field.to_owned(), value);
        } else {
            info!("订阅记录:{} 的 {field} 是自己填写的，保留", row.name);
        }
    }
    update
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(fields: &Value) -> SubscriptionSnapshot {
        let text = |key: &str| fields[key].as_str().map(str::to_owned);
        SubscriptionSnapshot {
            id: 1,
            name: "合成剧".into(),
            include: text("include"),
            quality: text("quality"),
            sites: fields.get("sites").cloned(),
            ..SubscriptionSnapshot::default()
        }
    }

    fn wanted() -> Wanted {
        vec![
            ("include", json!("规则")),
            ("quality", json!("Remux")),
            ("sites", json!([3])),
        ]
    }

    #[test]
    fn only_empty_and_default_values_are_replaced() {
        let all = json!({"include": "规则", "quality": "Remux", "sites": [3]});
        for (current, defaults, expected) in [
            (json!({}), json!(null), all.clone()),
            (json!({"include": "", "sites": []}), json!({}), all.clone()),
            // 来自默认订阅设置，短标签在新增时已经展开。
            (
                json!({"include": "默认", "quality": "WEB-?DL|WEB-?RIP", "sites": [1, 2]}),
                json!({"include": "默认", "quality": "WEB-DL", "sites": [1, 2]}),
                all.clone(),
            ),
            // 已经是要写的值。
            (all.clone(), json!({}), all.clone()),
            // 自己填的。
            (
                json!({"include": "我的", "quality": "HDTV", "sites": [1]}),
                json!({"include": "默认", "quality": "WEB-DL", "sites": [1, 2]}),
                json!({}),
            ),
            (
                json!({"include": "我的", "sites": [1]}),
                json!({}),
                json!({"quality": "Remux"}),
            ),
        ] {
            let update = from_category(&row(&current), wanted(), &defaults, &json!({}));
            assert_eq!(Value::Object(update), expected, "{current}");
        }
    }

    #[test]
    fn values_changed_after_creation_are_kept() {
        let defaults = json!({"include": "默认"});
        // 新增时带着默认值，用户随后清空了；质量没动过。
        let created = json!({"include": "默认", "quality": null, "sites": null});
        let current = row(&json!({"sites": []}));
        let update = from_category(&current, wanted(), &defaults, &created);
        assert_eq!(
            Value::Object(update),
            json!({"quality": "Remux", "sites": [3]})
        );
    }
}
