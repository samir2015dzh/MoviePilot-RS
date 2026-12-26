//! 站点仓储、域名规则与本地流控的契约回放（工单 #60）。
//!
//! `contracts/site/` 由 `scripts/export_site_contract.py` 在 Python 版上导出：
//!
//! - `domain.json`：站点键（`site_domain`，含多级域名例外）、`extract_domain`、`host_label` 与地址规范化，逐例比较。
//! - `throttle.json`：`RequestRateLimiter` 在注入单调时钟下的操作序列，以及 `_site_key`、`_request_delay`
//!   （含超过 60 秒等待上限的限流说明，墙上时钟固定）与 `defer_site_request` 的序列，逐步比较。
//! - `repository.json`：在临时库上执行真实 `SiteOper`、`TransactionalSiteRepository`、`SessionSiteRepository`
//!   与 `site_request_config` 的操作序列；这里用相同种子与固定时钟执行对应的 Rust 函数，逐步比较返回值，
//!   场景结束后比较四张表全部列的 `::text` 原文（`Site.lst_mod_date` 的导入时默认值写成 `<import-time>`）。
//!
//! 仓储部分需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines, clippy::float_cmp)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_site::error::SiteError;
use mp_site::repository::{self, SiteFilter, SiteMutation};
use mp_site::throttle::{
    MonotonicClock, RequestRateLimiter, SiteRateConfig, defer_site_request, request_delay,
    site_request_config, site_request_cooldown,
};
use mp_site::{SiteIconRecord, SiteRecord, SiteStatisticRecord, SiteUserDataRecord, domain};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::TestDb;

const IMPORT_TIME: &str = "<import-time>";
const TABLES: [&str; 4] = ["site", "siteuserdata", "siteicon", "sitestatistic"];

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/site")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn shanghai() -> TimeZone {
    TimeZone::get("Asia/Shanghai").unwrap()
}

fn local_text(parts: &Value, format: &str) -> String {
    let p: Vec<i16> = parts
        .as_array()
        .unwrap()
        .iter()
        .map(|v| i16::try_from(v.as_i64().unwrap()).unwrap())
        .collect();
    DateTime::new(
        p[0],
        i8::try_from(p[1]).unwrap(),
        i8::try_from(p[2]).unwrap(),
        i8::try_from(p[3]).unwrap(),
        i8::try_from(p[4]).unwrap(),
        i8::try_from(p[5]).unwrap(),
        0,
    )
    .unwrap()
    .strftime(format)
    .to_string()
}

// ---------------------------------------------------------------------------
// 域名规则
// ---------------------------------------------------------------------------

fn outcome<T: Into<Value>>(result: Result<T, mp_torrent::pyurl::UrlError>) -> Value {
    match result {
        Ok(value) => json!({"value": value.into()}),
        Err(error) => json!({"error": "ValueError", "message": error.0}),
    }
}

