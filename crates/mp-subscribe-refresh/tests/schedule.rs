//! 每日时间片与站点排程的契约回放（工单 #81），以及预留间隔与多日预算。
//!
//! `contracts/subscribe_refresh/schedule.json` 由 `scripts/export_subscribe_refresh_contract.py` 在 Python 版
//! `RefreshPolicy` 与 `RefreshSchedule` 上导出，时刻与计数按数值相等比较。

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_subscribe_refresh::schedule::{MIN_INTERVAL, RefreshPolicy, RefreshSchedule, SiteResult};
use serde_json::{Value, json};

const OK: SiteResult<'static> = SiteResult {
    status: "success",
    attempted: true,
    retry_after: 0.0,
};
const FAILED: SiteResult<'static> = SiteResult {
    status: "failed",
    ..OK
};

fn contract() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_refresh/schedule.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[allow(clippy::cast_possible_truncation)]
fn at(value: &Value) -> Timestamp {
    let micros = (value.as_f64().unwrap() * 1e6).round() as i64;
    Timestamp::from_microsecond(micros).unwrap()
}

fn policy(tz: &Value) -> RefreshPolicy {
    RefreshPolicy::new(TimeZone::get(tz.as_str().unwrap()).unwrap())
}

/// 数值统一成浮点数后再比较。
fn plain(value: &Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64()),
        Value::Array(items) => items.iter().map(plain).collect(),
        Value::Object(items) => {
            let mut items: Vec<_> = items.iter().map(|(k, v)| (k.clone(), plain(v))).collect();
            items.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(items.into_iter().collect())
        }
        other => other.clone(),
    }
}

#[test]
fn daily_slots_match_python() {
    let contract = contract();
    let seed = contract["seed"].as_str().unwrap();
    for case in contract["slots"].as_array().unwrap() {
        let mut policy = policy(&case["tz"]);
        let count = |name: &str| {
            case["policy"][name]
                .as_u64()
                .map(|n| u32::try_from(n).unwrap())
        };
        policy.daily_count = count("daily_count").unwrap_or(policy.daily_count);
        policy.night_count = count("night_count").unwrap_or(policy.night_count);
        let day = case["day"].as_str().unwrap().parse().unwrap();
        let slots = policy.slots(day, seed, case["site_id"].as_i64().unwrap());
        assert_eq!(json!(slots), plain(&case["slots"]), "{} {day}", case["tz"]);
    }
}

#[test]
fn damaged_snapshots_restore_like_python() {
    let contract = contract();
    for case in contract["restored"].as_array().unwrap() {
        let schedule =
            RefreshSchedule::new(policy(&json!("Asia/Shanghai")), Some(&case["snapshot"]));
        let restored = Value::Object(schedule.snapshot());
        assert_eq!(
            plain(&restored),
            plain(&case["restored"]),
            "{}",
            case["snapshot"]
        );
        assert_eq!(json!(schedule.next_due()), case["next_due"]);
    }
    // 没有快照、旧版或整体损坏时重建，各自生成新的随机盐
    let seeds: BTreeSet<String> = [
        None,
        Some(json!({"version": 2, "seed": "old"})),
        Some(json!([1])),
    ]
    .iter()
    .map(|raw| {
        let schedule = RefreshSchedule::new(policy(&json!("UTC")), raw.as_ref());
        let snapshot = schedule.snapshot();
        assert_eq!(snapshot["sites"], json!({}));
        snapshot["seed"].as_str().unwrap().to_owned()
    })
    .collect();
    assert_eq!(seeds.len(), 3);
    assert!(seeds.iter().all(|seed| seed.len() == 32));
}

#[test]
fn schedules_match_python() {
    let contract = contract();
    let empty = json!({"version": 1, "seed": contract["seed"], "sites": {}});
    let mut steps = 0;
    for run in contract["runs"].as_array().unwrap() {
        let name = run["name"].as_str().unwrap();
        let mut schedule = RefreshSchedule::new(policy(&run["tz"]), Some(&empty));
        for (index, step) in run["steps"].as_array().unwrap().iter().enumerate() {
            let op = &step["op"];
            let id = || op[1].as_i64().unwrap();
            let result = match op[0].as_str().unwrap() {
                "due" => {
                    let ids = op[1].as_array().unwrap().iter();
                    let ids = ids.map(|id| id.as_i64().unwrap()).collect();
                    json!(schedule.due(&ids, at(&op[2])))
                }
                "finish" => {
                    let fact = &op[3];
                    let result = SiteResult {
                        status: fact["status"].as_str().unwrap_or("failed"),
                        attempted: fact["attempted"].as_bool().unwrap_or(true),
                        retry_after: fact["retry_after"].as_f64().unwrap_or(0.0),
                    };
                    schedule.finish(id(), at(&op[2]), result, at(&op[4]));
                    Value::Null
                }
                "matching_due" => json!(schedule.matching_due(at(&op[1]))),
                "matched" => {
                    schedule.matched(at(&op[1]));
                    Value::Null
                }
                "window" => json!(schedule.window(id(), at(&op[2]))),
                "restart" => {
                    let saved = Value::Object(schedule.snapshot()).to_string();
                    let saved = serde_json::from_str(&saved).unwrap();
                    schedule = RefreshSchedule::new(policy(&run["tz"]), Some(&saved));
                    Value::Null
                }
                other => panic!("未知操作 {other}"),
            };
            let at = format!("{name}#{index} {op}");
            assert_eq!(plain(&result), plain(&step["result"]), "{at}");
            let snapshot = Value::Object(schedule.snapshot());
            assert_eq!(plain(&snapshot), plain(&step["snapshot"]), "{at}");
            assert_eq!(json!(schedule.next_due()), step["next_due"], "{at}");
            steps += 1;
        }
    }
    assert!(steps > 900);
}

