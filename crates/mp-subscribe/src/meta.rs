//! 订阅类型归一与识别元数据（Python `app/application/subscription/contract.py` 的
//! `resolve_subscribe_media_type`、`build_subscribe_meta`）。

use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::identity::{builtin_source, py_strip, type_from_agent};

use crate::error::{SubscribeError, SubscribeResult};
use crate::model::SubscriptionSnapshot;

/// 按枚举值解析媒体类型（Python `MediaType(value)`）。
#[must_use]
pub fn media_type_from_value(value: &str) -> Option<MediaType> {
    [
        MediaType::Movie,
        MediaType::Tv,
        MediaType::Collection,
        MediaType::Unknown,
    ]
    .into_iter()
    .find(|kind| kind.as_str() == value)
}

/// 归一订阅记录中的媒体类型：先按 Agent 键（`movie`、`tv`），再按枚举值；空白或无法识别时为 `None`。
#[must_use]
pub fn resolve_subscribe_media_type(raw: Option<&str>) -> Option<MediaType> {
    let cleaned = py_strip(raw?);
    if cleaned.is_empty() {
        return None;
    }
    type_from_agent(cleaned).or_else(|| media_type_from_value(cleaned))
}

/// 按订阅快照构造识别链共用的媒体元数据。
///
/// # Errors
///
/// 订阅类型非空但无法识别（Python `ValueError`）。
pub fn build_subscribe_meta(
    subscribe: &SubscriptionSnapshot,
    options: &ParseOptions,
) -> SubscribeResult<MetaInfo> {
    let raw = subscribe.media_type.as_deref().filter(|t| !t.is_empty());
    let resolved = resolve_subscribe_media_type(raw);
    if let (Some(raw), None) = (raw, resolved) {
        return Err(SubscribeError::Invalid(format!(
            "订阅 #{} 类型错误：{raw}",
            subscribe.id
        )));
    }
    let mut meta = parse_metainfo(&subscribe.name, None, None, options);
    meta.year.clone_from(&subscribe.year);
    meta.begin_season = subscribe.season;
    if let Some(resolved) = resolved {
        meta.media_type = resolved;
    }
    // 元数据只有内置来源的枚举；插件来源的订阅按没有来源提示处理
    meta.media_source = subscribe.media_source.as_deref().and_then(builtin_source);
    meta.media_id.clone_from(&subscribe.media_id);
    Ok(meta)
}