#[test]
fn domain_rules() {
    let contract = load("domain.json");
    for case in contract["cases"].as_array().unwrap() {
        let input = case["input"].as_str();
        assert_eq!(
            outcome(domain::site_domain(input)),
            case["site_domain"],
            "site_domain {input:?}"
        );
        assert_eq!(
            outcome(domain::extract_domain(input)),
            case["extract_domain"],
            "extract_domain {input:?}"
        );
        let Some(input) = input else { continue };
        let label = match domain::host_label(input) {
            Ok(Some(label)) => json!({"value": label}),
            Ok(None) => json!({"error": "IndexError", "message": "list index out of range"}),
            Err(error) => json!({"error": "ValueError", "message": error.0}),
        };
        assert_eq!(label, case["host_label"], "host_label {input:?}");
        assert_eq!(
            outcome(domain::normalize_site_url(input)),
            case["normalize_url"],
            "normalize_url {input:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 流控
// ---------------------------------------------------------------------------

struct FakeClock(Mutex<f64>);

impl MonotonicClock for FakeClock {
    fn now(&self) -> f64 {
        *self.0.lock().unwrap()
    }
}

fn rate_config(raw: &Value) -> SiteRateConfig {
    SiteRateConfig {
        id: raw["id"].as_i64(),
        domain: raw["domain"].as_str().map(str::to_owned),
        limit_seconds: raw["limit_seconds"].as_i64(),
        limit_interval: raw["limit_interval"].as_i64(),
        limit_count: raw["limit_count"].as_i64(),
    }
}

#[test]
fn throttle_sequences() {
    let contract = load("throttle.json");
    let clock = Arc::new(FakeClock(Mutex::new(1000.0)));
    let limiter = RequestRateLimiter::new(clock.clone());
    for (index, step) in contract["limiter"].as_array().unwrap().iter().enumerate() {
        let s = step["step"].as_array().unwrap();
        let result = match s[0].as_str().unwrap() {
            "advance" => {
                *clock.0.lock().unwrap() += s[1].as_f64().unwrap();
                Value::Null
            }
            "acquire" => {
                let (delay, reason) = limiter.acquire(
                    s[1].as_str().unwrap(),
                    s[2].as_f64().unwrap(),
                    s[3].as_f64().unwrap(),
                    usize::try_from(s[4].as_u64().unwrap()).unwrap(),
                );
                json!([delay, reason])
            }
            "defer" => {
                limiter.defer(
                    s[1].as_str().unwrap(),
                    s[2].as_f64().unwrap(),
                    s[3].as_str().unwrap(),
                );
                Value::Null
            }
            _ => json!(limiter.cooldown(s[1].as_str().unwrap())),
        };
        assert_eq!(result, step["result"], "limiter step {index}: {step}");
    }

    let tz = shanghai();
    let now = DateTime::strptime(
        "%Y-%m-%d %H:%M:%S",
        local_text(&contract["fixed_local"], "%Y-%m-%d %H:%M:%S"),
    )
    .unwrap()
    .to_zoned_datetime(tz.clone())
    .unwrap()
    .timestamp();
    let limiter = RequestRateLimiter::new(clock.clone());
    for (index, step) in contract["site"].as_array().unwrap().iter().enumerate() {
        let s = step["step"].as_array().unwrap();
        let result = match s[0].as_str().unwrap() {
            "advance" => {
                *clock.0.lock().unwrap() += s[1].as_f64().unwrap();
                Value::Null
            }
            "key" => json!(rate_config(&s[1]).key()),
            "request" => match request_delay(&limiter, &rate_config(&s[1]), now, &tz) {
                Ok(delay) => json!({"delay": delay}),
                Err(message) => {
                    json!({"error": "RateLimitExceededException", "message": message})
                }
            },
            "defer" => {
                defer_site_request(&limiter, &rate_config(&s[1]), s[2].as_str().unwrap());
                Value::Null
            }
            _ => json!(site_request_cooldown(&limiter, &rate_config(&s[1]))),
        };
        assert_eq!(result, step["result"], "site step {index}: {step}");
    }
}

// ---------------------------------------------------------------------------
// 仓储
// ---------------------------------------------------------------------------

fn site_snapshot(site: &SiteRecord) -> Value {
    json!({
        "id": site.id, "name": site.name, "url": site.url, "domain": site.domain, "pri": site.pri,
        "rss": site.rss, "cookie": site.cookie, "ua": site.ua, "apikey": site.apikey, "token": site.token,
        "proxy": site.proxy, "filter": site.filter, "render": site.render, "public": site.public,
        "note": site.note.clone().unwrap_or(Value::Null), "limit_interval": site.limit_interval,
        "limit_count": site.limit_count, "limit_seconds": site.limit_seconds, "timeout": site.timeout,
        "is_active": site.is_active, "lst_mod_date": site.lst_mod_date, "downloader": site.downloader,
    })
}

fn userdata_snapshot(u: &SiteUserDataRecord) -> Value {
    json!({
        "id": u.id, "domain": u.domain, "name": u.name, "username": u.username, "userid": u.userid,
        "user_level": u.user_level, "join_at": u.join_at, "bonus": u.bonus, "upload": u.upload,
        "download": u.download, "ratio": u.ratio, "seeding": u.seeding, "leeching": u.leeching,
        "seeding_size": u.seeding_size, "leeching_size": u.leeching_size,
        "seeding_info": u.seeding_info.clone().unwrap_or(Value::Null), "message_unread": u.message_unread,
        "message_unread_contents": u.message_unread_contents.clone().unwrap_or(Value::Null),
        "err_msg": u.err_msg, "updated_day": u.updated_day, "updated_time": u.updated_time,
    })
}

fn icon_snapshot(i: &SiteIconRecord) -> Value {
    json!({"id": i.id, "name": i.name, "url": i.url, "domain": i.domain, "base64": i.base64})
}

fn statistic_snapshot(s: &SiteStatisticRecord) -> Value {
    json!({
        "id": s.id, "domain": s.domain, "success": s.success, "fail": s.fail, "seconds": s.seconds,
        "lst_state": s.lst_state, "lst_mod_date": s.lst_mod_date, "note": s.note.clone().unwrap_or(Value::Null),
    })
}

fn sites(items: &[SiteRecord]) -> Value {
    Value::Array(items.iter().map(site_snapshot).collect())
}

fn userdatas(items: &[SiteUserDataRecord]) -> Value {
    Value::Array(items.iter().map(userdata_snapshot).collect())
}

fn mutation(values: &Value) -> Result<SiteMutation, SiteError> {
    SiteMutation::new(
        values
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    )
}

fn filter(args: &Value) -> SiteFilter {
    let list = |key: &str| {
        args.get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().map(Clone::clone).collect::<Vec<_>>())
    };
    SiteFilter {
        is_active: args.get("is_active").and_then(Value::as_bool),
        name: args.get("name").and_then(Value::as_str).map(str::to_owned),
        site_ids: list("site_ids").map(|v| v.iter().map(|x| x.as_i64().unwrap()).collect()),
        domains: list("domains")
            .map(|v| v.iter().map(|x| x.as_str().unwrap().to_owned()).collect()),
    }
}

fn window(args: &Value) -> Option<(i64, i64)> {
    match (args.get("page"), args.get("count")) {
        (Some(p), Some(c)) => Some((p.as_i64().unwrap(), c.as_i64().unwrap())),
        _ => None,
    }
}

fn error_value(error: &SiteError) -> Value {
    match error {
        SiteError::DomainConflict => {
            json!({"error": "SiteDomainConflictError", "message": "站点已存在"})
        }
        SiteError::UnknownField(_) => json!({"error": "ValueError", "message": error.to_string()}),
        other => json!({"error": "Other", "message": other.to_string()}),
    }
}

async fn execute(
    pool: &PgPool,
    slots: &mut HashMap<String, SiteRecord>,
    name: &str,
    args: &Value,
) -> Result<Value, SiteError> {
    let mut conn = pool.acquire().await?;
    let conn = &mut *conn;
    let s = |key: &str| args[key].as_str().unwrap().to_owned();
    let id = |key: &str| args[key].as_i64().unwrap();
    Ok(match name {
        "mutation" => {
            let m = mutation(&args["values"])?;
            Value::Object(m.values().iter().cloned().collect::<Map<_, _>>())
        }
        "add" => {
            let m = mutation(&args["values"])?;
            let mut tx = pool.begin().await?;
            match repository::insert(&mut tx, &m, IMPORT_TIME).await {
                Ok(_) => {
                    tx.commit().await?;
                    json!({"success": true, "message": "新增站点成功"})
                }
                Err(SiteError::DomainConflict) => {
                    json!({"success": false, "message": "站点已存在"})
                }
                Err(e) => return Err(e),
            }
        }
        "create" => {
            let m = mutation(&args["values"])?;
            let mut tx = pool.begin().await?;
            repository::insert(&mut tx, &m, IMPORT_TIME).await?;
            tx.commit().await?;
            Value::Null
        }
        "update" => {
            let m = mutation(&args["values"])?;
            let mut tx = pool.begin().await?;
            let found = repository::update(&mut tx, id("site_id"), &m).await?;
            let result = if found {
                repository::get(&mut tx, id("site_id"))
                    .await?
                    .as_ref()
                    .map(site_snapshot)
            } else {
                None
            };
            tx.commit().await?;
            result.unwrap_or(Value::Null)
        }
        "stage_update" => {
            let m = mutation(&args["values"])?;
            let mut tx = pool.begin().await?;
            let found = repository::update(&mut tx, id("site_id"), &m).await?;
            tx.commit().await?;
            json!(found)
        }
        "delete" => {
            repository::delete(conn, id("site_id")).await?;
            Value::Null
        }
        "priorities" => {
            let items: Vec<(i64, i64)> = args["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p[0].as_i64().unwrap(), p[1].as_i64().unwrap()))
                .collect();
            let mut tx = pool.begin().await?;
            repository::update_priorities(&mut tx, &items).await?;
            tx.commit().await?;
            Value::Null
        }
        "reset" => {
            repository::reset(conn).await?;
            Value::Null
        }
        "get" => repository::get(conn, id("site_id"))
            .await?
            .as_ref()
            .map_or(Value::Null, site_snapshot),
        "get_by_domain" => repository::get_by_domain(conn, &s("domain"))
            .await?
            .as_ref()
            .map_or(Value::Null, site_snapshot),
        "get_by_name" => repository::get_by_name(conn, &s("name"))
            .await?
            .as_ref()
            .map_or(Value::Null, site_snapshot),
        "list" => {
            let mut items = repository::list(conn).await?;
            items.sort_by_key(|s| s.id);
            sites(&items)
        }
        "list_active" => {
            let mut items = repository::list_active(conn).await?;
            items.sort_by_key(|s| s.id);
            sites(&items)
        }
        "list_ordered" => {
            sites(&repository::list_ordered(conn, &filter(args), window(args)).await?)
        }
        "count_sites" => json!(repository::count_sites(conn, &filter(args)).await?),
        "domains_by_ids" => {
            let ids: Vec<i64> = args["ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap())
                .collect();
            let mut domains = repository::get_domains_by_ids(conn, &ids).await?;
            domains.sort();
            json!(domains)
        }
        "update_cookie" => {
            let (success, message) =
                repository::update_cookie(conn, &s("domain"), &s("cookie")).await?;
            json!({"success": success, "message": message})
        }
        "update_rss" => {
            let (success, message) = repository::update_rss(conn, &s("domain"), &s("rss")).await?;
            json!({"success": success, "message": message})
        }
        "snapshot" => {
            let site = repository::get(conn, id("site_id")).await?.unwrap();
            let value = site_snapshot(&site);
            slots.insert(s("slot"), site);
            value
        }
        "update_rss_if_unchanged" => {
            let expected = slots[&s("slot")].clone();
            let (success, message) =
                repository::update_rss_if_unchanged(conn, &expected, &s("rss")).await?;
            json!({"success": success, "message": message})
        }
        "sql" => {
            sqlx::query(sqlx::AssertSqlSafe(s("sql")))
                .execute(conn)
                .await?;
            Value::Null
        }
        "update_userdata" => {
            let (success, message) = repository::update_userdata(
                conn,
                &s("domain"),
                &s("name"),
                args["payload"].as_object().unwrap(),
                &local_text(&args["now"], "%Y-%m-%d"),
                &local_text(&args["now"], "%H:%M:%S"),
            )
            .await?;
            json!({"success": success, "message": message})
        }
        "userdata_by_domain" => userdatas(
            &repository::userdata_by_domain(
                conn,
                &s("domain"),
                args.get("workdate").and_then(Value::as_str),
                window(args),
            )
            .await?,
        ),
        "count_userdata" => json!(
            repository::count_userdata_by_domain(
                conn,
                &s("domain"),
                args.get("workdate").and_then(Value::as_str)
            )
            .await?
        ),
        "userdata_latest" => userdatas(&repository::userdata_latest(conn, window(args)).await?),
        "count_userdata_latest" => json!(repository::count_userdata_latest(conn).await?),
        "userdata_by_date" => {
            let mut items = repository::userdata_by_date(conn, &s("date")).await?;
            items.sort_by_key(|u| u.id);
            userdatas(&items)
        }
        "delete_userdata_before" => {
            json!(repository::delete_userdata_before(conn, &s("before_day"), id("limit")).await?)
        }
        "icon" => repository::icon_by_domain(conn, &s("domain"))
            .await?
            .as_ref()
            .map_or(Value::Null, icon_snapshot),
        "update_icon" => json!(
            repository::update_icon(conn, &s("name"), &s("domain"), &s("url"), &s("base64"))
                .await?
        ),
        "statistic" => repository::statistic_by_domain(conn, &s("domain"))
            .await?
            .as_ref()
            .map_or(Value::Null, statistic_snapshot),
        "list_statistics" => Value::Array(
            repository::list_statistics(conn, window(args))
                .await?
                .iter()
                .map(statistic_snapshot)
                .collect(),
        ),
        "count_statistics" => json!(repository::count_statistics(conn).await?),
        "success" => {
            repository::record_success(
                conn,
                &s("domain"),
                args["seconds"].as_i64(),
                &local_text(&args["now"], "%Y-%m-%d %H:%M:%S"),
            )
            .await?;
            Value::Null
        }
        "fail" => {
            repository::record_fail(
                conn,
                &s("domain"),
                &local_text(&args["now"], "%Y-%m-%d %H:%M:%S"),
            )
            .await?;
            Value::Null
        }
        "site_request_config" => {
            let config = site_request_config(
                pool,
                args["url"].as_str().unwrap(),
                args["site_id"].as_i64(),
            )
            .await?;
            json!({
                "id": config.id, "domain": config.domain, "limit_seconds": config.limit_seconds,
                "limit_interval": config.limit_interval, "limit_count": config.limit_count,
            })
        }
        other => panic!("未知操作 {other}"),
    })
}

async fn tables(pool: &PgPool) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let columns: Vec<String> = support::contract_columns(pool, table).await;
        let select = columns
            .iter()
            .map(|c| format!("{c}::text AS {c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {select} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        let rows: Vec<Value> = rows
            .iter()
            .map(|row| {
                Value::Object(
                    columns
                        .iter()
                        .map(|c| {
                            (
                                c.clone(),
                                json!(row.try_get::<Option<String>, _>(c.as_str()).unwrap()),
                            )
                        })
                        .collect(),
                )
            })
            .collect();
        out.insert(table.to_owned(), Value::Array(rows));
    }
    Value::Object(out)
}

/// 比较时只看与 Python 相同的键（`site_request_config` 未命中时 Python 只返回主键与域名）。
fn matches(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Object(a), Value::Object(b)) => {
            b.iter()
                .all(|(k, v)| a.get(k).is_some_and(|x| matches(x, v)))
                && a.iter().all(|(k, v)| b.contains_key(k) || v.is_null())
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| matches(x, y))
        }
        _ => actual == expected,
    }
}

#[tokio::test]
async fn repository_scenarios() {
    let contract = load("repository.json");
    let db = TestDb::create("site_repository").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        for table in TABLES {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "TRUNCATE {table} RESTART IDENTITY"
            )))
            .execute(&pool)
            .await
            .unwrap();
        }
        for statement in scenario["seed"].as_array().unwrap() {
            sqlx::query(sqlx::AssertSqlSafe(statement.as_str().unwrap().to_owned()))
                .execute(&pool)
                .await
                .unwrap();
        }
        let mut slots = HashMap::new();
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let op = step["op"].as_str().unwrap();
            let actual = match execute(&pool, &mut slots, op, &step["args"]).await {
                Ok(value) => json!({"value": value}),
                Err(error) => error_value(&error),
            };
            assert!(
                matches(&actual, &step["result"]),
                "{name} 第 {index} 步 {op} {}\n实际 {actual}\n期望 {}",
                step["args"],
                step["result"]
            );
        }
        let actual = tables(&pool).await;
        assert_eq!(actual, scenario["tables"], "{name} 表快照");
    }
}

/// 平均响应时间只按保留下来的最近 10 次计算。
#[tokio::test]
async fn average_seconds_cover_the_kept_samples() {
    let db = TestDb::create("site_average_seconds").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    for minute in 10..25 {
        let now = format!("2026-12-01 10:{minute}:00");
        repository::record_success(&mut conn, "example.org", Some(4), &now)
            .await
            .unwrap();
    }
    let record = repository::statistic_by_domain(&mut conn, "example.org")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.seconds, Some(4));
}
