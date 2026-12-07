//! MoviePilot 后端可执行文件。

use std::sync::Arc;

use tokio::net::TcpListener;
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().init();

    let host = std::env::var("HOST").ok();
    let port = std::env::var("PORT").ok();
    let addr = mp_core::listen_addr(host.as_deref(), port.as_deref())?;

    let health = Arc::new(mp_api::Health::default());
    let app = mp_api::router(health.clone());
    let listener = TcpListener::bind(addr).await?;
    info!("MoviePilot-RS {} 监听 {}", mp_core::VERSION, addr);
    // 启动流程（配置、数据库接管等）在后续工单接入，目前绑定端口后即视为就绪。
    health.mark_ready();

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
