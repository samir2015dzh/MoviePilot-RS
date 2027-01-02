//! MoviePilot 后端可执行文件。
//!
//! 子命令 `moviepilot fsworker` 是文件系统操作代理的子进程端（见 `mp-fsworker`），
//! 只用标准输入输出逐行交换 JSON，不初始化日志与异步运行时。
//!
//! 子命令 `moviepilot database {backup,list,verify,restore}` 管理数据库备份，见 [`database_cli`]；
//! `moviepilot doctor` 离线自检，见 [`doctor_cli`]。

mod config_reload;
mod cookiecloud;
mod database_cli;
mod doctor_cli;
mod event_delivery;
mod maintenance;
mod media_query;
mod mediaserver;
mod messages;
mod plugins;
mod precheck_cli;
mod restart;
mod search_sites;
mod signals;
mod site_data;
mod site_resources;
mod site_rss;
mod subscribe_check;
mod subscribe_events;
mod subscribe_refresh;
mod subscribe_search;
mod transfer_runtime;
mod upgrade_backup;

#[cfg(test)]
mod acceptance;
#[cfg(test)]
#[path = "../../mp-message/tests/support/mod.rs"]
mod platform;
#[cfg(test)]
#[path = "../../mp-site-access/tests/support/mod.rs"]
mod site_fakes;
#[cfg(test)]
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::ffi::OsStr;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use mp_api::messaging::Messenger;
use mp_outbox::{HandlerRegistry, OutboxDispatcher, OutboxRecovery, OutboxStore};
use mp_runtime::clock::{Clock, SystemClock};
use mp_runtime::event::EventBus;
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{
    CatalogEntry, JobFn, JobSchedule, JobSpec, Scheduler, SchedulerConfig,
};
use mp_site_access::{FlareSolverr, HttpSite, SolverSettings};
use mp_transfer_followup::outbox::HandlerIdSource as _;
use tokio::net::TcpListener;
use tracing::{error, info};

/// 停止时等待在途 Outbox 主题结束的上限（Python `stop_outbox_recovery(timeout=10.0)`）。
const OUTBOX_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 收尾结束后等待仍占着线程的任务（例如没能及时停下的文件复制）的上限；它们留待下次启动恢复，不能让进程一直不退出。
const RUNTIME_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 停止时等待在途消息与命令处理完的上限。
const INTERACTION_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// 公共定时服务（`scheduler_job`）的执行间隔：10 分钟（Python `minutes=10`）。
const SCHEDULER_JOB_INTERVAL_SECONDS: i64 = 600;
/// 下载文件整理（`transfer`）的执行间隔：5 分钟（Python `minutes=5`）。
const TRANSFER_JOB_INTERVAL_SECONDS: i64 = 300;
/// `DownloadFileDeleted` 处理器标识（Python 按 `模块.类.方法` 登记）。
const DOWNLOAD_FILE_DELETED_HANDLER: &str =
    "app.chain.download.DownloadChain.download_file_deleted";

/// 下载器：按系统配置 `Downloaders` 装配并登录各实例（配置变更时由 [`config_reload`] 重建），注入接口状态。
async fn assemble_downloader(
    db: &mp_db::PgPool,
    settings: &Arc<RwLock<mp_config::Settings>>,
    state: &mp_api::AppState,
    auth: &Arc<mp_auth::service::AuthService>,
) -> Result<mp_download::DownloaderRuntime, Box<dyn std::error::Error>> {
    let downloaders = mp_api::store::system_config(db, "Downloaders").await?;
    let settings = Arc::clone(settings);
    let downloader = mp_download::DownloaderRuntime::assemble(
        downloaders,
        Arc::new(move || {
            settings
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .torrent_tag
                .clone()
        }),
        state.recognizer(auth).parse_options(),
        mp_downloader::qbittorrent::ClientDeps::default(),
    )
    .await;
    state.set_downloader(downloader.clone());
    Ok(downloader)
}

