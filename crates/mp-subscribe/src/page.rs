//! 订阅列表在服务端筛选、排序、分页（官方 v3.4.2 的 `GET /subscribe/page`）。
//!
//! 完成度要由多个字段推导、自定义顺序存在用户配置里，所以先取出当前用户可见的全部订阅，再筛选、排序、切片。

use std::cmp::Ordering;
use std::collections::HashMap;

use jiff::tz::TimeZone;
use mp_media::text::py_strip;
use serde_json::Value;

use crate::query::{View, parse_stored_time};

const MOVIE: &str = "电影";
const TV: &str = "电视剧";

/// 排序方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    /// 用户自己拖出来的顺序，没排过的按添加时间倒序跟在后面
    Custom,
    /// 添加时间
    #[default]
    Date,
    /// 最近更新时间
    LastUpdate,
    /// 缺失集数
    LackEpisode,
    /// 完成度
    Progress,
    /// 名称
    Name,
}

impl SortBy {
    /// 查询参数对应的排序方式，不认识的按添加时间。
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match py_strip(value).to_lowercase().as_str() {
            "custom" => Self::Custom,
            "last_update" => Self::LastUpdate,
            "lack_episode" => Self::LackEpisode,
            "progress" => Self::Progress,
            "name" => Self::Name,
            _ => Self::Date,
        }
    }
}

/// 一次分页查询的条件；文本条件为空时不限。
#[derive(Debug, Clone, Default)]
pub struct PageFilter<'a> {
    /// 媒体类型，`电影`、`电视剧` 或 `movie`、`tv`
    pub media_type: &'a str,
    /// `active`、`paused`、`pending`、`best_version`、`completed`、`subscribing` 或 `not_started`
    pub status: &'a str,
    /// 在名称、搜索词、年份、用户名与简介里查找，不区分大小写
    pub keyword: &'a str,
    /// 排序方式
    pub sort_by: SortBy,
    /// 是否升序；缺省时名称升序，其余降序。自定义顺序不受影响
    pub ascending: Option<bool>,
    /// 自定义顺序里的订阅编号
    pub order: &'a [i64],
}

/// 筛选并排序。
#[must_use]
pub fn select(views: Vec<View>, filter: &PageFilter<'_>) -> Vec<View> {
    let media_type = match py_strip(filter.media_type).to_lowercase().as_str() {
        "" | "all" => None,
        "movie" => Some(MOVIE.to_owned()),
        "tv" => Some(TV.to_owned()),
        other => Some(other.to_owned()),
    };
    let status = py_strip(filter.status).to_lowercase();
    let keyword = py_strip(filter.keyword).to_lowercase();
    let mut found: Vec<View> = views
        .into_iter()
        .filter(|view| {
            media_type
                .as_deref()
                .is_none_or(|kind| text(view, "type") == kind)
                && has_status(view, &status)
                && (keyword.is_empty() || mentions(view, &keyword))
        })
        .collect();
    sort(&mut found, filter);
    found
}

fn text<'a>(view: &'a View, name: &str) -> &'a str {
    view.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn number(view: &View, name: &str) -> i64 {
    view.get(name).and_then(Value::as_i64).unwrap_or_default()
}

fn time(view: &View, name: &str) -> i64 {
    parse_stored_time(&text(view, name).replace('/', "-"), &TimeZone::UTC)
        .map_or(0, jiff::Timestamp::as_millisecond)
}

fn mentions(view: &View, keyword: &str) -> bool {
    ["name", "keyword", "year", "username", "description"]
        .iter()
        .any(|name| text(view, name).to_lowercase().contains(keyword))
}

fn has_status(view: &View, status: &str) -> bool {
    match status {
        "" | "all" => true,
        "active" => text(view, "state") != "S",
        "paused" => text(view, "state") == "S",
        "pending" => text(view, "state") == "P",
        "best_version" => number(view, "best_version") != 0,
        _ => progress_status(view) == status,
    }
}

/// 与前端卡片同一口径的进度状态；暂停、待定的订阅和电影没有进度状态。
fn progress_status(view: &View) -> &'static str {
    if matches!(text(view, "state"), "P" | "S") || text(view, "type") == MOVIE {
        return "";
    }
    let total = number(view, "total_episode");
    if total <= 0 {
        return "not_started";
    }
    if number(view, "lack_episode") == 0 {
        return "completed";
    }
    // 起始集之前的集数也计入 `completed_episode`，不能算已经开始。
    if number(view, "completed_episode") > skipped(view).min(total) {
        "subscribing"
    } else {
        "not_started"
    }
}

/// 起始集之前跳过的集数。
fn skipped(view: &View) -> i64 {
    (number(view, "start_episode") - 1).max(0)
}

/// 已完成集数与要完成的集数；没有集数时都为 0。
fn progress(view: &View) -> (i64, i64) {
    let total = number(view, "total_episode");
    if text(view, "type") != TV || total <= 0 {
        return (0, 0);
    }
    let wanted = (total - skipped(view)).max(0);
    let completed = view
        .get("completed_episode")
        .and_then(Value::as_i64)
        .filter(|_| number(view, "best_version") != 0)
        .map_or_else(
            || {
                let lack = view.get("lack_episode").and_then(Value::as_i64);
                wanted - lack.unwrap_or(total).max(0)
            },
            |completed| completed - skipped(view),
        );
    (completed.clamp(0, wanted), wanted)
}

