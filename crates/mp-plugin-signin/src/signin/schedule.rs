//! 执行周期：五段 cron、间隔小时数（可带时段，如 `2.3/9-23`），或留空每天随机两次。

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, ToSpan as _, ZonedDateTime};
use mp_plugin::{PluginContext, PluginResult, Service, ServiceTrigger};
use mp_runtime::scheduler::CronTrigger;
use serde_json::{Value, json};
use tracing::error;

use crate::SigninHost;

/// 当天随机时刻的数据键；同一天重新加载时沿用。
const KEY: &str = "random_schedule";
const NAME: &str = "站点自动签到服务";
/// 随机时刻的时段与次数，相邻两次隔 120 到 360 分钟。
const HOURS: std::ops::RangeInclusive<i8> = 9..=23;
const TIMES: usize = 2;
const GAP: std::ops::RangeInclusive<usize> = 120..=360;
/// 间隔最长一年，更长的写法多半是笔误，也会超出时间的表示范围。
const LONGEST: f64 = 8760.0;

/// 给出小于参数的随机数。
type Roll<'a> = dyn Fn(usize) -> usize + Sync + 'a;

/// 定时服务，以及允许执行的时段。
#[derive(Debug, Default)]
pub(super) struct Schedule {
    pub(super) services: Vec<Service>,
    /// 几点到几点，两端都算；只有带时段的间隔才有。
    pub(super) window: Option<(i64, i64)>,
}

fn service(id: String, trigger: ServiceTrigger) -> Service {
    Service {
        id,
        name: NAME.to_owned(),
        trigger,
        timeout: None,
    }
}

fn hours(text: &str) -> Result<ServiceTrigger, String> {
    let hours: f64 = mp_config::py_strip(text)
        .parse()
        .map_err(|_| format!("间隔“{text}”不是数字"))?;
    if !(hours > 0.0 && hours <= LONGEST) {
        return Err(format!("间隔“{text}”要大于 0，不超过 {LONGEST} 小时"));
    }
    let every = SignedDuration::from_secs_f64(hours * 3600.0);
    Ok(ServiceTrigger::Interval(
        every.max(SignedDuration::from_mins(1)),
    ))
}

/// 按填写的周期得到定时服务。
fn fixed(cron: &str, zone: TimeZone) -> Result<Schedule, String> {
    let one = |trigger| vec![service("AutoSignIn".to_owned(), trigger)];
    if cron.split_whitespace().count() == 5 {
        let trigger = CronTrigger::from_crontab(cron, zone)?;
        return Ok(Schedule {
            services: one(ServiceTrigger::Crontab(trigger)),
            window: None,
        });
    }
    let parts: Vec<&str> = cron.split('/').collect();
    let [every, window] = parts[..] else {
        return Ok(Schedule {
            services: one(hours(cron)?),
            window: None,
        });
    };
    let window: Vec<Option<i64>> = window
        .split('-')
        .map(|hour| mp_config::py_strip(hour).parse().ok())
        .collect();
    // 同原插件：两端都不能是 0 点。
    let [Some(start), Some(end)] = window[..] else {
        return Err("周期格式错误".to_owned());
    };
    if start == 0 || end == 0 {
        return Err("周期格式错误，时段要写成 1 到 23 点之间".to_owned());
    }
    Ok(Schedule {
        services: one(hours(every)?),
        window: Some((start, end)),
    })
}

/// 从 `begin` 点起，每次往后隔一段随机时间；过了时段就不再往后排（原 `TimerUtils.random_scheduler`）。
fn random(day: Date, begin: i8, roll: &Roll<'_>) -> Vec<DateTime> {
    let mut at = day.at(begin, 0, 0, 0);
    let mut times = Vec::new();
    for _ in 0..TIMES {
        let minutes = GAP.start() + roll(GAP.end() - GAP.start() + 1);
        let next = at.saturating_add(i64::try_from(minutes).unwrap_or(0).minutes());
        if next.hour() > *HOURS.end() || next.hour() < at.hour() {
            break;
        }
        at = next;
        times.push(at);
    }
    times
}

/// 当天的随机时刻；至少有一个晚于现在，已经太晚时除外。
fn plan(now: &ZonedDateTime, roll: &Roll<'_>) -> Vec<DateTime> {
    let current = now.date().at(now.hour(), now.minute(), 0, 0);
    let ahead = |times: &[DateTime]| times.iter().any(|time| *time > current);
    let mut times = random(now.date(), *HOURS.start(), roll);
    if ahead(&times) || current.hour() >= *HOURS.end() {
        return times;
    }
    times = random(now.date(), current.hour().max(*HOURS.start()), roll);
    if ahead(&times) {
        return times;
    }
    vec![current.saturating_add(1.minute())]
}

