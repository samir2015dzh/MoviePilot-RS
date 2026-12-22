//! 网络连通性测试与系统自检接口（工单 #93；Python `app/api/endpoints/system.py`）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /system/nettest/targets` | 令牌 | 当前的测试目标，只含编号、名称、来源地址与图标 |
//! | `GET /system/nettest` | 令牌 | 按编号（或与目标完全相同的地址）测试；`include` 与 Python 一样不起作用 |
//! | `GET /system/doctor` | 超级管理员 | 只读自检，从不修复 |
//!
//! 规则与差异见 [`mp_diagnosis::nettest`] 与 [`mp_diagnosis::doctor`]。

use std::sync::Arc;

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_auth::service::AuthService;
use mp_diagnosis::nettest::NetworkSettings;
use mp_diagnosis::nettest::catalogue::{Rule, build_rules};
use serde_json::{Value, json};

use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::system::module_states;
use crate::{AppState, catalog};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const TEST: &[Param] = &[
        Param::str("target_id"),
        Param::str("url"),
        Param::str("include"),
    ];
    vec![
        route(
            Method::GET,
            "/system/nettest/targets",
            Guard::Token,
            const { &[Param::PAGE, Param::COUNT] },
            get(targets),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/system/nettest",
            Guard::Token,
            TEST,
            get(nettest),
        ),
        route(
            Method::GET,
            "/system/doctor",
            Guard::Superuser,
            const { &[Param::bool("deep"), Param::bool("include_details")] },
            get(doctor),
        ),
    ]
}

/// 当前的测试目标与网络设置。
async fn rules(service: &Arc<AuthService>) -> Result<(Vec<Rule>, NetworkSettings), ApiError> {
    let enabled = module_states(service)
        .await?
        .into_iter()
        .filter(|module| module.active)
        .filter_map(|module| module.spec["id"].as_str().map(str::to_owned))
        .collect();
    let settings = service.settings();
    Ok((
        build_rules(&settings, catalog::app_version(), &enabled),
        NetworkSettings::from_settings(&settings),
    ))
}

/// `GET /system/nettest/targets`。
async fn targets(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let (rules, _) = rules(&state.auth()?).await?;
    let items = rules
        .iter()
        .map(Rule::target)
        .map(|target| {
            json!({
                "id": target.id,
                "name": target.name,
                "address": target.address,
                "icon": target.icon,
            })
        })
        .collect();
    let mode = CollectionMode::Optional;
    Ok(response::collection(&ctx.query, mode, items, None))
}

/// `GET /system/nettest`。
async fn nettest(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let (rules, settings) = rules(&state.auth()?).await?;
    let (target, url) = (ctx.query.str("target_id"), ctx.query.str("url"));
    let test = state.operations().network_test;
    let outcome = test.execute(&rules, &settings, target, url).await;
    let data = outcome
        .elapsed
        .map_or(Value::Null, |time| json!({ "time": time }));
    Ok(response::reply(outcome.success, &outcome.message, data))
}

/// `GET /system/doctor`。
async fn doctor(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let deep = ctx.query.bool("deep").unwrap_or(false);
    let details = ctx.query.bool("include_details").unwrap_or(true);
    let service = state.auth()?;
    let report = state.doctor(&service).run(deep).await;
    let report = report.ok_or_else(|| ApiError::internal(&"自检意外中止"))?;
    Ok(response::ok(report.to_json(details)))
}
