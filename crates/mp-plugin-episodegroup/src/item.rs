//! 一个分集条目要改成什么样。

use mp_downloader::pyfmt::truthy;
use serde_json::{Map, Value};

use crate::plan::Assignment;

/// 不带回去的部分：观看记录与媒体流不是条目的元数据，由 Emby 自己维护。
const NOT_METADATA: [&str; 4] = ["UserData", "MediaSources", "MediaStreams", "Chapters"];

/// 条目现在的锁定情况。
#[must_use]
pub fn is_locked(item: &Map<String, Value>) -> bool {
    if item.get("LockData").is_some_and(truthy) {
        return true;
    }
    let fields = item.get("LockedFields").and_then(Value::as_array);
    fields.is_some_and(|fields| {
        ["Name", "Overview"]
            .iter()
            .all(|name| fields.contains(&(*name).into()))
    })
}

/// 主图的标签：没有主图时为 `None`；看不出有没有时当作有，标签为空串。
#[must_use]
pub fn image_tag(item: &Map<String, Value>) -> Option<&str> {
    match item.get("ImageTags") {
        Some(Value::Object(tags)) => tags
            .get("Primary")
            .filter(|tag| truthy(tag))
            .map(|tag| tag.as_str().unwrap_or_default()),
        _ => Some(""),
    }
}

/// 改写的内容。
#[derive(Debug, PartialEq)]
pub struct Rewrite {
    /// 要提交的整个条目；内容没有变化时为 `None`。
    pub item: Option<Map<String, Value>>,
    /// 标题、简介或季集号有变化，也就是原来对应的不是这一集。
    pub moved: bool,
}

/// 空白不同不算变化：Emby 保存时会整理。
fn same_text(current: Option<&Value>, wanted: &str) -> bool {
    let current = current.and_then(Value::as_str).unwrap_or_default();
    current.split_whitespace().eq(wanted.split_whitespace())
}

/// 改成剧集组里的这一集。空的标题、简介不写，也不锁定那一项，等 TMDB 补全后还能写进去；评分变了不单独写。
///
/// # Errors
///
/// 条目的内容不像一个分集。
pub fn rewrite(item: &Map<String, Value>, wanted: &Assignment) -> Result<Rewrite, &'static str> {
    if item.get("Type").is_some_and(|kind| kind != "Episode") {
        return Err("不是分集");
    }
    let mut locked = match item.get("LockedFields") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(fields)) => fields.clone(),
        Some(_) => return Err("锁定字段的格式不对"),
    };
    let mut new = item.clone();
    let mut moved = false;
    let texts = [
        ("Name", &wanted.episode.name),
        ("Overview", &wanted.episode.overview),
    ];
    for (field, text) in texts {
        if text.is_empty() {
            continue;
        }
        if !same_text(item.get(field), text) {
            new.insert(field.into(), text.as_str().into());
            moved = true;
        }
        if !locked.contains(&field.into()) {
            locked.push(field.into());
        }
    }
    if wanted.episode.name.is_empty() && wanted.episode.overview.is_empty() {
        return Ok(Rewrite {
            item: None,
            moved: false,
        });
    }
    for (field, number) in [
        ("ParentIndexNumber", wanted.season),
        ("IndexNumber", wanted.number),
    ] {
        if item.get(field).and_then(Value::as_i64) != Some(number) {
            new.insert(field.into(), number.into());
            moved = true;
        }
    }
    if !wanted.episode.name.is_empty() && !wanted.episode.overview.is_empty() {
        new.insert("LockData".into(), true.into());
    }
    new.insert("LockedFields".into(), locked.into());
    let unlocked = |item: &Map<String, Value>| {
        let fields = item.get("LockedFields").and_then(Value::as_array).cloned();
        (
            item.get("LockData").is_some_and(truthy),
            fields.unwrap_or_default(),
        )
    };
    if !moved && unlocked(&new) == unlocked(item) {
        return Ok(Rewrite { item: None, moved });
    }
    if wanted.episode.rating > 0.0 {
        new.insert("CommunityRating".into(), wanted.episode.rating.into());
    }
    new.retain(|field, _| !NOT_METADATA.contains(&field.as_str()));
    Ok(Rewrite {
        item: Some(new),
        moved,
    })
}

#[cfg(test)]
mod tests;