/// 公共定时服务 `scheduler_job`：各模块的周期动作（Python `run_modules("scheduler_job")`）。目前接入 TMDB 模块
/// （识别缓存有变更时落盘）、Emby 模块（断线重连）与下载器模块（巡检连接）。
fn scheduler_job_entry(
    downloader: mp_download::DownloaderRuntime,
    mediaserver: mp_library::MediaServerRuntime,
    chain: mp_recognize::ChainHandle,
) -> CatalogEntry {
    let func = JobFn::asynchronous(move |_ctx| {
        let (downloader, mediaserver) = (downloader.clone(), mediaserver.clone());
        // 识别链可能已随配置重建，取当前的缓存。
        let tmdb_cache = chain.current().tmdb().map(|tmdb| Arc::clone(tmdb.cache()));
        async move {
            run_scheduler_job(&downloader, &mediaserver, tmdb_cache).await;
            Ok(())
        }
    });
    CatalogEntry::scheduled(
        JobSpec::new("scheduler_job", "公共定时服务", func, "module"),
        JobSchedule::Interval {
            every: jiff::SignedDuration::from_secs(SCHEDULER_JOB_INTERVAL_SECONDS),
            run_now: false,
        },
    )
}

/// `scheduler_job` 一轮：TMDB 识别缓存有变更时落盘（文件写入放到阻塞线程），再依次巡检媒体服务器与下载器的
/// 连接。
async fn run_scheduler_job(
    downloader: &mp_download::DownloaderRuntime,
    mediaserver: &mp_library::MediaServerRuntime,
    tmdb_cache: Option<Arc<mp_recognize::TmdbCache>>,
) {
    if let Some(cache) = tmdb_cache {
        let _ = tokio::task::spawn_blocking(move || cache.save(false)).await;
    }
    mediaserver.scheduler_job().await;
    downloader.scheduler_job().await;
}

/// 下载文件整理 `transfer`（#59）：同步任务（Python `TransferChain.process` 是普通函数），在阻塞线程上执行到底，
/// 不受异步任务的超时预算约束；手动触发（`/system/runscheduler?jobid=transfer`）等待本轮结束。整理工作流在定时服务
/// 之后才启动，尚未注入时本轮跳过。
fn transfer_job_entry(state: mp_api::AppState, handle: tokio::runtime::Handle) -> CatalogEntry {
    let func = JobFn::blocking(move |ctx| {
        let Some(flow) = state.transfer_flow().cloned() else {
            return Ok(());
        };
        let progress =
            move |value: f64,
                  text: &str,
                  data: Option<serde_json::Map<String, serde_json::Value>>| {
                ctx.progress(Some(value), Some(text), data.as_ref());
            };
        handle
            .block_on(flow.process_downloader(Some(&progress)))
            .map(|_| ())
            .map_err(mp_runtime::scheduler::JobFailure::error)
    });
    CatalogEntry::scheduled(
        JobSpec::new("transfer", "下载文件整理", func, "transfer")
            .with_recovery(mp_runtime::scheduler::JobRecoveryPolicy::DurableQueue),
        JobSchedule::Interval {
            every: jiff::SignedDuration::from_secs(TRANSFER_JOB_INTERVAL_SECONDS),
            run_now: false,
        },
    )
}

/// 下载源文件删除（`DownloadFileDeleted`）：从下载器删除对应任务（不含文件）并发出 `DownloadDeleted`（#59）。
///
/// 任务里还有别的视频在磁盘上时保留任务，见 [`mp_download::DownloaderRuntime::download_file_deleted`]。
fn register_download_file_deleted(
    bus: &EventBus,
    downloader: mp_download::DownloaderRuntime,
    settings: Arc<RwLock<mp_config::Settings>>,
) {
    let publisher = bus.clone();
    let handler = mp_runtime::event::EventHandler::asynchronous(
        DOWNLOAD_FILE_DELETED_HANDLER,
        move |event| {
            let downloader = downloader.clone();
            let publisher = publisher.clone();
            let data = event.event_data.clone();
            let settings = settings.read().unwrap_or_else(PoisonError::into_inner);
            let extensions = settings.rmt_mediaext.clone();
            Box::pin(async move {
                let removed = downloader.download_file_deleted(&data, &extensions).await;
                if let Some(payload) = removed {
                    publisher.post(
                        mp_runtime::event::EventType::DownloadDeleted,
                        Some(payload),
                        None,
                    );
                }
                Ok(())
            })
        },
    )
    .with_class("app.chain.download.DownloadChain");
    bus.add_listener(
        mp_runtime::event::EventType::DownloadFileDeleted,
        handler,
        None,
    );
}

