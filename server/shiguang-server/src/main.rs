use anyhow::Result;
use shiguang_server::build_app;
use shiguang_server::config::ServerConfig;
use std::net::SocketAddr;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("shiguang-server {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "shiguang_server=info,tower_http=warn".into()),
        )
        .init();

    let cfg = ServerConfig::from_env()?;
    let workers = cfg.workers;

    // 显式限制 Tokio worker 线程数，显著降低空闲内存占用
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let bind = cfg.bind.clone();
        let bootstrap_preview: String = cfg.bootstrap_token.chars().take(10).collect();
        let (app, state) = build_app(cfg, true)?;
        let addr: SocketAddr = bind.parse()?;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(
            "拾光服务端已启动 http://{} (server_id={}, workers={}, bootstrap={}...)",
            addr,
            state.store.server_id(),
            workers,
            bootstrap_preview
        );
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await?;
        Ok(())
    })
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("收到退出信号，正在优雅关闭拾光服务端...");
}
