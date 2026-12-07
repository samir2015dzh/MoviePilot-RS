//! 与 Python 版导出的契约比对：`contracts/scheduler/triggers.json`、`contracts/events/events.json`。
//!
//! 导出脚本见 `scripts/export_runtime_contract.py`；触发器序列由 `APScheduler` 3.11 真实计算，
//! 时区覆盖 `ZoneInfo` 与 `pytz` 两条路径（结果相同）。

#![allow(clippy::too_many_lines)]

use std::path::PathBuf;

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_core::pyjson;
use mp_runtime::event::{
    ChainEventType, DURABLE_REQUIRED_EVENTS, EventKind, EventType, all_event_kinds, event_contract,
    snapshot_event_data,
};
use mp_runtime::scheduler::timer::{
    format_offset, normalize_schedule_trigger, pytz_localize, schedule_next_run_time,
    time_difference,
};
use mp_runtime::scheduler::{
    CronTrigger, ScheduleInfo, ScheduleProgress, Trigger, format_timedelta,
};
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

fn tz(name: &str) -> TimeZone {
    TimeZone::get(name).expect("时区")
}

fn ts(text: &str) -> Timestamp {
    text.parse().expect("时间")
}

/// Python `datetime.isoformat()`（在 `zone` 内）。
fn isoformat(at: Timestamp, zone: &TimeZone) -> String {
    let zoned = at.to_zoned_datetime(zone.clone());
    let micros = zoned.subsec_nanosecond() / 1000;
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!(
        "{}{fraction}{}",
        zoned.strftime("%Y-%m-%dT%H:%M:%S"),
        format_offset(zoned.offset())
    )
}

/// 连续触发时间。比较瞬时而不是文本：Python 在夏令时空档里返回“虚构”的墙上时间
/// （如纽约 `2026-03-08T02:00:00-05:00`），与 `03:00:00-04:00` 是同一瞬时。
fn sequence(trigger: &Trigger, start: Timestamp, count: usize) -> Vec<Timestamp> {
    let mut out = Vec::new();
    let (mut previous, mut now) = (None, start);
    for _ in 0..count {
        let Some(fire) = trigger.next_fire_time(previous, now) else {
            break;
        };
        out.push(fire);
        previous = Some(fire);
        now = fire;
    }
    out
}

fn instants(value: &Value) -> Vec<Timestamp> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| ts(v.as_str().unwrap()))
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn cron_sequences_match_apscheduler() {
    let doc = fixture("scheduler/triggers.json");
    for case in doc["cron"].as_array().unwrap() {
        let zone = tz(case["tz"].as_str().unwrap());
        let cron = CronTrigger::from_crontab(case["expr"].as_str().unwrap(), zone.clone()).unwrap();
        assert_eq!(cron.to_string(), case["str"].as_str().unwrap());
        let trigger = Trigger::Cron(cron);
        let count = usize::try_from(case["count"].as_u64().unwrap()).unwrap();
        let actual = sequence(&trigger, ts(case["start"].as_str().unwrap()), count);
        assert_eq!(actual, instants(&case["zoneinfo"]), "{case}");
        assert_eq!(actual, instants(&case["pytz"]), "{case}");
    }
    for case in doc["cron_fields"].as_array().unwrap() {
        let zone = tz(case["tz"].as_str().unwrap());
        let fields: Vec<(&str, &str)> = case["fields"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str().unwrap()))
            .collect();
        let cron = CronTrigger::from_fields(&fields, zone.clone()).unwrap();
        assert_eq!(cron.to_string(), case["str"].as_str().unwrap());
        let count = usize::try_from(case["count"].as_u64().unwrap()).unwrap();
        let actual = sequence(
            &Trigger::Cron(cron),
            ts(case["start"].as_str().unwrap()),
            count,
        );
        assert_eq!(actual, instants(&case["zoneinfo"]), "{case}");
    }
    for case in doc["cron_invalid"].as_array().unwrap() {
        let error = CronTrigger::from_crontab(case["expr"].as_str().unwrap(), TimeZone::UTC)
            .err()
            .unwrap_or_default();
        assert_eq!(error, case["error"].as_str().unwrap(), "{case}");
    }
}

