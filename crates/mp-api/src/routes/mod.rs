//! 业务路由（路径相对 `API_V1_STR`），每个模块用 [`crate::registry::route`] 登记。

pub mod api_docs;
pub mod auth;
pub mod authorization;
pub mod classification;
pub mod config_write;
pub mod dashboard;
pub mod database;
pub mod diagnosis;
pub mod douban;
pub mod download;
pub mod download_submit;
pub mod history;
pub mod image;
pub mod login;
pub mod mcp;
pub mod mcpkey;
pub mod media;
pub mod media_recognize;
mod media_status;
pub mod mediaserver;
pub mod message;
pub mod mfa;
pub mod operations;
pub mod placeholder;
pub mod plugin;
pub mod rule;
pub mod rule_test;
pub mod rule_write;
pub mod search;
pub mod servcookie;
pub mod settings;
pub mod site;
pub mod storage;
pub mod storage_files;
pub mod subscribe;
pub mod subscribe_activity;
pub mod subscribe_create;
pub mod subscribe_execution;
pub mod subscribe_files;
pub mod subscribe_search;
pub mod system;
pub mod tmdb;
pub mod torrent;
pub mod transfer;
pub mod transfer_ai_queue;
pub mod transfer_manual;
pub mod transfer_queue;
pub mod transfer_review;
pub mod user;
pub mod webhook;

use std::sync::OnceLock;

use crate::registry::{Route, RouteSpec};

/// 全部登记的路由（顺序即 405 时 `Allow` 取值的查找顺序）。
#[must_use]
pub fn all() -> Vec<Route> {
    [
        api_docs::routes(),
        auth::routes(),
        login::routes(),
        mfa::routes(),
        user::routes(),
        authorization::routes(),
        mcpkey::routes(),
        mcp::routes(),
        system::routes(),
        database::routes(),
        operations::routes(),
        diagnosis::routes(),
        rule_test::routes(),
        image::routes(),
        settings::routes(),
        config_write::routes(),
        dashboard::routes(),
        media::routes(),
        media_recognize::routes(),
        mediaserver::routes(),
        classification::routes(),
        // `/media/{media_id}` 是通配路径，排在其他 `/media/…` 之后，405 与重定向才会先查到固定路径。
        media::detail_routes(),
        tmdb::routes(),
        douban::routes(),
        storage::routes(),
        message::routes(),
        webhook::routes(),
        rule::routes(),
        rule_write::routes(),
        transfer::routes(),
        transfer_manual::routes(),
        transfer_queue::routes(),
        transfer_review::routes(),
        transfer_ai_queue::routes(),
        history::routes(),
        download::routes(),
        download_submit::routes(),
        site::routes(),
        subscribe::routes(),
        subscribe_activity::routes(),
        subscribe_create::routes(),
        subscribe_files::routes(),
        subscribe_execution::routes(),
        subscribe_search::routes(),
        servcookie::routes(),
        torrent::routes(),
        search::routes(),
        plugin::routes(),
        placeholder::routes(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// 官方版后来新增、接口契约（`contracts/openapi`，来源早于 v3.3.10）里没有的接口。
///
/// 不进接口文档与 `docs/api-coverage.json`，各自的测试单独核对。
pub const BEYOND_CONTRACT: &[&str] = &["DELETE /transfer/queue/all", "GET /subscribe/page"];

/// 契约里有的路由声明：[`specs`] 去掉 [`BEYOND_CONTRACT`]。
pub fn contract_specs() -> impl Iterator<Item = &'static RouteSpec> {
    specs().iter().filter(|spec| {
        !BEYOND_CONTRACT.contains(&format!("{} {}", spec.method, spec.path).as_str())
    })
}

/// 全部路由声明（不含处理函数）。
#[must_use]
pub fn specs() -> &'static [RouteSpec] {
    static SPECS: OnceLock<Vec<RouteSpec>> = OnceLock::new();
    SPECS.get_or_init(|| all().into_iter().map(|route| route.spec).collect())
}
