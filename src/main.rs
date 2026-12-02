use std::env;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use sitespeed_api::cleanup;
use sitespeed_api::handler::AppState;
use sitespeed_api::handler::result_auth::AuthConfig;
use sitespeed_api::observability;
use sitespeed_api::runner::Runner;
use sitespeed_api::runner::docker::DockerRunner;
use sitespeed_api::runner::kubernetes::KubernetesRunner;
use sitespeed_api::storage::StorageService;

#[tokio::main]
async fn main() {
    let mut obs_guard = match observability::setup() {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("Failed to initialize OpenTelemetry: {err}");
            std::process::exit(1);
        }
    };

    let storage = match StorageService::new().await {
        Ok(s) => Arc::new(s),
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize storage service");
            let _ = obs_guard.shutdown();
            std::process::exit(1);
        }
    };

    let runner = match create_runner().await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize runner");
            let _ = obs_guard.shutdown();
            std::process::exit(1);
        }
    };

    let _cleanup_handle = cleanup::start(runner.clone());

    let auth = AuthConfig::from_env();
    let state = AppState::new(storage, runner.clone(), auth);
    let app = sitespeed_api::build_app(state);

    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(error = %err, "Server failed to bind");
            let _ = runner.close().await;
            let _ = obs_guard.shutdown();
            std::process::exit(1);
        }
    };

    tracing::info!(port = port, "Server starting");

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

async fn create_runner() -> Result<Arc<dyn Runner>> {
    match env::var("RUNNER_TYPE").unwrap_or_default().as_str() {
        "kubernetes" => {
            tracing::info!("Using Kubernetes runner");
            let r = KubernetesRunner::new().await?;
            Ok(Arc::new(r))
        }
        _ => {
            tracing::info!("Using Docker runner");
            let r = DockerRunner::new().await?;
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
