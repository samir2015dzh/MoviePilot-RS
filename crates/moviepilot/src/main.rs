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
    // 数据库接管等启动流程在后续工单接入，目前绑定端口后即视为就绪。
    health.mark_ready();

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