/// Outbox 处理器：整理结果父主题与 webhook 投递（#48）、下载添加三主题（#56）、订阅主题（#72）与订阅入库进度（#80）。
fn outbox_handlers(
    state: &mp_api::AppState,
    db: &mp_db::PgPool,
    bus: &EventBus,
    settings_handle: &Arc<RwLock<mp_config::Settings>>,
    clock: &Arc<dyn Clock>,
    messenger: &Messenger,
) -> HandlerRegistry {
    let targets = event_delivery::Targets {
        bus: bus.clone(),
        state: state.clone(),
    };
    let known = targets.clone();
    let handler_ids: mp_download::submission::outbox::HandlerIds =
        Arc::new(move |event| known.broadcast_handler_ids(event));
    let transfer_outbox = mp_transfer_followup::TransferOutboxHandlers::new(
        Arc::new(OutboxStore::new(db.clone())),
        Arc::new(targets.clone()),
        mp_transfer_followup::outbox::webhook_config_from(Arc::clone(settings_handle)),
        Arc::new(mp_outbox::HttpWebhookTransport),
        clock.clone(),
    );
    let download_outbox = mp_download::submission::DownloadOutboxHandlers::new(
        Arc::new(OutboxStore::new(db.clone())),
        Arc::clone(&handler_ids),
        Arc::new(messenger.clone()),
        clock.clone(),
    );
    // 订阅事件与完成通知（#72）
    let subscribe_outbox = mp_subscribe::outbox::SubscribeOutboxHandlers::new(
        Arc::new(OutboxStore::new(db.clone())),
        Arc::clone(&handler_ids),
        Arc::new(messenger.clone()),
        clock.clone(),
    );
    let registry = transfer_outbox.register(HandlerRegistry::new());
    let registry = subscribe_outbox.register(download_outbox.register(registry));
    // 整理完成后的订阅入库进度（#80）
    let registry = subscribe_events::outbox(registry, bus);
    // 留给内置插件的子投递（#103）
    event_delivery::plugins(
        registry,
        state,
        bus,
        OutboxStore::new(db.clone()),
        clock.clone(),
    )
}

/// 组合单个下载提交链并注入接口状态。
async fn assemble_submitter(
    state: &mp_api::AppState,
    auth: &Arc<mp_auth::service::AuthService>,
    bus: &EventBus,
    clock: &Arc<dyn Clock>,
) -> Result<(), Box<dyn std::error::Error>> {
    let submitter = mp_api::download_submit::compose(
        state,
        auth,
        mp_api::download_submit::ComposeOptions {
            clock: clock.clone(),
            bus: Some(bus.clone()),
            messenger: state.download_messenger(),
            ..mp_api::download_submit::ComposeOptions::default()
        },
    )
    .await
    .map_err(|error| format!("组合下载提交链失败：{error:?}"))?;
    state.set_download_submitter(Arc::new(submitter)).await;
    Ok(())
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("fsworker")) {
        // 标准输出是协议通道，不能写日志；管道断开即退出。
        return match mp_fsworker::run_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("database")) {
        return database_cli::main(std::env::args_os().skip(2));
    }
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("doctor")) {
        return doctor_cli::main(std::env::args_os().skip(2));
    }
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("precheck")) {
        return precheck_cli::main(std::env::args_os().skip(2));
    }
    let _log = mp_log::init();
    log_panics();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            error!("异步运行时创建失败：{e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(RUNTIME_STOP_TIMEOUT);
    match result {
        Ok(exit) => exit.code(),
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// 程序异常（panic）也写进日志文件：默认只打印到标准错误，在日志页面里看不到。
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let place = panic.location().map(ToString::to_string);
        let reason = panic.payload_as_str().unwrap_or("未知原因");
        error!("程序异常（{}）：{reason}", place.unwrap_or_default());
        default(panic);
    }));
}

