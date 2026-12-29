//! `/dashboard`：仪表盘（Python `app/api/endpoints/dashboard.py`）。
//!
//! - CPU、内存、系统摘要、本地存储空间：读本机（见 [`crate::sysinfo`]）；
//! - 后台服务列表与进度：读 [`mp_runtime::scheduler::Scheduler`]（`AppState` 注入）；
//! - 媒体统计：总量是各媒体服务器（或 `name` 指定的一台）的电影、剧集、分集与用户数之和，没有媒体服务器时为 0；
//!   本月新增（`*_month`）取自整理历史（`mp-history`，#45）；
//! - 整理趋势（`/dashboard/transfer`）：近 N 天每天成功整理的数量，取自整理历史（#45）；
//! - 进程列表与网络流量（#92）：只读 `/proc`，见 [`crate::procfs`]；网络流量间隔一秒采样两次；
//! - 下载器（#52）：各下载器的实时速率与累计量之和，加本地下载目录的剩余空间（按文件系统去重，
//!   `BTRFS_FSID_DEDUP` 开启时合并同一 Btrfs 文件系统的子卷）；没有下载器数据时全为 0。
//!
//! 每个接口都有 `API_TOKEN` 认证的 `…2` 版本（`?token=`），行为相同。

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_mediaserver::Statistic;
use serde_json::{Value, json};

use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::system::system_config;
use crate::{AppState, procfs};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const NAME: &[Param] = &[Param::str("name")];
    const TRANSFER: &[Param] = &[Param::int("days"), Param::PAGE, Param::COUNT];
    let admin = Guard::Superuser;
    let token = Guard::ApiToken;
    let mut routes = vec![
        route(
            Method::GET,
            "/dashboard/statistic",
            admin,
            NAME,
            get(statistic),
        ),
        route(
            Method::GET,
            "/dashboard/statistic2",
            token,
            &[],
            get(statistic),
        ),
        route(Method::GET, "/dashboard/storage", admin, &[], get(storage)),
        route(Method::GET, "/dashboard/storage2", token, &[], get(storage)),
        route(Method::GET, "/dashboard/system", admin, &[], get(system)),
        route(
            Method::GET,
            "/dashboard/downloader",
            admin,
            NAME,
            get(downloader),
        ),
        route(
            Method::GET,
            "/dashboard/downloader2",
            token,
            &[],
            get(downloader),
        ),
        route(
            Method::GET,
            "/dashboard/schedule",
            admin,
            PAGINATION,
            get(schedule),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/dashboard/schedule2",
            token,
            PAGINATION,
            get(schedule),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/dashboard/schedule/{job_id}/progress",
            admin,
            &[],
            get(schedule_progress),
        ),
        route(
            Method::GET,
            "/dashboard/schedule2/{job_id}/progress",
            token,
            &[],
            get(schedule_progress),
        ),
        route(
            Method::GET,
            "/dashboard/transfer",
            admin,
            TRANSFER,
            get(transfer),
        )
        .collection(CollectionMode::Optional),
        route(Method::GET, "/dashboard/cpu", admin, &[], get(cpu)),
        route(Method::GET, "/dashboard/cpu2", token, &[], get(cpu)),
        route(Method::GET, "/dashboard/memory", admin, &[], get(memory)),
        route(Method::GET, "/dashboard/memory2", token, &[], get(memory)),
    ];
    routes.extend(host_routes());
    routes
}

/// 进程列表与网络流量。
fn host_routes() -> [Route; 3] {
    let admin = Guard::Superuser;
    let token = Guard::ApiToken;
    [
        route(
            Method::GET,
            "/dashboard/processes",
            admin,
            PAGINATION,
            get(processes),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/dashboard/network",
            admin,
            PAGINATION,
            get(network),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/dashboard/network2",
            token,
            PAGINATION,
            get(network),
        )
        .collection(CollectionMode::Optional),
    ]
}

/// `GET /dashboard/statistic`：总量取各媒体服务器之和，本月新增取整理历史（`monthly_media_statistics`）。
async fn statistic(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let runtime = state.mediaserver(&service).await?;
    // 没有启用的媒体服务器，或没有 `name` 指定的那一台，都是缺省的空统计
    let total = runtime
        .module()
        .media_statistic(ctx.query.str("name"))
        .await
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| vec![Statistic::default()]);
    let sum =
        |field: fn(&Statistic) -> Option<i64>| -> i64 { total.iter().filter_map(field).sum() };
    let has_episodes = total.iter().any(|item| item.episode_count.is_some());
    // 先问媒体服务器再借数据库连接：对方迟迟不答时不占着连接
    let clock = state.history().clock;
    let mut conn = service.pool().acquire().await?;
    let monthly = mp_history::query::monthly_media_statistics(&mut conn, &clock)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(response::ok(json!({
        "movie_count": sum(|item| item.movie_count),
        "tv_count": sum(|item| item.tv_count),
        "episode_count": has_episodes.then(|| sum(|item| item.episode_count)),
        "user_count": sum(|item| item.user_count),
        "movie_count_month": monthly.movies,
        "tv_count_month": monthly.tv_shows,
        "episode_count_month": monthly.episodes,
    })))
}

