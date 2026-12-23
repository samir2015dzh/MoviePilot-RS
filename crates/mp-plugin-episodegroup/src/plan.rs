//! 库里的分集与剧集组的对应：只决定哪一集写什么，不访问网络。
//!
//! 对应不上、有两种以上说法的都不写，原因写进 [`Plan::notes`]。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use mp_downloader::pyfmt::{py_str, truthy};
use regex::Regex;
use serde_json::{Map, Value};

static SEASON_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9A-Za-z])[Ss]([0-9]{1,2})[ ._-]?[Ee]([0-9]{1,4})(?:[^0-9]|$)")
        .unwrap_or_else(|_| unreachable!())
});
static SEASON_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|/)(?:Season|Saison|Staffel)[ ._-]?([0-9]{1,3})(?:/|$)")
        .unwrap_or_else(|_| unreachable!())
});
/// 文件名里紧跟在集号后面的另一个集号：`E02`、`-E02`、`-02`。
static MORE_EPISODES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[ ._-]?[Ee]|-)([0-9]{1,4})(?:[^0-9A-Za-z]|[Ee][0-9]|$)")
        .unwrap_or_else(|_| unreachable!())
});
/// 一个文件里最多这么多集；再多的当作认错了。
const LONGEST_FILE: i64 = 30;

/// 库里的一集。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Slot {
    /// 一个条目。
    Item(String),
    /// 几集合在一个文件里，标题写哪一集的都不对。
    Merged,
}

/// 库里各季的分集：季号 → 集号 → 条目。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Library {
    seasons: BTreeMap<i64, BTreeMap<i64, Slot>>,
}

/// 从路径读出的季号、集号，以及同一个文件里的最后一集。
fn from_path(path: &str) -> (Option<i64>, Option<i64>, Option<i64>) {
    let path = path.replace('\\', "/");
    let name = path.rsplit('/').next().unwrap_or_default();
    let number = |text: &str| text.parse::<i64>().ok();
    if let Some(found) = SEASON_EPISODE.captures(name) {
        let (season, episode) = (number(&found[1]), number(&found[2]));
        let rest = found.get(2).map_or("", |last| &name[last.end()..]);
        let last = MORE_EPISODES.captures(rest);
        return (season, episode, last.and_then(|last| number(&last[1])));
    }
    let folder = SEASON_FOLDER.captures(&path);
    (folder.and_then(|found| number(&found[1])), None, None)
}

impl Library {
    /// 按季集归类（Python `_build_group_buckets`）：文件名里的季集号优先于 Emby 记录的；同一集有几个条目时只用第一个。
    #[must_use]
    pub fn new(items: &[Map<String, Value>]) -> Self {
        let mut library = Self::default();
        for item in items {
            library.add(item);
        }
        library
    }

    fn add(&mut self, item: &Map<String, Value>) {
        // 没有文件的占位条目
        if item.get("LocationType").and_then(Value::as_str) == Some("Virtual") {
            return;
        }
        let path = item.get("Path").and_then(Value::as_str).unwrap_or_default();
        let recorded = |key: &str| item.get(key).and_then(Value::as_i64);
        let (season, episode, last) = from_path(path);
        let season = season.or_else(|| recorded("ParentIndexNumber"));
        let number = episode.or_else(|| recorded("IndexNumber"));
        let (Some(season), Some(number)) = (season, number) else {
            return;
        };
        let id = item.get("Id").filter(|id| truthy(id)).map(py_str);
        let Some(id) = id.filter(|_| season >= 0 && number >= 0) else {
            return;
        };
        let last = last.or_else(|| recorded("IndexNumberEnd"));
        let episodes = self.seasons.entry(season).or_default();
        match last.filter(|last| *last != number) {
            Some(last) => {
                let end = if (number..number + LONGEST_FILE).contains(&last) {
                    last
                } else {
                    number
                };
                for number in number..=end {
                    episodes.entry(number).or_insert(Slot::Merged);
                }
            }
            None => {
                let slot = episodes.entry(number).or_insert(Slot::Merged);
                if *slot == Slot::Merged {
                    *slot = Slot::Item(id);
                }
            }
        }
    }

    /// 没有可以对应的分集。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seasons.is_empty()
    }
}

/// 剧集组里的一集。
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    /// TMDB 分集编号。
    id: Value,
    /// 标题，空的不写。
    pub name: String,
    /// 简介，空的不写。
    pub overview: String,
    /// 评分，没有时为 0。
    pub rating: f64,
    /// 分集图。
    pub still: Option<String>,
}

/// 剧集组里的一季。
#[derive(Debug, Clone, PartialEq)]
struct Season {
    number: i64,
    episodes: Vec<Episode>,
    /// 列表次序与各集的 `order` 是否一致。
    ordered: bool,
}

/// 一个剧集组。
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    name: String,
    seasons: Vec<Season>,
}

fn episode(value: &Value) -> Episode {
    let text = |key: &str| {
        let text = value.get(key).and_then(Value::as_str).unwrap_or_default();
        text.trim().to_owned()
    };
    Episode {
        id: value.get("id").cloned().unwrap_or_default(),
        name: text("name"),
        overview: text("overview"),
        rating: value
            .get("vote_average")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
        still: Some(text("still_path")).filter(|path| !path.is_empty()),
    }
}

impl Group {
    /// 从 TMDB 的内容读出；没有季号或没有分集的季不要。
    #[must_use]
    pub fn new(name: &str, seasons: &[Value]) -> Self {
        let seasons = seasons.iter().filter_map(|season| {
            let number = season.get("order").and_then(Value::as_i64)?;
            let list = season.get("episodes").and_then(Value::as_array)?;
            let orders: Vec<i64> = list
                .iter()
                .filter_map(|item| item.get("order").and_then(Value::as_i64))
                .collect();
            (!list.is_empty()).then(|| Season {
                number,
                episodes: list.iter().map(episode).collect(),
                ordered: orders.is_sorted_by(|a, b| a < b),
            })
        });
        Self {
            name: name.to_owned(),
            seasons: seasons.collect(),
        }
    }
}

