//! MoviePilot 后端可执行文件。

use std::process::ExitCode;
use std::sync::Arc;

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
    let app = mp_api::router(health.clone());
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
    health.mark_ready();

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    db.close().await;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