/// `GET /dashboard/transfer`：最近 `days`（缺省或 0 时为 7）天每日整理数量。
async fn transfer(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let clock = state.history().clock;
    let days = ctx.query.int("days").filter(|d| *d != 0).unwrap_or(7);
    let mut conn = service.pool().acquire().await?;
    let rows = mp_history::query::statistic(&mut conn, &clock, days)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let items = rows.into_iter().map(|(_, count)| json!(count)).collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

fn directories(value: &Value) -> Vec<&serde_json::Map<String, Value>> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

fn str_field<'a>(item: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    item.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// 本地存储的容量：已配置的本地下载目录与本地媒体库目录所在文件系统（Python `LocalStorage.usage`）。
pub async fn local_usage(directories_value: &Value) -> (f64, f64) {
    let mut paths = Vec::new();
    let dirs = directories(directories_value);
    // 下载目录在前、媒体库目录在后，各自按优先级稳定排序。
    let mut download: Vec<_> = dirs
        .iter()
        .filter(|d| str_field(d, "download_path").is_some())
        .collect();
    download.sort_by_key(|d| d.get("priority").and_then(Value::as_i64).unwrap_or(0));
    let mut library: Vec<_> = dirs
        .iter()
        .filter(|d| str_field(d, "library_path").is_some())
        .collect();
    library.sort_by_key(|d| d.get("priority").and_then(Value::as_i64).unwrap_or(0));
    for dir in download {
        if dir.get("storage").and_then(Value::as_str) == Some("local") {
            paths.extend(str_field(dir, "download_path").map(str::to_owned));
        }
    }
    for dir in library {
        if dir.get("library_storage").and_then(Value::as_str) == Some("local") {
            paths.extend(str_field(dir, "library_path").map(str::to_owned));
        }
    }
    crate::sysinfo::space_usage_async(paths, false).await
}

/// `GET /dashboard/storage`：按存储汇总目录容量；远程存储尚未移植，不计入（等同读取失败）。
async fn storage(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let dirs = system_config(&service, "Directories").await?;
    let uses_local = directories(&dirs).iter().any(|d| {
        (str_field(d, "download_path").is_some() && str_field(d, "storage") == Some("local"))
            || (str_field(d, "library_path").is_some()
                && str_field(d, "library_storage") == Some("local"))
    });
    let (total, available) = if uses_local {
        local_usage(&dirs).await
    } else {
        (0.0, 0.0)
    };
    Ok(response::ok(json!({
        "total_storage": total,
        "used_storage": total - available,
    })))
}

/// `GET /dashboard/system`。
async fn system() -> Response {
    response::ok(json!({
        "hostname": crate::sysinfo::hostname(),
        "operating_system": crate::sysinfo::operating_system(),
        "runtime": crate::sysinfo::runtime_seconds(),
        "version": crate::catalog::app_version(),
    }))
}

/// `GET /dashboard/downloader`（`sample_downloader`）：下载器速率、累计量与本地下载目录剩余空间。
async fn downloader(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let btrfs = service.settings().btrfs_fsid_dedup;
    let helper =
        crate::routes::transfer::directory_helper(&service, mp_naming::CategoryResolver::new(None))
            .await?;
    let paths: Vec<String> = helper
        .local_download_dirs()
        .into_iter()
        .filter_map(|dir| dir.download_path.clone())
        .collect();
    let free_space = crate::sysinfo::space_usage_async(paths, btrfs).await.1;
    let runtime = state.downloader(&service).await?;
    let infos = runtime
        .downloader_info(ctx.query.str("name"))
        .await
        .unwrap_or_default();
    if infos.is_empty() {
        return Ok(response::ok(json!({
            "download_speed": 0.0,
            "upload_speed": 0.0,
            "download_size": 0.0,
            "upload_size": 0.0,
            "free_space": 0.0,
        })));
    }
    let sum = |pick: fn(&mp_downloader::DownloaderInfo) -> Option<f64>| -> f64 {
        infos.iter().map(|info| pick(info).unwrap_or(0.0)).sum()
    };
    Ok(response::ok(json!({
        "download_speed": sum(|i| i.download_speed),
        "upload_speed": sum(|i| i.upload_speed),
        "download_size": sum(|i| i.download_size),
        "upload_size": sum(|i| i.upload_size),
        "free_space": free_space,
    })))
}

/// `GET /dashboard/schedule`：后台服务列表。
async fn schedule(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let items = match state.scheduler() {
        Some(scheduler) => scheduler
            .list()
            .into_iter()
            .map(|info| serde_json::to_value(info).map_err(|e| ApiError::internal(&e)))
            .collect::<Result<Vec<_>, _>>()?,
        None => Vec::new(),
    };
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `GET /dashboard/schedule/{job_id}/progress`。
async fn schedule_progress(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    let progress = state
        .scheduler()
        .and_then(|scheduler| scheduler.get_progress(&job_id));
    match progress {
        Some(progress) => Ok(response::ok(
            serde_json::to_value(progress).map_err(|e| ApiError::internal(&e))?,
        )),
        None => Ok(response::fail("后台服务不存在")),
    }
}

/// `GET /dashboard/cpu`。
async fn cpu() -> Response {
    response::ok(json!(crate::sysinfo::cpu_percent()))
}

/// `GET /dashboard/memory`。
async fn memory() -> Response {
    response::ok(crate::sysinfo::memory())
}

/// `GET /dashboard/processes`：本机进程。
async fn processes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let root = state.operations().procfs;
    let now = state.subscriptions().clock.now();
    let items = tokio::task::spawn_blocking(move || procfs::processes(&root, now))
        .await
        .map_err(|e| ApiError::internal(&e))?
        .map_err(|e| ApiError::internal(&e))?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `GET /dashboard/network`：每秒的上行与下行字节数。
async fn network(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let runtime = state.operations();
    let sample = async || {
        let root = runtime.procfs.clone();
        tokio::task::spawn_blocking(move || procfs::traffic(&root))
            .await
            .map_err(|e| ApiError::internal(&e))?
            .map_err(|e| ApiError::internal(&e))
    };
    let before = sample().await?;
    tokio::time::sleep(runtime.network_interval).await;
    let after = sample().await?;
    let [sent, received] = procfs::difference(&before, &after);
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        vec![json!(sent), json!(received)],
        None,
    ))
}
