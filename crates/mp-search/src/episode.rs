//! 剧集编号的显示规则（Python `app/domain/episode.py`）。

pub use mp_download::records::format_ranges;

/// 把集号压缩为逗号分隔的数字区间（`1-3,5`）；先升序排序，空列表为空串。
#[must_use]
pub fn compact_numbers(numbers: &[i64]) -> String {
    let mut sorted = numbers.to_vec();
    sorted.sort_unstable();
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for number in sorted {
        match ranges.last_mut() {
            Some((_, end)) if end.checked_add(1) == Some(number) => *end = number,
            _ => ranges.push((number, number)),
        }
    }
    ranges
        .iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}
