use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use sitespeed_api::cleanup;
use sitespeed_api::config::{AppConfig, RunnerType};
use sitespeed_api::handler::AppState;
use sitespeed_api::observability;
use sitespeed_api::runner::Runner;
use sitespeed_api::runner::docker::DockerRunner;
use sitespeed_api::runner::kubernetes::KubernetesRunner;
use sitespeed_api::storage::StorageService;

#[tokio::main]
async fn main() {
    let cfg = AppConfig::from_env();

    let mut obs_guard = match observability::setup(&cfg.observability) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("Failed to initialize OpenTelemetry: {err}");
            std::process::exit(1);
        }
    };

    let storage = match StorageService::new(&cfg.storage).await {
        Ok(s) => Arc::new(s),
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize storage service");
            let _ = obs_guard.shutdown();
            std::process::exit(1);
        }
    };

    let runner = match create_runner(&cfg).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize runner");
            let _ = obs_guard.shutdown();
            std::process::exit(1);
        }
    };

    let _cleanup_handle = cleanup::start(runner.clone());

    let state = AppState::new(storage, runner.clone(), cfg.auth);
    let app = sitespeed_api::build_app(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(error = %err, "Server failed to bind");
            let _ = runner.close().await;
            let _ = obs_guard.shutdown();
            std::process::exit(1);
        }
    };

    tracing::info!(port = cfg.port, "Server starting");

    let serve_result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;

    if let Err(err) = serve_result {
        tracing::error!(error = %err, "Server failed");
    }

    let _ = runner.close().await;
    if let Err(err) = obs_guard.shutdown() {
        tracing::error!(error = %err, "Failed to shutdown OpenTelemetry");
    }
}

async fn create_runner(cfg: &AppConfig) -> Result<Arc<dyn Runner>> {
    match cfg.runner_type {
        RunnerType::Kubernetes => {
            tracing::info!("Using Kubernetes runner");
            let r = KubernetesRunner::new(&cfg.runner).await?;
            Ok(Arc::new(r))
        }
        RunnerType::Docker => {
            tracing::info!("Using Docker runner");
            let r = DockerRunner::new(&cfg.runner).await?;
            r.ensure_image().await?;
            Ok(Arc::new(r))
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
