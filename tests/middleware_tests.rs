mod common;

use axum::Router;
use axum::http::StatusCode;
use axum::middleware::from_fn;
use axum::routing::get;
use reqwest::Client;

use sitespeed_api::middleware;

#[tokio::test]
async fn test_compression_supports_zstd_and_gzip() {
    let payload =
        "<html><body>".to_string() + &"sitespeed report content ".repeat(20) + "</body></html>";
    let body_clone = payload.clone();
    let app = Router::new()
        .route("/report", get(move || async move { body_clone }))
        .layer(middleware::compression_layer())
        .layer(middleware::recover_layer())
        .layer(from_fn(middleware::trace_and_log_middleware));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = Client::builder().build().unwrap();

    let resp = client
        .get(format!("http://{addr}/report"))
        .header("accept-encoding", "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("zstd")
    );

    let resp = client
        .get(format!("http://{addr}/report"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
}

#[tokio::test]
async fn test_panic_recovery_returns_500() {
    let app = Router::new()
        .route("/boom", get(|| async { panic!("boom") }))
        .layer(middleware::recover_layer())
        .layer(from_fn(middleware::trace_and_log_middleware));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let resp = reqwest::get(format!("http://{addr}/boom")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
