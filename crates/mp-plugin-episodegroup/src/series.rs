//! 在 Emby 里找到这部剧，取它的分集。任何一步查询失败都算失败，调用方整部剧都不写。

use mp_downloader::pyfmt::{py_str, truthy};
use mp_mediaserver::emby::Emby;
use mp_mediaserver::http::Params;
use mp_mediaserver::identity::from_provider_ids;
use mp_mediaserver::{MediaSource, emby::EditError};
use serde_json::{Map, Value};

use crate::plan::Library;
use crate::record::Media;

/// 一次搜索最多取多少条；原插件取 10 条。
const SEARCH_LIMIT: usize = 50;

type Item = Map<String, Value>;

/// 条目是不是这部剧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    /// TMDB 编号一致。
    Same,
    /// 没有 TMDB 编号，标题与年份一致。
    Alike,
    /// 不是。
    Different,
}

fn text(item: &Item, key: &str) -> String {
    let value = item.get(key).filter(|value| truthy(value));
    value.map(py_str).unwrap_or_default()
}

fn compare(item: &Item, media: &Media) -> Match {
    let ids = item.get("ProviderIds").unwrap_or(&Value::Null);
    if let (Some(MediaSource::Tmdb), Some(id)) = from_provider_ids(ids)
        && id != "0"
    {
        return if id == media.id {
            Match::Same
        } else {
            Match::Different
        };
    }
    let same_year = !media.year.is_empty() && text(item, "ProductionYear") == media.year;
    if text(item, "Name") == media.title && same_year {
        Match::Alike
    } else {
        Match::Different
    }
}

fn failed(what: &str) -> impl Fn(EditError) -> String {
    move |error| format!("{what}失败：{error}")
}

/// 这部剧在 Emby 里的条目编号，没有时为空。TMDB 编号一致的都算；都没有编号时，标题与年份一致的只有一个才算。
///
/// # Errors
///
/// 搜索或查询条目失败。
pub async fn find(emby: &Emby, media: &Media) -> Result<Vec<String>, String> {
    let params = Params::new()
        .with("IncludeItemTypes", "Series")
        .with("Fields", "ProductionYear,ProviderIds")
        .with("StartIndex", "0")
        .with("Recursive", "true")
        .with("SearchTerm", media.title.as_str())
        .with("Limit", SEARCH_LIMIT.to_string())
        .with("IncludeSearchTypes", "false");
    let found = emby.raw_items("emby/Items", params).await;
    let found = found.map_err(failed("搜索剧集"))?;
    let named = |item: &&Item| {
        text(item, "Name") == media.title && text(item, "ProductionYear") == media.year
    };
    // 结果没有取全时，不能确定有没有别的同名剧。
    let complete = found
        .total
        .is_some_and(|total| usize::try_from(total).is_ok_and(|total| total <= found.items.len()));
    let only = complete && found.items.iter().filter(named).count() == 1;
    let (mut same, mut alike) = (Vec::new(), Vec::new());
    for item in &found.items {
        if compare(item, media) == Match::Different {
            continue;
        }
        let id = text(item, "Id");
        // 搜索结果里的编号可能不全，以条目详情为准。
        let detail = emby.raw_item(&id).await.map_err(failed("查询剧集条目"))?;
        let is_series = detail.get("Type").is_none_or(|kind| kind == "Series");
        match compare(&detail, media) {
            Match::Same if is_series => same.push(id),
            Match::Alike if is_series => alike.push(id),
            _ => {}
        }
    }
    if !same.is_empty() || alike.is_empty() {
        return Ok(same);
    }
    if only {
        return Ok(alike);
    }
    Err("条目没有 TMDB 编号，标题与年份一致的也不止一个，不能确定是哪一部".to_owned())
}

/// 库里的分集。
///
/// # Errors
///
/// 查询失败，或者没有取全。
pub async fn episodes(emby: &Emby, series: &str) -> Result<Library, String> {
    let found = emby.raw_episodes(series).await;
    let found = found.map_err(failed("查询分集列表"))?;
    let total = found.total.and_then(|total| usize::try_from(total).ok());
    match total {
        Some(total) if total <= found.items.len() => Ok(Library::new(&found.items)),
        Some(total) => Err(format!(
            "分集列表没有取全：共 {total} 集，只有 {} 集",
            found.items.len()
        )),
        None => Err("分集列表没有总数，不能确定是否取全".to_owned()),
    }
}
