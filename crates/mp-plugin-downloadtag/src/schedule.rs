//! 按配置给出定时服务（Python `get_service`）。

use jiff::SignedDuration;
use jiff::tz::TimeZone;
use mp_plugin::{Service, ServiceTrigger};
use mp_runtime::scheduler::CronTrigger;
use tracing::error;

use crate::config::{Config, INTERVAL_CRON, INTERVAL_FIXED, UNIT_HOURS};

/// 清理未使用的标签。
pub(crate) const CLEAN_SERVICE: &str = "DeleteUnusedTags";
/// 补全标签与分类。
const BACKFILL_SERVICE: &str = "DownloadSiteTag";
pub(crate) const BACKFILL_NAME: &str = "补全下载历史的标签与分类";
/// 固定间隔的上限，避免超出时间类型的范围。
const MAX_HOURS: i64 = 24 * 365;

/// 定时服务；cron 写错时记日志，只少这一个。
#[must_use]
pub fn services(config: &Config, timezone: TimeZone) -> Vec<Service> {
    let clean = config.clean_tags.then(|| Service {
        id: CLEAN_SERVICE.to_owned(),
        name: "删除下载器中未被使用的标签".to_owned(),
        trigger: ServiceTrigger::Interval(SignedDuration::from_mins(5)),
        timeout: None,
    });
    let backfill = backfill_trigger(config, timezone).map(|trigger| Service {
        id: BACKFILL_SERVICE.to_owned(),
        name: BACKFILL_NAME.to_owned(),
        trigger,
        timeout: None,
    });
    clean.into_iter().chain(backfill).collect()
}

fn backfill_trigger(config: &Config, timezone: TimeZone) -> Option<ServiceTrigger> {
    match config.interval.as_str() {
        INTERVAL_CRON => match CronTrigger::from_crontab(&config.interval_cron, timezone) {
            Ok(cron) => Some(ServiceTrigger::Crontab(cron)),
            Err(cause) => {
                error!("计划任务设置 {} 无效：{cause}", config.interval_cron);
                None
            }
        },
        INTERVAL_FIXED => {
            let every = if config.interval_unit == UNIT_HOURS {
                SignedDuration::from_hours(config.interval_time.clamp(1, MAX_HOURS))
            } else {
                SignedDuration::from_mins(config.interval_time.clamp(5, MAX_HOURS * 60))
            };
            Some(ServiceTrigger::Interval(every))
        }
        _ => None,
    }
}
