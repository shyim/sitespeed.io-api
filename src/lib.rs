pub mod cleanup;
pub mod config;
pub mod handler;
pub mod middleware;
pub mod models;
pub mod observability;
pub mod runner;
pub mod storage;
pub mod zip_util;

use axum::Router;
use axum::middleware::from_fn;

use crate::handler::AppState;

/// Builds the full production Axum router including compression, panic
/// recovery, request logging, and OpenTelemetry HTTP tracing.
pub fn build_app(state: AppState) -> Router {
    handler::build_api_router(state)
        .layer(middleware::compression_layer())
        .layer(middleware::recover_layer())
        .layer(from_fn(middleware::trace_and_log_middleware))
}