#[test]
fn interval_and_date_triggers() {
    let doc = fixture("scheduler/triggers.json");
    for case in doc["interval"].as_array().unwrap() {
        let zone = tz(case["tz"].as_str().unwrap());
        let now = ts(case["now"].as_str().unwrap());
        let interval = SignedDuration::from_secs(case["seconds"].as_i64().unwrap());
        let trigger = Trigger::interval(interval, now);
        assert_eq!(trigger.to_string(), case["str"].as_str().unwrap());
        let answers: Vec<String> = case["queries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|query| {
                let previous = query[0].as_i64().map(|k| {
                    now.checked_add(interval.checked_mul(i32::try_from(k + 1).unwrap()).unwrap())
                        .unwrap()
                });
                let offset = SignedDuration::from_secs_f64(query[1].as_f64().unwrap());
                let fire = trigger
                    .next_fire_time(previous, now.checked_add(offset).unwrap())
                    .unwrap();
                isoformat(fire, &zone)
            })
            .collect();
        assert_eq!(answers, strings(&case["answers"]), "{case}");
    }
    // 单次触发器：只比对按调度器时区（ZoneInfo）创建的显示文本；pytz 路径的固定偏移名见 crate 文档。
    for case in doc["date"].as_array().unwrap() {
        let zone = tz(case["tz"].as_str().unwrap());
        let first = ts(case["first"].as_str().unwrap());
        let trigger = Trigger::Date(first, zone.clone());
        assert_eq!(
            isoformat(trigger.next_fire_time(None, first).unwrap(), &zone),
            case["first"]
        );
        assert_eq!(trigger.next_fire_time(Some(first), first), None);
        if case["zoneinfo"] == json!(true) {
            assert_eq!(trigger.to_string(), case["str"].as_str().unwrap());
        }
    }
}

#[test]
fn timer_utils_match_python() {
    let doc = fixture("scheduler/triggers.json");
    let now = Timestamp::now();
    for case in doc["normalize"].as_array().unwrap() {
        let result = normalize_schedule_trigger(
            case["type"].as_str().unwrap(),
            case["value"].as_str().unwrap(),
            &tz(case["tz"].as_str().unwrap()),
            case["require_future"].as_bool().unwrap_or(false),
            now,
        );
        match result {
            Ok((kind, value)) => {
                assert_eq!(json!([kind.as_str(), value]), case["result"], "{case}");
            }
            Err(error) => assert_eq!(error, case["error"].as_str().unwrap(), "{case}"),
        }
    }
    for case in doc["next_run"].as_array().unwrap() {
        let zone = tz(case["tz"].as_str().unwrap());
        let result = schedule_next_run_time(
            case["type"].as_str().unwrap(),
            case["value"].as_str().unwrap(),
            &zone,
            ts(case["now"].as_str().unwrap()),
        )
        .unwrap();
        assert_eq!(result, case["result"].as_str().map(ts), "{case}");
    }
    let base = ts(doc["time_difference"]["now"].as_str().unwrap());
    for case in doc["time_difference"]["cases"].as_array().unwrap() {
        let target = case["offset_seconds"]
            .as_f64()
            .map(|s| base.checked_add(SignedDuration::from_secs_f64(s)).unwrap());
        assert_eq!(
            time_difference(target, base),
            case["result"].as_str().unwrap(),
            "{case}"
        );
    }
    for case in doc["timedelta"].as_array().unwrap() {
        let micros = case["micros"].as_i64().unwrap();
        assert_eq!(
            format_timedelta(SignedDuration::from_micros(micros)),
            case["str"].as_str().unwrap()
        );
    }
    for case in doc["pytz_localize"].as_array().unwrap() {
        let civil: DateTime = case["civil"].as_str().unwrap().parse().unwrap();
        let at = pytz_localize(&tz(case["tz"].as_str().unwrap()), civil).unwrap();
        assert_eq!(at, ts(case["result"].as_str().unwrap()), "{case}");
    }
}