#[allow(clippy::too_many_lines)] // 组合根：按启动顺序逐项组装
async fn run() -> Result<restart::Exit, Box<dyn std::error::Error>> {
    // 最先登记停止信号：启动到一半收到的也走正常退出。
    let mut signals = signals::StopSignals::install()?;
    // 与 Python 版相同：环境变量、app.env、secrets 目录，并在加载时检查遗留的 DB_TYPE。
    let settings = mp_config::Settings::load()?;
    mp_log::apply_settings(&settings);
    let port = settings.listen_port()?;

    let health = Arc::new(mp_api::Health::default());
    let state = mp_api::AppState::new(health.clone(), &settings.api_v1_str);
    let app = mp_api::router(state.clone());
    let listener = TcpListener::bind((settings.host.as_str(), port)).await?;
    info!(
        "MoviePilot-RS {} 监听 {}，配置目录 {}",
        mp_core::VERSION,
        listener.local_addr()?,
        settings.config_path().display()
    );
    // 数据库：连接并从 Python 版接管结构版本（或全新安装），完成后才就绪；失败则退出。
    let prepared = async {
        let db = mp_db::connect(&settings).await?;
        upgrade_backup::before_upgrade(&settings, &db).await?;
        mp_db::prepare_database(&db).await?;
        // 官方版的渠道设置另存一处，读取通知渠道之前先折算过来。
        if let Some(count) = mp_message::channel_settings::import(&db).await? {
            info!("已从官方版的渠道设置导入 {count} 个通知渠道");
        }
        Ok::<_, mp_db::DbError>(db)
    };
    let db = tokio::select! {
        db = prepared => db?,
        name = signals.received() => {
            info!("数据库还没有就绪，收到 {name}，放弃启动");
            return Ok(restart::Exit::Stopped);
        }
    };
    let scheduler_config = SchedulerConfig::from_settings(&settings);
    // 媒体识别（整理命名接口与递归重命名用）：识别选项取系统配置（自定义识别词、制作组、自定义占位符、
    // 内容变体）与部署配置的媒体扩展名，变更时由 `config_reload` 重建识别链；共享识别命中计数写系统配置。
    let parse_options = mp_api::recognize::load_parse_options(&db, &settings).await?;
    let chain = mp_recognize::RecognitionChain::from_settings(
        &settings,
        mp_api::catalog::app_version(),
        parse_options,
    )
    .with_counter(Arc::new(mp_recognize::PgShareHitCounter::new(db.clone())));
    // 二级分类：已有策略配置时加载，否则迁移配置目录下的 category.yaml 或发布内置默认策略；识别结果经
    // 分类执行服务收口，TMDB 模块为其他来源的媒体补充分类事实。
    let classification = Arc::new(
        mp_classify::runtime::ClassificationRuntime::compose(
            db.clone(),
            &settings.config_path(),
            mp_classify::runtime::system_clock(),
        )
        .await?,
    );
    let chain_cell = Arc::default();
    let provider = config_reload::LiveTmdbEnrichment::new(Arc::clone(&chain_cell));
    let enrichment = mp_classify::enrichment::EnrichmentService::new(vec![Arc::new(provider)])
        .with_cache(Arc::new(
            mp_classify::enrichment::TtlEnrichmentCache::default(),
        ));
    let execution = mp_classify::execution::ClassificationExecution::new(
        classification.clone(),
        Some(enrichment),
    );
    let chain = mp_recognize::ChainHandle::from(chain.with_finalizer(Arc::new(execution.clone())));
    let _ = chain_cell.set(chain.clone());
    state.set_classification(Arc::new(mp_api::classification::Classification::new(
        classification,
        execution,
    )));
    state.set_recognizer(Arc::new(mp_api::recognize::ChainRecognizer::new(
        chain.clone(),
    )));
    // 认证服务与配置回写共用同一份配置（首次初始化会写 SUPERUSER、API_TOKEN）。
    // 认证等级取站点资源服务的缓存（服务稍后就绪，之前为 1）。
    let resources_cell: site_resources::ResourcesCell = Arc::default();
    let auth = mp_auth::service::AuthService::new(db.clone(), Arc::new(RwLock::new(settings)))
        .with_auth_level(site_resources::auth_level(&resources_cell));
    auth.backfill_superuser().await?;
    let settings_handle = Arc::clone(auth.settings_handle());
    let auth = Arc::new(auth);
    state.set_auth(auth.clone());
    // 临时目录（#110）：各服务使用之前清掉过期文件，免得和刚建好的空目录竞争。
    let (temp, days) = (auth.settings().temp_path(), auth.settings().temp_file_days);
    maintenance::clear_temp(temp, days).await;
    // 媒体查询接口（#77）：搜索、详情、TMDB 共享关系与跨来源订阅身份。
    let mapping_tasks = media_query::assemble(&state, &chain, &settings_handle);
    // 下载器与媒体服务器（#76，配置变更时重载）同时连接：有一台连不上时不多等另一台的时间。
    let (downloader, mediaserver) = tokio::join!(
        assemble_downloader(&db, &settings_handle, &state, &auth),
        mp_api::mediaserver::assemble(&auth),
    );
    let (downloader, mediaserver) = (downloader?, mediaserver?);
    state.set_mediaserver(mediaserver.clone());
    // 图片缓存（#91）：启动时在后台清理过期文件。
    let (images, days) = (state.images(&auth), auth.settings().global_image_cache_days);
    tokio::task::spawn_blocking(move || images.remove_expired(days));
    // 站点资源服务（#63）：闭源资源包辅助进程、用户认证与资源包更新。
    let resources = site_resources::assemble(&db, &settings_handle, &state, &resources_cell).await;
    if let Some(resources) = &resources {
        state.set_site_resources(resources.clone());
    }
    // 站点开着「用 FlareSolverr 打开」时用它打开页面（#70），地址每次使用时读取。
    state.set_site_browser(Arc::new(FlareSolverr::new(Arc::new(HttpSite), {
        let settings = Arc::clone(&settings_handle);
        Arc::new(move || {
            SolverSettings::from_settings(&settings.read().unwrap_or_else(PoisonError::into_inner))
        })
    })));

    // 运行时基础：事件总线、Outbox 恢复与定时服务。Outbox 派发器只认领有处理器的主题：目前登记
    // 整理结果父主题（`transfer.*`，展开事件处理器子投递与失败 webhook）、`webhook.delivery`（#48）
    // 和下载添加三主题（`download.added*`，#56：展开事件处理器、发送通知、校验下载后处理快照），
    // 以及整理完成事件中订阅入库进度（#80）与各内置插件（#103，见 `event_delivery`）的子投递，其余主题留给后续工单，不会动 Python 版留下的其他待处理消息。
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let bus = EventBus::new();
    bus.start();
    state.set_event_bus(bus.clone());
    // 消息通知（#87）：渠道、发送时段与发送队列；下面各项业务的通知都经它发送。
    let messenger = messages::assemble(&state, &auth, &bus, &clock).await?;
    register_download_file_deleted(&bus, downloader.clone(), Arc::clone(&settings_handle));
    site_rss::register(&state, &auth, &bus);
    search_sites::register(&db, &bus);
    subscribe_events::register(&state, &auth, &bus);
    let outbox = OutboxRecovery::new(OutboxDispatcher::new(
        OutboxStore::new(db.clone()),
        outbox_handlers(&state, &db, &bus, &settings_handle, &clock, &messenger),
        clock.clone(),
    ));
    // 单个下载提交链（#56）：`DownloadAdded` 提交后立即投递到事件总线。
    assemble_submitter(&state, &auth, &bus, &clock).await?;
    let scheduler = Scheduler::new(scheduler_config, clock.clone(), ProgressStore::new());
    scheduler.set_event_bus(Some(bus.clone()));
    messages::attach(&messenger, &scheduler, &bus);
    let jobs = vec![
        outbox.catalog_entry(event_delivery::ready(&state)),
        transfer_job_entry(state.clone(), tokio::runtime::Handle::current()),
        scheduler_job_entry(downloader.clone(), mediaserver.clone(), chain.clone()),
    ];
    let auto_update = settings_handle
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .auto_update_resource;
    // 资源包更新检查按当前的 `AUTO_UPDATE_RESOURCE` 决定是否登记，配置变更时随定时服务重建。
    let (job_resources, job_auth) = (resources.clone(), Arc::clone(&auth));
    scheduler.add_catalog(Arc::new(move |_config| {
        let auto_update = job_auth.settings().auto_update_resource;
        let mut jobs = jobs.clone();
        jobs.extend(site_resources::jobs(job_resources.as_ref(), auto_update));
        jobs
    }));
    // CookieCloud 站点同步（#66）：按当前配置决定是否定时执行，配置变更时重建定时任务。
    let cookiecloud =
        cookiecloud::CookieCloudJob::new(state.clone(), Arc::clone(&auth), bus.clone());
    cookiecloud.register(&scheduler);
    // 站点数据（#68）：定时刷新全部站点，站点更新后刷新它的用户数据、缓存图标并清理站点配置。
    let site_data = site_data::SiteDataJob::new(state.clone(), Arc::clone(&auth));
    site_data.register(&scheduler, &bus);
    // 媒体服务器同步（#76）：手动任务与按服务器登记的周期任务。
    let mediaserver_job = mediaserver::MediaServerJob::new(mediaserver.clone(), Arc::clone(&auth));
    mediaserver_job.register(&scheduler, &bus);
    // 订阅元数据检查（#79）：每 6 小时更新标题、图片与总集数，也可由接口手动启动。
    let subscribe_check = subscribe_check::SubscribeCheckJob::new(state.clone(), Arc::clone(&auth));
    subscribe_check.register(&scheduler);
    // 订阅搜索（#82）：定时检查、新增订阅补搜与持久队列的消费，停机由搜索的停止标志通知。
    subscribe_search::SubscribeSearchJobs::new(state.clone(), Arc::clone(&auth))
        .register(&scheduler);
    let subscribe_refresh =
        subscribe_refresh::SubscribeRefreshJob::new(state.clone(), Arc::clone(&auth));
    subscribe_refresh.register(&scheduler);
    // 数据库备份、数据表清理与缓存清理（#94）：备份与清理默认关闭计划，停机时结束在途的子进程与批次。
    let database = state.database(&auth);
    maintenance::MaintenanceJobs::new(state.clone(), Arc::clone(&auth)).register(&scheduler);
    let builtin = plugins::registrations(&plugins::Runtimes {
        state: &state,
        auth: &auth,
        downloader: &downloader,
        mediaserver: &mediaserver,
        chain: &chain,
        resources: resources.as_ref(),
    });
    // 其余配置热重载（#85）：下载器、识别与媒体来源、日志、订阅的规则组引用。
    let channel_retry = config_reload::ConfigReload {
        state: state.clone(),
        auth: Arc::clone(&auth),
        bus: bus.clone(),
        clock,
        chain,
        downloader,
        mediaserver: mediaserver_job.clone(),
    }
    .register(config_reload::RetryIntervals::default());
    // 资源搜索：站点访问、识别链、分类策略与搜索进度都取自各自的运行时。
    let search = mp_api::search::SearchRuntime::default();
    let search_stop = search.stop.clone();
    let scrapes = state.scrape_control().clone();
    state.set_search(search);
    // 内置插件（#98）：定时任务随定时服务一起登记，插件在各项业务就绪后加载。
    let level = || {
        resources
            .as_ref()
            .map(mp_resource::SiteResources::level_changes)
    };
    let plugins = plugins::assemble(
        &state,
        &auth,
        &bus,
        messenger.service(),
        &scheduler,
        level(),
        builtin,
    );
    scheduler.init().await?;
    state.set_scheduler(scheduler.clone());
    // 日志与进度的实时流共用的停止标志。
    let live_streams = state.subscriptions().stop;
    let restart = Arc::new(restart::ManagedRestart::new(|name| {
        std::env::var(name).ok()
    }));
    state.set_operations(mp_api::operations::OperationsRuntime {
        restart: Arc::clone(&restart) as _,
        ..mp_api::operations::OperationsRuntime::default()
    });
    site_resources::schedule_first_check(resources.as_ref(), auto_update, &scheduler);
    // 本地存储：磁盘操作经 `moviepilot fsworker` 子进程执行（`FS_PROXY_ENABLED` 关闭时直接访问），
    // 配置随设置热更新读取；整理进度写入定时服务的进度存储。
    let storage = Arc::new(local_storage(&settings_handle, scheduler.progress_store())?);
    state.set_storage(storage.clone());
    // 整理队列、待处理整理恢复与目录监控（含配置热重载）。
    let transfer =
        transfer_runtime::TransferRuntime::start(&state, &auth, &storage, &bus, &messenger).await?;
    // 渠道消息与命令（#88）：各项业务都就绪之后才开始接收。
    let interaction =
        mp_api::interaction::compose(&state, &auth, bus.clone(), Arc::new(SystemClock))
            .map_err(|error| error.message)?;
    health.mark_ready();
    interaction.reload(messenger.service()).await;
    interaction.announce_restart(&state, &auth);
    plugins::start(&plugins, &interaction, messenger.service(), level());

    // 带上直连地址：登录限流按客户端地址计数。
    let draining = Arc::new(tokio::sync::watch::Sender::new(false));
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        let database = Arc::clone(&database);
        let restart = Arc::clone(&restart);
        let draining = Arc::clone(&draining);
        let receiver = interaction.receiver.clone();
        async move {
            tokio::select! {
                name = signals.received() => info!("收到 {name}，开始停机"),
                () = restart.requested() => {}
            }
            signals.report_repeats();
            // 备份可能要几十分钟：立即结束 pg_dump 并清掉临时文件；清理在当前批次后结束。
            database.stop();
            draining.send_replace(true);
            // TMDB 关系查找最长三分钟，同样立即取消，等待中的请求得到 503。
            mapping_tasks.close();
            // 资源搜索与订阅搜索立即停止，未完成的订阅任务交还队列；搜索事件流可能持续几分钟，日志与进度的实时流没有尽头，同样提前结束。
            search_stop.stop();
            // 刮削一个目录可能要下载很多图片，立即中断；写到一半的文件不会留在媒体库里。
            scrapes.stop();
            live_streams.stop();
            // 停机途中不再重连通知渠道，否则会重新开始接收消息。
            channel_retry.abort();
            // 不再接收渠道消息，并向平台确认已处理的位置，重启后不会再收到同一条命令；已开始处理的在下面等待。
            receiver.stop().await;
        }
    });
    restart::serve(server.into_future(), draining, restart::DRAIN_TIMEOUT).await?;
    // 先停定时服务（不再产生新任务）与目录监控，再停整理队列，然后等在途 Outbox 主题、停下插件，再发完在途通知，最后停
    // 事件总线并关闭连接池。
    cookiecloud.stop();
    site_data.stop();
    mediaserver_job.stop();
    subscribe_check.stop();
    subscribe_refresh.stop();
    // 命令可能正在等待上面这些任务，它们停下后命令随之结束；整理与下载仍在运行，处理中的操作可以做完。
    if !interaction.drain(INTERACTION_STOP_TIMEOUT).await {
        info!("部分消息或命令未在 {INTERACTION_STOP_TIMEOUT:?} 内处理完，已取消");
    }
    scheduler.stop().await;
    database.idle().await;
    transfer.stop().await;
    if !outbox.stop(OUTBOX_STOP_TIMEOUT).await {
        info!("Outbox 后台派发未在 {OUTBOX_STOP_TIMEOUT:?} 内结束，剩余消息留待下次启动恢复");
    }
    // 插件处理完在途事件后停下；它们还可能发通知。
    plugins.stop().await;
    // 业务都停下之后再停消息服务：先发完已决定立即发送的通知。
    messenger.service().stop().await;
    bus.stop().await;
    if let Some(resources) = resources {
        resources.shutdown().await;
    }
    storage.fs().close().await;
    db.close().await;
    info!("停机完成");
    Ok(restart.exit())
}

