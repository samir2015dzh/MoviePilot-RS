//! 共享识别词在全局识别词里的那一段：哪些行是插件写的，更新时怎样换掉。
//!
//! 全局识别词（系统配置 `CustomIdentifiers`）是一个数组，所有者手写的与插件写的混在一起。插件写的一段以标记行开头，
//! 上次写了哪些行另存在插件数据里。只有“标记行之后、并且与上次写的对得上”的行才会被换掉，其余都当作手写。

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// 去掉行尾的回车：同一行在不同来源里只差换行写法时算同一行。
pub(crate) fn key(line: &str) -> &str {
    line.trim_end_matches('\r')
}

pub(crate) fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// 识别时会执行的行：不是空行，也不是注释。
fn is_rule(line: &str) -> bool {
    !is_blank(line) && !line.starts_with('#')
}

/// 插件写入的一段开头的标记行；分身用自己的标识，各管各的一段。
pub(crate) fn marker(instance_id: &str) -> String {
    format!("{MARKER_HEAD}{instance_id}{MARKER_TAIL}")
}

const MARKER_HEAD: &str = "#========以下识别词由 ";
const MARKER_TAIL: &str = " 插件添加========#";

/// 是不是某个实例的标记行；别人分享的词表可能是整份导出的，会带着标记行。
pub(crate) fn is_marker(line: &str) -> bool {
    let line = line.trim();
    line.starts_with(MARKER_HEAD) && line.ends_with(MARKER_TAIL)
}

/// 更新后的结果。
#[derive(Debug, PartialEq)]
pub(crate) struct Replaced {
    /// 新的全局识别词。
    pub(crate) list: Vec<Value>,
    /// 这次写入的行（不含标记行），下次据此认出自己写的。
    pub(crate) written: Vec<String>,
    /// 标记行之后当作手写保留下来的行数。
    pub(crate) kept: usize,
}

/// 标记行之后哪些是插件写的。`evidence` 是上次写入的行；同一行写过几次就最多认几次。
///
/// 空行没有内容可以辨认，只认紧跟在自己的行后面的。
fn claim(after: &[Value], evidence: &[String]) -> Vec<bool> {
    let mut left: HashMap<&str, usize> = HashMap::new();
    for line in evidence {
        *left.entry(key(line)).or_default() += 1;
    }
    let mut previous = true;
    after
        .iter()
        .map(|item| {
            let line = item.as_str();
            let count = line.and_then(|line| left.get_mut(key(line)));
            previous = match (line, count) {
                (Some(line), Some(count)) if *count > 0 && (previous || !is_blank(line)) => {
                    *count -= 1;
                    true
                }
                _ => false,
            };
            previous
        })
        .collect()
}

/// 用 `fetched` 换掉上次写入的一段，手写的行不增、不减、不改，相互次序与相对这一段的位置也不变。
///
/// `written` 是上次写入的行；没有记录（刚从 Python 版切换过来）时，标记行之后只有与 `fetched` 相同的才认作插件写的。
/// 手写里已经有的识别词不再写一遍，否则集数偏移会算两次。
pub(crate) fn replace(
    current: Vec<Value>,
    marker: &str,
    written: Option<&[String]>,
    fetched: &[String],
) -> Replaced {
    let at = current
        .iter()
        .position(|item| item.as_str().is_some_and(|line| line.trim() == marker));
    let mut list = current;
    // 没有标记行时，不管记录里有什么，全部当作手写：所有者删掉标记就是把这些行收归自己。
    let after = at.map_or_else(Vec::new, |at| {
        let after = list.split_off(at + 1);
        list.truncate(at);
        after
    });
    let claimed = claim(&after, written.unwrap_or(fetched));

    let owned = after.iter().zip(&claimed).filter(|(_, mine)| !**mine);
    let handwritten: HashSet<&str> = list
        .iter()
        .chain(owned.map(|(item, _)| item))
        .filter_map(Value::as_str)
        .map(key)
        .collect();
    let fresh: Vec<String> = fetched
        .iter()
        .filter(|line| !(is_marker(line) || is_rule(line) && handwritten.contains(key(line))))
        .cloned()
        .collect();
    let kept = claimed.iter().filter(|mine| !**mine).count();

    list.push(Value::from(marker));
    // 夹在段里的手写行跟在它前面那一行后面，前一行这次没有了就再往前找；段后面的仍在段后面。
    let mut places: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, line) in fresh.iter().enumerate() {
        places.entry(key(line)).or_default().push(index);
    }
    let end = claimed
        .iter()
        .rposition(|mine| *mine)
        .map_or(0, |last| last + 1);
    let mut next = 0;
    for (index, (item, mine)) in after.iter().zip(claimed).enumerate() {
        if index == end {
            list.extend(fresh[next..].iter().map(|line| Value::from(line.as_str())));
            next = fresh.len();
        }
        if !mine {
            list.push(item.clone());
        } else if let Some(line) = item.as_str().filter(|line| !is_blank(line))
            && let Some(found) = places.get(key(line))
            && let Some(&place) = found.get(found.partition_point(|place| *place < next))
        {
            list.extend(
                fresh[next..=place]
                    .iter()
                    .map(|line| Value::from(line.as_str())),
            );
            next = place + 1;
        }
    }
    list.extend(fresh[next..].iter().map(|line| Value::from(line.as_str())));
    Replaced {
        list,
        written: fresh,
        kept,
    }
}

#[cfg(test)]
mod tests;
