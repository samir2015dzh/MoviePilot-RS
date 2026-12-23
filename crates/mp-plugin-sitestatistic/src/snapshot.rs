//! 读取统计用的数据：各站点最近一天的读数，以及往前最多七天里最近的一次。

use std::collections::{HashMap, HashSet};

use jiff::ToSpan as _;
use jiff::civil::Date;
use mp_plugin::{PluginError, PluginResult};
use mp_site::{SiteUserDataRecord, repository};
use sqlx::PgPool;

use crate::amount;

/// 往前最多找几天。
const LOOKBACK_DAYS: i64 = 7;
/// 页面上显示三位小数 PB 时相邻两个读数的差。
const PB_STEP: f64 = 1_125_899_906_842_624.0 / 1000.0;
const MIXED_DAYS: &str = "各站点最近更新日";

/// 上传或下载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Upload,
    Download,
}

impl Flow {
    pub const BOTH: [Self; 2] = [Self::Upload, Self::Download];

    pub fn label(self) -> &'static str {
        match self {
            Self::Upload => "上传",
            Self::Download => "下载",
        }
    }

    pub fn raw(self, row: &SiteUserDataRecord) -> Option<f64> {
        match self {
            Self::Upload => row.upload,
            Self::Download => row.download,
        }
    }

    /// 取整后的字节数，没有时为 0。
    pub fn of(self, row: &SiteUserDataRecord) -> f64 {
        self.raw(row).unwrap_or(0.0).trunc()
    }
}

/// 一个站点的最近读数。
#[derive(Debug)]
pub struct Site {
    pub row: SiteUserDataRecord,
    /// 用来算增量的上一次读数。
    pub previous: Option<SiteUserDataRecord>,
}

impl Site {
    pub fn name(&self) -> &str {
        let name = self.row.name.as_deref();
        name.or(self.row.domain.as_deref()).unwrap_or_default()
    }

    pub fn day(&self) -> &str {
        self.row.updated_day.as_deref().unwrap_or_default()
    }

    /// 图表用的增量：这个方向的上一次读数大于 0 才算，增量大于 0 才有。
    pub fn increment(&self, flow: Flow) -> Option<f64> {
        let before = flow.of(self.previous.as_ref()?);
        let increment = flow.of(&self.row) - before;
        (before > 0.0 && increment > 0.0).then_some(increment)
    }

    /// 两次读数是否疑似都按三位小数的 PB 舍入过（原插件 `__get_approximate_fields`）。
    ///
    /// 库里没有记录原始单位，只能按数值判断，结果只用来提示精度。
    pub fn approximate(&self, flow: Flow) -> bool {
        let Some(previous) = self.previous.as_ref().filter(|row| valid(row)) else {
            return false;
        };
        let values = [previous, &self.row].map(|row| flow.raw(row).unwrap_or(0.0));
        values[1] >= values[0] && values.into_iter().all(on_step)
    }
}

/// 达到 1000 TiB 且正好是步长的整数倍。
fn on_step(value: f64) -> bool {
    let nearest = (value / PB_STEP).round_ties_even() * PB_STEP;
    let tolerance = f64::max(1.0, 2.0 * (value.next_up() - value));
    value >= 1000.0 * amount::TB && (value - nearest).abs() <= tolerance
}

/// 统计用的全部数据。
#[derive(Debug, Default)]
pub struct Snapshot {
    /// 图表标题里的日期；各站点不在同一天时是一句说明，没有数据时为空。
    pub day: String,
    /// 按上传量从大到小。
    pub sites: Vec<Site>,
}

fn valid(row: &SiteUserDataRecord) -> bool {
    row.err_msg.as_deref().is_none_or(str::is_empty)
}

/// 去掉用不到的明细；无穷与非数当作没有。
fn tidy(mut row: SiteUserDataRecord) -> SiteUserDataRecord {
    (row.seeding_info, row.message_unread_contents) = (None, None);
    for value in [
        &mut row.upload,
        &mut row.download,
        &mut row.ratio,
        &mut row.bonus,
        &mut row.seeding,
        &mut row.seeding_size,
    ] {
        *value = value.filter(|value| value.is_finite());
    }
    row
}

/// 从某一天的读数里找出站点 `row` 的那一条。原插件只按名称找；几个站点同名时要用自己的，不能拿别的站点来减。
fn find<'a>(
    rows: &'a [SiteUserDataRecord],
    row: &SiteUserDataRecord,
    known: &HashSet<String>,
) -> Option<&'a SiteUserDataRecord> {
    let of_another = |other: &SiteUserDataRecord| {
        other.domain != row.domain && other.domain.as_ref().is_some_and(|d| known.contains(d))
    };
    rows.iter()
        .filter(|other| other.name == row.name && !of_another(other))
        .max_by_key(|other| (other.domain == row.domain, valid(other)))
}

fn failed(error: impl std::fmt::Display) -> PluginError {
    PluginError(format!("读取站点数据失败：{error}"))
}

/// 读取启用中的站点（原插件 `__get_data`）。
pub async fn load(pool: &PgPool) -> PluginResult<Snapshot> {
    let mut db = pool.acquire().await.map_err(failed)?;
    let (mut known, mut active) = (HashSet::new(), HashSet::new());
    for site in repository::list(&mut db).await.map_err(failed)? {
        let Some(domain) = site.domain else { continue };
        if site.is_active == Some(true) {
            active.insert(domain.clone());
        }
        known.insert(domain);
    }
    let latest = repository::userdata_latest(&mut db, None).await;
    let mut latest: Vec<_> = latest
        .map_err(failed)?
        .into_iter()
        // `remove`：同一站点同一天有几条时只算最新的一条，否则合计会重复。
        .filter(|row| valid(row) && row.domain.as_ref().is_some_and(|d| active.remove(d)))
        .map(tidy)
        .collect();
    latest.sort_by(|a, b| {
        let upload = |row: &SiteUserDataRecord| row.upload.unwrap_or(0.0);
        upload(b).total_cmp(&upload(a))
    });
    let day = match latest.first() {
        None => String::new(),
        Some(first) if latest.iter().all(|r| r.updated_day == first.updated_day) => {
            first.updated_day.clone().unwrap_or_default()
        }
        Some(_) => MIXED_DAYS.to_owned(),
    };

    let mut days: HashMap<Date, Vec<SiteUserDataRecord>> = HashMap::new();
    let mut sites = Vec::with_capacity(latest.len());
    for row in latest {
        let today = row.updated_day.as_deref().and_then(|day| day.parse().ok());
        let mut previous = None;
        for back in 1..=LOOKBACK_DAYS {
            let Some(date) = today.and_then(|day: Date| day.checked_sub(back.days()).ok()) else {
                break;
            };
            if let std::collections::hash_map::Entry::Vacant(entry) = days.entry(date) {
                let rows = repository::userdata_by_date(&mut db, &date.to_string()).await;
                entry.insert(rows.map_err(failed)?.into_iter().map(tidy).collect());
            }
            let found = find(&days[&date], &row, &known);
            if let Some(found) = found.filter(|found| back == 1 || valid(found)) {
                previous = Some(found.clone());
                if valid(found) {
                    break;
                }
            }
        }
        sites.push(Site { row, previous });
    }
    Ok(Snapshot { day, sites })
}

#[cfg(test)]
mod tests;