#[test]
fn dashboard_model_defaults() {
    let doc = fixture("scheduler/triggers.json");
    let info = serde_json::to_value(ScheduleInfo::default()).unwrap();
    let progress = serde_json::to_value(ScheduleProgress::default()).unwrap();
    assert_eq!(
        pyjson::dumps_default(&info),
        pyjson::dumps_default(&doc["dashboard"]["ScheduleInfo"])
    );
    assert_eq!(
        pyjson::dumps_default(&progress),
        pyjson::dumps_default(&doc["dashboard"]["ScheduleProgress"])
    );
}

#[test]
fn event_types_and_contracts_match_python() {
    let doc = fixture("events/events.json");
    let members = |items: Vec<(&str, &str, Option<&str>)>| -> Value {
        Value::Array(
            items
                .into_iter()
                .map(|(name, value, title)| json!({"name": name, "value": value, "title": title}))
                .collect(),
        )
    };
    assert_eq!(
        members(
            EventType::ALL
                .iter()
                .map(|t| (t.name(), t.value(), t.title()))
                .collect()
        ),
        doc["event_types"]
    );
    assert_eq!(
        members(
            ChainEventType::ALL
                .iter()
                .map(|t| (t.name(), t.value(), t.title()))
                .collect()
        ),
        doc["chain_event_types"]
    );
    let contracts: Vec<Value> = all_event_kinds()
        .iter()
        .map(|kind| {
            let c = event_contract(kind).unwrap();
            json!({
                "event_type": kind.value(),
                "event_name": c.event_name,
                "payload_model": c.payload_model,
                "payload_contract": c.payload_contract,
                "mode": c.mode,
                "visibility": c.visibility.as_str(),
                "delivery": c.delivery.as_str(),
                "error_behavior": c.error_behavior.as_str(),
                "ordering": c.ordering,
                "input_model": c.input_model,
                "output_model": c.output_model,
                "schema_version": c.schema_version,
                "payload_mode": c.payload_mode.as_str(),
                "validation_mode": c.validation_mode.as_str(),
                "sensitive_fields": c.sensitive_fields,
                "legacy_reason": c.legacy_reason,
            })
        })
        .collect();
    assert_eq!(Value::Array(contracts), doc["contracts"]);
    assert_eq!(doc["meta"]["count"], json!(all_event_kinds().len()));

    let durable: Vec<&str> = DURABLE_REQUIRED_EVENTS.iter().map(|t| t.value()).collect();
    let expected: Vec<&str> = doc["durable_event_topics"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(durable, expected);

    for case in doc["normalize"].as_array().unwrap() {
        let kind = EventKind::normalize(case["input"].as_str().unwrap());
        let label = match kind {
            EventKind::Broadcast(_) => "EventType",
            EventKind::Chain(_) => "ChainEventType",
            EventKind::Custom(_) => "str",
        };
        assert_eq!(label, case["kind"].as_str().unwrap());
        assert_eq!(kind.value(), case["value"].as_str().unwrap());
    }
    for case in doc["snapshots"].as_array().unwrap() {
        let kind = EventKind::normalize(case["event_type"].as_str().unwrap());
        let snapshot = snapshot_event_data(&kind, &Value::Null);
        assert_eq!(json!(snapshot.known), case["known"]);
        assert_eq!(json!(snapshot.schema_version), case["schema_version"]);
        assert_eq!(json!(snapshot.payload_mode), case["payload_mode"]);
        assert_eq!(json!(snapshot.validation_mode), case["validation_mode"]);
    }
}
