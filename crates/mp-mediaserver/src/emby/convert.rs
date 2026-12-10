//! Emby 条目转换与查询辅助（`format_emby_item`、`emby_query_params`、`emby_episode_numbers`、
//! `emby_latest_watch_state`，见 `app/application/mediaserver.py` 与 `app/modules/_base/mediaserver.py`）。

use serde_json::Value;

use crate::identity::{from_provider_ids, validate_pair};
use crate::model::{
    MediaServerField, MediaServerItem, MediaServerItemUserState, MediaServerQueryOptions, StrOrInt,
};
use crate::pyval::{
    PyErr, PyResult, get, lax_bool, lax_float, lax_int, lax_str, numeric, or_empty, py_int, py_str,
    truthy, type_name,
};

/// 单个合并文件可覆盖的最大集数（`_EMBY_EPISODE_RANGE_MAX_SPAN`）。
pub const EPISODE_RANGE_MAX_SPAN: i64 = 1000;
/// 全量枚举的分页大小（`_EMBY_ITEMS_PAGE_SIZE`）。
pub const ITEMS_PAGE_SIZE: i64 = 200;

/// `format_emby_item(item, server=...)`：转换失败（类型不符、日期无法解析、身份不成对）时记录错误并返回
/// `None`。
#[must_use]
pub fn format_emby_item(item: &Value, server: &str) -> Option<MediaServerItem> {
    match try_format(item, server) {
        Ok(item) => Some(item),
        Err(err) => {
            tracing::error!("{}", err.message);
            None
        }
    }
}

fn try_format(item: &Value, server: &str) -> PyResult<MediaServerItem> {
    let user_data = or_empty(get(item, "UserData")?);
    let user_state = if truthy(user_data) {
        let ticks = get(user_data, "PlaybackPositionTicks")?;
        // `ticks and ticks > 0`
        let resume = if truthy(ticks) {
            match ticks {
                Value::Number(_) | Value::Bool(_) => Some(numeric(ticks).is_some_and(|t| t > 0.0)),
                other => {
                    return Err(PyErr::type_error(format!(
                        "'>' not supported between instances of '{}' and 'int'",
                        type_name(other)
                    )));
                }
            }
        } else {
            lax_bool(ticks)?
        };
        let last_played = get(user_data, "LastPlayedDate")?;
        let last_played_date = if truthy(last_played) {
            let Value::String(text) = last_played else {
                return Err(PyErr::type_error("fromisoformat: argument must be str"));
            };
            Some(fromisoformat(text)?)
        } else {
            None
        };
        Some(MediaServerItemUserState {
            played: lax_bool(get(user_data, "Played")?)?,
            resume,
            last_played_date,
            play_count: lax_int(get(user_data, "PlayCount")?)?,
            percentage: lax_float(get(user_data, "PlayedPercentage")?)?,
        })
    } else {
        None
    };
    let (media_source, media_id) = from_provider_ids(get(item, "ProviderIds")?);
    let library = StrOrInt::validate(get(item, "ParentId")?)?;
    let item_id = lax_str(get(item, "Id")?)?;
    let item_type = lax_str(get(item, "Type")?)?;
    let title = lax_str(get(item, "Name")?)?;
    let original_title = lax_str(get(item, "OriginalTitle")?)?;
    let year = StrOrInt::validate(get(item, "ProductionYear")?)?;
    let path = lax_str(get(item, "Path")?)?;
    let server_id = lax_str(get(item, "ServerId")?)?;
    let (media_source, media_id) = validate_pair(media_source, media_id)?;
    Ok(MediaServerItem {
        server: Some(server.to_owned()),
        library,
        item_id,
        item_type,
        title,
        original_title,
        year,
        media_source,
        media_id,
        path,
        user_state,
        server_id,
        ..MediaServerItem::default()
    })
}