/// 存下的时刻；写坏的跳过。
fn saved(plan: &Value, day: Date) -> Vec<DateTime> {
    if plan["date"] != day.to_string() {
        return Vec::new();
    }
    let part = |item: &Value, key: &str| {
        let value = item[key].as_i64()?;
        i8::try_from(value).ok()
    };
    let times = plan["times"].as_array().into_iter().flatten();
    let times = times.filter_map(|item| {
        let time = Time::new(part(item, "hour")?, part(item, "minute")?, 0, 0);
        Some(day.to_datetime(time.ok()?))
    });
    let mut times: Vec<DateTime> = times.collect();
    times.sort_unstable();
    times.dedup();
    times
}

/// 每天随机两次；当天已经排过时沿用。
async fn daily(ctx: &PluginContext, host: &dyn SigninHost) -> PluginResult<Vec<Service>> {
    let now = host.now().to_zoned_datetime(ctx.timezone());
    let stored = ctx.data(KEY).await?.unwrap_or_default();
    let mut times = saved(&stored, now.date());
    if times.is_empty() {
        times = plan(&now, &|upper| host.random(upper));
        let list: Vec<Value> = times
            .iter()
            .map(|time| json!({"hour": time.hour(), "minute": time.minute()}))
            .collect();
        let plan = json!({"date": now.date().to_string(), "times": list});
        ctx.save_data(KEY, &plan).await?;
    }
    let services = times.into_iter().map(|time| {
        let (hour, minute) = (time.hour(), time.minute());
        let fields = [("hour", hour.to_string()), ("minute", minute.to_string())];
        let fields = fields
            .each_ref()
            .map(|(name, value)| (*name, value.as_str()));
        let trigger = CronTrigger::from_fields(&fields, ctx.timezone()).expect("合法的时刻");
        let id = format!("AutoSignIn_{hour:02}_{minute:02}");
        service(id, ServiceTrigger::Daily(trigger))
    });
    Ok(services.collect())
}

impl Schedule {
    pub(super) async fn new(
        cron: &str,
        ctx: &PluginContext,
        host: &dyn SigninHost,
    ) -> PluginResult<Self> {
        if cron.is_empty() {
            let services = daily(ctx, host).await?;
            return Ok(Self {
                services,
                window: None,
            });
        }
        Ok(fixed(cron, ctx.timezone()).unwrap_or_else(|cause| {
            error!("定时任务配置错误：{cause}");
            Self::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::contract;

    fn zone() -> TimeZone {
        TimeZone::get("Asia/Shanghai").unwrap()
    }

    #[test]
    fn cycles_match_the_original() {
        let samples = &contract()["schedules"]["crons"];
        for sample in samples.as_array().unwrap() {
            let cron = mp_config::py_strip(sample["cron"].as_str().unwrap());
            let schedule = fixed(cron, zone()).unwrap_or_default();
            let services = schedule.services.iter().map(|service| {
                let (trigger, hours) = match &service.trigger {
                    ServiceTrigger::Crontab(cron) => (cron.to_string(), None),
                    ServiceTrigger::Interval(every) => {
                        ("interval".to_owned(), Some(every.as_secs_f64() / 3600.0))
                    }
                    ServiceTrigger::Daily(_) => panic!("没有随机时刻"),
                };
                json!({"id": service.id, "name": service.name, "trigger": trigger, "hours": hours})
            });
            assert_eq!(
                json!(services.collect::<Vec<_>>()),
                sample["services"],
                "{cron}"
            );
            assert_eq!(json!(schedule.window), sample["window"], "{cron}");
        }
    }

    #[test]
    fn random_times_match_the_original() {
        let times = |times: Vec<DateTime>| {
            let times = times.iter().map(|time| time.strftime("%H:%M").to_string());
            json!(times.collect::<Vec<_>>())
        };
        let samples = contract()["schedules"].clone();
        for sample in samples["plans"].as_array().unwrap() {
            let now: DateTime = sample["now"].as_str().unwrap().parse().unwrap();
            let now = now.to_zoned_datetime(zone()).unwrap();
            let number = usize::try_from(sample["random"].as_u64().unwrap()).unwrap();
            let planned = plan(&now, &|upper| number % upper);
            assert_eq!(times(planned), sample["times"], "{sample}");
        }
        let day: Date = "2026-03-05".parse().unwrap();
        for sample in samples["saved"].as_array().unwrap() {
            let mut stored = json!({"date": "2026-03-05", "times": sample["times"]});
            assert_eq!(times(saved(&stored, day)), sample["kept"], "{sample}");
            stored["date"] = json!("2026-03-04");
            assert_eq!(saved(&stored, day), []);
        }
    }

    #[test]
    fn unusable_intervals_do_not_run() {
        for cron in ["0", "-1", "nan", "inf", "9000", "0/9-23", "1/9-23-24"] {
            assert!(fixed(cron, zone()).is_err(), "{cron}");
        }
        let schedule = fixed("0.0001", zone()).unwrap();
        let ServiceTrigger::Interval(every) = schedule.services[0].trigger else {
            panic!("应为间隔");
        };
        assert_eq!(every, SignedDuration::from_mins(1));
    }
}
