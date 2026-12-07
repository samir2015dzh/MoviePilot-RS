//! MoviePilot 后端可执行文件。

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use tokio::net::TcpListener;
use tracing::{error, info};

#[tokio::main]
async fn main() -> ExitCode {
    let _log = mp_log::init();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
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
    let db = mp_db::connect(&settings).await?;
    mp_db::prepare_database(&db).await?;
    // 认证服务与配置回写共用同一份配置（首次初始化会写 SUPERUSER、API_TOKEN）。
    let auth = mp_auth::service::AuthService::new(db.clone(), Arc::new(RwLock::new(settings)));
    auth.backfill_superuser().await?;
    state.set_auth(Arc::new(auth));
    health.mark_ready();

    // 带上直连地址：登录限流按客户端地址计数。
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    db.close().await;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