/// 一次写入：库里的一集与要写的内容。
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// 季号。
    pub season: i64,
    /// 集号。
    pub number: i64,
    /// 条目编号。
    pub item: String,
    /// 要写的内容。
    pub episode: Episode,
}

/// 写什么，以及哪些没有写、为什么。
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// 按季集排好的写入。
    pub writes: Vec<Assignment>,
    /// 给用户看的说明。
    pub notes: Vec<String>,
}

/// 第一集在库里的集号（0 或 1）；`Err` 是不能对应的原因。
fn first_number(episodes: &BTreeMap<i64, Slot>, count: usize, manual: bool) -> Result<i64, String> {
    let (Some((&first, _)), Some((&last, _))) =
        (episodes.first_key_value(), episodes.last_key_value())
    else {
        return Err("库里没有分集".to_owned());
    };
    let total = i64::try_from(count).unwrap_or(i64::MAX);
    let held = episodes.len();
    let continuous = i64::try_from(held).ok() == Some(last - first + 1);
    if first <= 1 && continuous && held == count {
        return Ok(first);
    }
    if !manual {
        return Err(if held == count {
            format!("集号是 {first} 到 {last}，不是从头连续的，不自动对应")
        } else {
            format!("库里有 {held} 集，剧集组里有 {count} 集，不自动对应")
        });
    }
    // 没有第 0 集时从 1 数；有第 0 集、最后一集又正好是剧集组的集数时，第 0 集是剧集组以外的特别篇。
    if first >= 1 || last == total {
        return Ok(1);
    }
    Err("库里有第 0 集，集数又对不上，分不清剧集组的第一集是第 0 集还是第 1 集".to_owned())
}

/// 把一季写满：缺的集跳过，其余不错位。
fn assign(
    number: i64,
    episodes: &BTreeMap<i64, Slot>,
    season: &Season,
    first: i64,
    plan: &mut Plan,
) {
    for (&held, slot) in episodes {
        let index = usize::try_from(held - first).ok();
        let Some(episode) = index.and_then(|index| season.episodes.get(index)) else {
            let count = season.episodes.len();
            plan.notes.push(format!(
                "第 {number} 季第 {held} 集不在剧集组里（共 {count} 集），跳过"
            ));
            continue;
        };
        match slot {
            Slot::Merged => plan.notes.push(format!(
                "第 {number} 季第 {held} 集与别的集在同一个文件里，跳过"
            )),
            Slot::Item(item) => plan.writes.push(Assignment {
                season: number,
                number: held,
                item: item.clone(),
                episode: episode.clone(),
            }),
        }
    }
}

/// 决定写什么。`manual` 表示剧集组是用户指定的，`groups` 里只有这一个。
#[must_use]
pub fn plan(library: &Library, groups: &[Group], manual: bool) -> Plan {
    let mut plan = Plan::default();
    let mut chosen: BTreeMap<i64, (&Season, i64)> = BTreeMap::new();
    for (&number, episodes) in &library.seasons {
        let mut candidates: Vec<(&Group, &Season, i64)> = Vec::new();
        let mut reasons: Vec<String> = Vec::new();
        for group in groups {
            let found: Vec<&Season> = group
                .seasons
                .iter()
                .filter(|season| season.number == number)
                .collect();
            let checked = match found.as_slice() {
                [] => continue,
                [season] if !season.ordered => Err("分集的次序对不上".to_owned()),
                [season] => first_number(episodes, season.episodes.len(), manual)
                    .map(|first| (*season, first)),
                _ => Err(format!("有 {} 个第 {number} 季", found.len())),
            };
            match checked {
                Ok((season, first)) => candidates.push((group, season, first)),
                Err(reason) => {
                    reasons.push(format!("第 {number} 季与剧集组“{}”：{reason}", group.name));
                }
            }
        }
        let ids = |season: &Season| -> Vec<Value> {
            season.episodes.iter().map(|item| item.id.clone()).collect()
        };
        let Some((group, season, first)) = candidates.first().copied() else {
            plan.notes.append(&mut reasons);
            continue;
        };
        if let Some((other, ..)) = candidates
            .iter()
            .find(|(_, other, _)| ids(other) != ids(season))
        {
            plan.notes.push(format!(
                "第 {number} 季与剧集组“{}”“{}”都对得上，但分集不同，不自动写，请到数据页选择剧集组",
                group.name, other.name
            ));
            continue;
        }
        chosen.insert(number, (season, first));
    }
    // 同一集不能写到两季里：至少有一季是错的。
    let mut used: HashMap<String, BTreeSet<i64>> = HashMap::new();
    for (&number, (season, _)) in &chosen {
        for item in season.episodes.iter().filter(|item| !item.id.is_null()) {
            used.entry(item.id.to_string()).or_default().insert(number);
        }
    }
    let twice: BTreeSet<i64> = used
        .into_values()
        .filter(|seasons| seasons.len() > 1)
        .flatten()
        .collect();
    for (number, (season, first)) in chosen {
        if twice.contains(&number) {
            plan.notes.push(format!(
                "第 {number} 季里有分集也被分到了别的季，不写，请到数据页选择剧集组"
            ));
            continue;
        }
        assign(number, &library.seasons[&number], season, first, &mut plan);
    }
    plan
}

#[cfg(test)]
mod tests;