/// `datetime.fromisoformat(text).strftime("%Y-%m-%d %H:%M:%S")`（Python 3.11+ 规则的常用子集：
/// `YYYY-MM-DD`/`YYYYMMDD` 日期，任意单字符分隔，`HH[:MM[:SS[.f...]]]` 时间，`Z` 或 `±HH[:MM]` 时区；
/// 时区只校验不换算）。
pub fn fromisoformat(text: &str) -> PyResult<String> {
    let invalid = || PyErr::new("ValueError", format!("Invalid isoformat string: {text:?}"));
    let chars: Vec<char> = text.chars().collect();
    let digits = |s: &[char]| -> Option<u32> {
        if s.is_empty() || !s.iter().all(char::is_ascii_digit) {
            return None;
        }
        s.iter().collect::<String>().parse().ok()
    };
    // 日期部分
    let (year, month, day, rest) = if chars.len() >= 10 && chars[4] == '-' && chars[7] == '-' {
        (
            digits(&chars[0..4]).ok_or_else(invalid)?,
            digits(&chars[5..7]).ok_or_else(invalid)?,
            digits(&chars[8..10]).ok_or_else(invalid)?,
            &chars[10..],
        )
    } else if chars.len() >= 8 && chars[..8].iter().all(char::is_ascii_digit) {
        (
            digits(&chars[0..4]).ok_or_else(invalid)?,
            digits(&chars[4..6]).ok_or_else(invalid)?,
            digits(&chars[6..8]).ok_or_else(invalid)?,
            &chars[8..],
        )
    } else {
        return Err(invalid());
    };
    if year == 0 || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(invalid());
    }
    let (mut hour, mut minute, mut second) = (0, 0, 0);
    if !rest.is_empty() {
        // 分隔符为任意单个字符
        let time = &rest[1..];
        let tz_at = time
            .iter()
            .position(|c| matches!(c, 'Z' | 'z' | '+' | '-'))
            .unwrap_or(time.len());
        let (clock, tz) = time.split_at(tz_at);
        let (main, fraction) = match clock.iter().position(|c| matches!(c, '.' | ',')) {
            Some(at) => (&clock[..at], Some(&clock[at + 1..])),
            None => (clock, None),
        };
        let parts: Vec<&[char]> = if main.contains(&':') {
            main.split(|c| *c == ':').collect()
        } else {
            main.chunks(2).collect()
        };
        if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.len() != 2) {
            return Err(invalid());
        }
        hour = digits(parts[0]).ok_or_else(invalid)?;
        minute = parts
            .get(1)
            .map_or(Some(0), |p| digits(p))
            .ok_or_else(invalid)?;
        second = parts
            .get(2)
            .map_or(Some(0), |p| digits(p))
            .ok_or_else(invalid)?;
        if let Some(fraction) = fraction
            && (parts.len() != 3 || digits(fraction).is_none())
        {
            return Err(invalid());
        }
        if hour > 23 || minute > 59 || second > 59 {
            return Err(invalid());
        }
        match tz {
            [] | ['Z' | 'z'] => {}
            ['+' | '-', offset @ ..] => {
                let offset: Vec<char> = offset.iter().copied().filter(|c| *c != ':').collect();
                if !matches!(offset.len(), 2 | 4 | 6) || digits(&offset).is_none() {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    Ok(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
    ))
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `emby_query_params`：显式投影翻译为 `Fields`/`EnableImages`/`EnableUserData`；未指定投影时为空。
#[must_use]
pub fn query_params(query: Option<&MediaServerQueryOptions>) -> Vec<(String, String)> {
    let Some(query) = query.filter(|q| q.fields.is_some()) else {
        return Vec::new();
    };
    let fields = [
        (MediaServerField::Library, "ParentId"),
        (MediaServerField::OriginalTitle, "OriginalTitle"),
        (MediaServerField::Year, "ProductionYear"),
        (MediaServerField::Identity, "ProviderIds"),
        (MediaServerField::Path, "Path"),
    ]
    .iter()
    .filter(|(field, _)| query.includes(*field))
    .map(|(_, name)| *name)
    .collect::<Vec<_>>()
    .join(",");
    vec![
        ("Fields".to_owned(), fields),
        (
            "EnableImages".to_owned(),
            query.includes(MediaServerField::Images).to_string(),
        ),
        (
            "EnableUserData".to_owned(),
            query.includes(MediaServerField::UserState).to_string(),
        ),
    ]
}

/// `emby_episode_numbers`：起止集号展开为闭区间；缺少结束集号或倒序时按单集，跨度超过上限时按单集并告警。
pub fn episode_numbers(item: &Value) -> PyResult<Vec<i64>> {
    let number = get(item, "IndexNumber")?;
    if number.is_null() {
        return Ok(Vec::new());
    }
    let start = py_int(number)?;
    let end = get(item, "IndexNumberEnd")?;
    let end_number = if end.is_null() { start } else { py_int(end)? };
    let stop = start.max(end_number) + 1;
    if stop - start > EPISODE_RANGE_MAX_SPAN {
        let name = get(item, "Name").ok().filter(|v| truthy(v));
        let label = py_str(name.unwrap_or_else(|| get(item, "Id").unwrap_or(&Value::Null)));
        tracing::warn!(
            "媒体服务器分集 {label} 的集号范围异常：{start}-{}，超过单个文件 {EPISODE_RANGE_MAX_SPAN} 集上限，按单集 {start} 处理，请检查媒体服务器中该分集的结束集号",
            py_str(end)
        );
        return Ok(vec![start]);
    }
    Ok((start..stop).collect())
}

/// `emby_latest_watch_state`：是否看完与剧集/季的未看集数；未请求用户状态或字段非法时为未知。
#[must_use]
pub fn latest_watch_state(
    item: &Value,
    query: Option<&MediaServerQueryOptions>,
) -> (Option<bool>, Option<i64>) {
    if query.is_some_and(|q| !q.includes(MediaServerField::UserState)) {
        return (None, None);
    }
    let Some(Value::Object(data)) = item.get("UserData") else {
        return (None, None);
    };
    let played = match data.get("Played") {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    };
    let is_series = matches!(
        item.get("Type").and_then(Value::as_str),
        Some("Series" | "Season")
    );
    let count = if is_series {
        data.get("UnplayedItemCount")
            .and_then(|v| {
                if v.is_i64() || v.is_u64() {
                    v.as_i64()
                } else {
                    None
                }
            })
            .filter(|c| *c >= 0)
    } else {
        None
    };
    (played, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isoformat_subset() {
        assert_eq!(
            fromisoformat("2024-05-01T12:34:56.0000000Z").unwrap(),
            "2024-05-01 12:34:56"
        );
        assert_eq!(
            fromisoformat("2024-05-02T01:02:03+08:00").unwrap(),
            "2024-05-02 01:02:03"
        );
        assert_eq!(fromisoformat("2024-05-01").unwrap(), "2024-05-01 00:00:00");
        assert_eq!(
            fromisoformat("2024-05-01 08:09:10.5").unwrap(),
            "2024-05-01 08:09:10"
        );
        assert!(fromisoformat("bad-date").is_err());
        assert!(fromisoformat("2024-02-30").is_err());
    }
}