/// 建立经文件系统隔离进程访问磁盘的本地存储。
fn local_storage(
    settings: &Arc<RwLock<mp_config::Settings>>,
    progress: &ProgressStore,
) -> std::io::Result<mp_storage::LocalStorage> {
    let handle = Arc::clone(settings);
    let fs = mp_fsworker::FsProxy::current_exe(Arc::new(move || {
        mp_fsworker::FsProxySettings::from_settings(
            &handle
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }))?;
    let handle = Arc::clone(settings);
    Ok(mp_storage::LocalStorage::new(
        Arc::new(fs),
        Arc::new(move || {
            mp_storage::LocalSettings::from_settings(
                &handle
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        }),
        progress.clone(),
        mp_storage::TransferStops::new(),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use super::run_scheduler_job;

    /// `scheduler_job` 把运行中攒下的 TMDB 识别缓存写到持久化文件（Python TMDB 模块 `scheduler_job` →
    /// `cache.save()`）；没有变更时不重写文件。
    #[tokio::test]
    async fn scheduler_job_saves_tmdb_cache() {
        let dir = std::env::temp_dir().join(format!("mp59-tmdb-{}", std::process::id()));
        let path = dir.join("recognize").join("tmdb.json");
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Arc::new(mp_recognize::TmdbCache::new(
            mp_recognize::TmdbCacheConfig {
                maxsize: 8,
                ttl: Duration::from_mins(10),
                empty_ttl: Duration::from_mins(1),
                locale: "zh".into(),
                path: Some(path.clone()),
            },
        ));
        let mut meta = mp_meta::MetaInfo::default();
        meta.media_type = mp_meta::MediaType::Movie;
        meta.year = Some("1999".into());
        meta.set_name("Fight Club");
        let info = json!({"id": 550, "media_type": "电影", "title": "搏击俱乐部",
                          "release_date": "1999-10-15"});
        cache.update(&meta, info.as_object());
        let downloader = mp_download::DownloaderRuntime::assemble(
            json!([]),
            Arc::new(String::new),
            Arc::new(mp_meta::ParseOptions::default()),
            mp_downloader::qbittorrent::ClientDeps::default(),
        )
        .await;
        let mediaserver = mp_library::MediaServerRuntime::assemble(
            json!([]),
            Arc::new(|| None),
            mp_mediaserver::emby::ClientDeps::default(),
        )
        .await;

        run_scheduler_job(&downloader, &mediaserver, Some(Arc::clone(&cache))).await;
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("缓存已落盘")).expect("JSON");
        let items = saved["items"].as_object().expect("items");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items.values().next().expect("条目")["value"]["id"],
            json!(550)
        );

        std::fs::remove_file(&path).expect("删除缓存文件");
        run_scheduler_job(&downloader, &mediaserver, Some(cache)).await;
        assert!(!path.exists(), "没有变更时不重写");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
