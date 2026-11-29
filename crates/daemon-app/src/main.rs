#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod logging;

use anyhow::Result;
use server_on_core::paths::AppPaths;
use server_on_daemon::ipc::serve;
use server_on_daemon::manager::ServiceManager;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let paths = AppPaths::local();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(logging::writer(&paths)?)
        .with_ansi(false)
        .init();
    let manager = ServiceManager::new(paths)?;
    let lifecycle_manager = manager.clone();
    tokio::spawn(async move {
        lifecycle_manager.recover().await;
        if let Err(error) = lifecycle_manager.refresh_discovery().await {
            tracing::warn!(%error, "启动时自动发现失败");
        }
        lifecycle_manager.auto_start_services().await;
        loop {
            if let Err(error) = lifecycle_manager.refresh_discovery().await {
                tracing::warn!(%error, "自动发现失败");
            }
            tokio::time::sleep(lifecycle_manager.discovery_interval()).await;
        }
    });
    let health_manager = manager.clone();
    tokio::spawn(async move {
        if let Err(error) = server_on_daemon::health::run(health_manager).await {
            tracing::warn!(%error, "健康检查任务退出");
        }
    });
    let log_manager = manager.clone();
    tokio::spawn(async move {
        let mut cleanup = tokio::time::interval(std::time::Duration::from_secs(3_600));
        cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Startup cleanup already ran in ServiceManager::new.
        cleanup.tick().await;
        loop {
            cleanup.tick().await;
            if let Err(error) = log_manager.cleanup_expired_logs() {
                tracing::warn!(%error, "定时清理过期服务日志失败");
            }
        }
    });
    serve(manager).await
}