fn sort(views: &mut [View], filter: &PageFilter<'_>) {
    let newest_first = |a: &View, b: &View| {
        let key = |view: &View| (time(view, "date"), number(view, "id"));
        key(b).cmp(&key(a))
    };
    if filter.sort_by == SortBy::Custom {
        let places: HashMap<i64, usize> = filter
            .order
            .iter()
            .enumerate()
            .rev()
            .map(|(place, id)| (*id, place))
            .collect();
        let place = |view: &View| {
            places
                .get(&number(view, "id"))
                .copied()
                .unwrap_or(usize::MAX)
        };
        views.sort_by(|a, b| place(a).cmp(&place(b)).then_with(|| newest_first(a, b)));
        return;
    }
    let ascending = filter.ascending.unwrap_or(filter.sort_by == SortBy::Name);
    let descending = |a: &View, b: &View| {
        let by = |name: &str| number(b, name).cmp(&number(a, name));
        let first = match filter.sort_by {
            SortBy::LastUpdate => time(b, "last_update").cmp(&time(a, "last_update")),
            SortBy::LackEpisode => by("lack_episode"),
            SortBy::Progress => {
                let ((done_a, all_a), (done_b, all_b)) = (progress(a), progress(b));
                // 比较 done/all，没有集数的算 0。
                (done_b * all_a.max(1))
                    .cmp(&(done_a * all_b.max(1)))
                    .then(done_b.cmp(&done_a))
            }
            SortBy::Name => {
                let name = |view: &View| py_strip(text(view, "name")).to_lowercase();
                name(b).cmp(&name(a)).then_with(|| by("season"))
            }
            SortBy::Custom | SortBy::Date => Ordering::Equal,
        };
        if filter.sort_by == SortBy::Name {
            first.then_with(|| by("id"))
        } else {
            first.then_with(|| newest_first(a, b))
        }
    };
    views.sort_by(|a, b| {
        let order = descending(a, b);
        if ascending { order.reverse() } else { order }
    });
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{PageFilter, SortBy, select};
    use crate::query::View;

    fn views() -> Vec<View> {
        [
            json!({"id": 1, "name": "乙剧", "type": "电视剧", "state": "R", "season": 2, "username": "admin",
                   "total_episode": 10, "lack_episode": 4, "completed_episode": 6, "start_episode": 0,
                   "date": "2026-12-01 10:00:00", "last_update": "2026-12-20 10:00:00"}),
            json!({"id": 2, "name": "甲片", "type": "电影", "state": "S", "username": "user", "year": "1999",
                   "date": "2026-12-03 10:00:00", "best_version": 1}),
            // 从第 9 集开始，前 8 集不算已完成。
            json!({"id": 3, "name": "ABC", "type": "电视剧", "state": "R", "username": "admin",
                   "total_episode": 12, "lack_episode": 4, "completed_episode": 8, "start_episode": 9,
                   "date": "2026-12-02T10:00:00+08:00", "last_update": null}),
            json!({"id": 4, "name": "abd", "type": "电视剧", "state": "P", "description": "乙 的续集",
                   "total_episode": 3, "lack_episode": 0, "completed_episode": 3,
                   "date": "2026-12-02 01:00:00", "best_version": 1}),
        ]
        .into_iter()
        .map(|view| view.as_object().unwrap().clone())
        .collect()
    }

    fn ids(filter: &PageFilter<'_>) -> Vec<i64> {
        select(views(), filter)
            .iter()
            .map(|view| view["id"].as_i64().unwrap())
            .collect()
    }

    #[test]
    fn filters_narrow_the_list() {
        let status = |status| {
            ids(&PageFilter {
                status,
                ..PageFilter::default()
            })
        };
        assert_eq!(status("all"), [2, 3, 4, 1]);
        assert_eq!(status("active"), [3, 4, 1]);
        assert_eq!(status("paused"), [2]);
        assert_eq!(status("pending"), [4]);
        assert_eq!(status("best_version"), [2, 4]);
        assert_eq!(status("subscribing"), [1]);
        assert_eq!(status("not_started"), [3]);
        assert!(status("completed").is_empty());
        let kind = |media_type, keyword| {
            ids(&PageFilter {
                media_type,
                keyword,
                ..PageFilter::default()
            })
        };
        assert_eq!(kind("电影", ""), [2]);
        assert_eq!(kind("tv", ""), [3, 4, 1]);
        assert_eq!(kind("", " AB"), [3, 4]);
        assert_eq!(kind("", "乙"), [4, 1]);
        assert_eq!(kind("", "1999"), [2]);
    }

    #[test]
    fn orders_match_the_requested_field() {
        let sorted = |sort_by, ascending, order| {
            ids(&PageFilter {
                sort_by,
                ascending,
                order,
                ..PageFilter::default()
            })
        };
        assert_eq!(sorted(SortBy::Date, Some(true), &[]), [1, 4, 3, 2]);
        assert_eq!(sorted(SortBy::LastUpdate, None, &[]), [1, 2, 3, 4]);
        assert_eq!(sorted(SortBy::LackEpisode, None, &[]), [3, 1, 2, 4]);
        assert_eq!(sorted(SortBy::Progress, None, &[]), [4, 1, 2, 3]);
        assert_eq!(sorted(SortBy::Name, None, &[]), [3, 4, 1, 2]);
        assert_eq!(sorted(SortBy::Custom, None, &[4, 9, 1]), [4, 1, 2, 3]);
    }
}