/// 每两分钟检查一次，连续多日（含夏令时切换）：正常站点每天不超过 36 次、间隔不短于 20 分钟；一直失败的站点按冷却减少
/// 访问且不影响其他站点。每隔几小时重启一次，结果相同。
#[test]
fn daily_budget_holds_across_days_and_restarts() {
    for (tz, start) in [
        ("Asia/Shanghai", "2026-12-10T00:00:00Z"),
        ("America/New_York", "2026-03-07T12:00:00Z"),
        ("America/New_York", "2026-10-31T11:00:00Z"),
    ] {
        let mut schedule = RefreshSchedule::new(policy(&json!(tz)), None);
        let start: Timestamp = start.parse().unwrap();
        let mut visits: [Vec<i64>; 2] = [Vec::new(), Vec::new()];
        for minute in (0..3 * 24 * 60).step_by(2) {
            let now = start + jiff::SignedDuration::from_mins(minute);
            if minute % 190 == 0 {
                let saved = Value::Object(schedule.snapshot());
                schedule = RefreshSchedule::new(policy(&json!(tz)), Some(&saved));
            }
            for site in schedule.due(&BTreeSet::from([1, 2]), now) {
                schedule.reserve(site, now);
                let done = now + jiff::SignedDuration::from_secs(20);
                schedule.finish(site, now, if site == 1 { OK } else { FAILED }, done);
                visits[usize::from(site == 2)].push(now.as_second());
            }
        }
        let [healthy, failing] = visits;
        // 按当地 7 点起的排程日计数，首日多一次新站点的首次检查
        let zone = TimeZone::get(tz).unwrap();
        let mut days: BTreeMap<_, usize> = BTreeMap::new();
        for second in &healthy {
            let at = Timestamp::from_second(*second).unwrap();
            let local = zone.to_datetime(at) - jiff::Span::new().hours(7);
            *days.entry(local.date()).or_default() += 1;
        }
        let counts: Vec<_> = days.into_values().collect();
        assert!((35..=37).contains(&counts[0]), "{tz} {counts:?}");
        assert_eq!(counts[1], 36, "{tz} {counts:?}");
        assert!((35..=36).contains(&counts[2]), "{tz} {counts:?}");
        assert!(
            (20..=12 * 3 + 6).contains(&failing.len()),
            "{tz} {}",
            failing.len()
        );
        for visits in [&healthy, &failing] {
            assert!(visits.windows(2).all(|pair| pair[1] - pair[0] >= 1200));
        }
        assert!(
            healthy.windows(2).all(|pair| pair[1] - pair[0] <= 4 * 3600),
            "{tz}"
        );
    }
}

/// 派发后预留最短间隔：请求途中退出，重启后不会马上再访问同一站点；其他站点不受影响。
#[test]
fn reserved_sites_wait_after_a_crash() {
    let start: Timestamp = "2026-12-10T04:00:00Z".parse().unwrap();
    let sites = BTreeSet::from([1, 2]);
    let mut schedule = RefreshSchedule::new(policy(&json!("Asia/Shanghai")), None);
    schedule.due(&sites, start);
    let now = start + jiff::SignedDuration::from_secs(301);
    assert_eq!(schedule.due(&sites, now).len(), 2);
    schedule.reserve(1, now);
    let saved = Value::Object(schedule.snapshot());
    let mut schedule = RefreshSchedule::new(policy(&json!("Asia/Shanghai")), Some(&saved));
    assert_eq!(schedule.due(&sites, now), [2]);
    #[allow(clippy::cast_possible_truncation)]
    let wait = jiff::SignedDuration::from_secs(MIN_INTERVAL as i64);
    assert_eq!(
        schedule.due(&sites, now + wait - jiff::SignedDuration::from_secs(1)),
        [2]
    );
    assert!(schedule.due(&sites, now + wait).contains(&1));
    // 时间片没有被消耗，健康事实也不变
    let state = schedule.state(1).unwrap();
    assert_eq!((state.failures, state.slot.to_bits()), (0, 0));
}
