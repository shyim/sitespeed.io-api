mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use reqwest::{Client, StatusCode};
use tempfile::TempDir;

use sitespeed_api::handler::result_auth::AuthConfig;
use sitespeed_api::models::{AnalyzeResponse, ApiAnalyzeRequest};

use common::{MockRunner, create_fake_sitespeed_result, setup_test_server};

#[tokio::test]
async fn test_handle_health() {
    let srv = setup_test_server(MockRunner::empty(), AuthConfig::default()).await;
    let resp = reqwest::get(format!("{}/healthz", srv.base_url))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let body: HashMap<String, String> = resp.json().await.unwrap();
    assert_eq!(body.get("status").map(String::as_str), Some("ok"));
}

#[tokio::test]
async fn test_handle_analyze() {
    let mock = MockRunner::with_fn(|_id, _req| {
        let dir = TempDir::new()?.keep();
        create_fake_sitespeed_result(&dir);
        Ok(dir)
    });
    let srv = setup_test_server(mock, AuthConfig::default()).await;

    let client = Client::new();
    let resp = client
        .post(format!("{}/api/result/test-123", srv.base_url))
        .header("content-type", "application/json")
        .body(r#"{"urls": ["https://example.com"]}"#)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let result: AnalyzeResponse = resp.json().await.unwrap();
    assert_eq!(result.ttfb, 123.45);
    assert_eq!(result.fully_loaded, 2567.89);
    assert_eq!(result.largest_contentful_paint, 1200.5);
    assert_eq!(result.first_contentful_paint, 800.3);
    assert_eq!(result.cumulative_layout_shift, 0.05);
    assert_eq!(result.transfer_size, 524288.0);
}

#[tokio::test]
async fn test_handle_analyze_invalid_id() {
    let srv = setup_test_server(MockRunner::empty(), AuthConfig::default()).await;
    let client = Client::new();
    let body = r#"{"urls": ["https://example.com"]}"#;

    let cases = [
        ("path traversal", "..%2F..", StatusCode::BAD_REQUEST),
        ("slash", "foo/bar", StatusCode::NOT_FOUND),
        ("backslash", "foo%5Cbar", StatusCode::BAD_REQUEST),
    ];

    for (name, id, want) in cases {
        let resp = client
            .post(format!("{}/api/result/{id}", srv.base_url))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), want, "case: {name}");
    }
}

#[tokio::test]
async fn test_handle_analyze_invalid_body() {
    let srv = setup_test_server(MockRunner::empty(), AuthConfig::default()).await;
    let client = Client::new();

    let cases = [
        ("invalid json", "{invalid", StatusCode::BAD_REQUEST),
        ("no urls", r#"{"urls": []}"#, StatusCode::BAD_REQUEST),
        (
            "too many urls",
            r#"{"urls": ["http://a","http://b","http://c","http://d","http://e","http://f"]}"#,
            StatusCode::BAD_REQUEST,
        ),
        (
            "invalid url",
            r#"{"urls": ["not-a-url"]}"#,
            StatusCode::BAD_REQUEST,
        ),
    ];

    for (name, body, want) in cases {
        let resp = client
            .post(format!("{}/api/result/valid-id", srv.base_url))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), want, "case: {name}");
    }
}

#[tokio::test]
async fn test_handle_analyze_runner_error() {
    let mock = MockRunner::with_fn(|_id, _req| Err(anyhow!("container failed")));
    let srv = setup_test_server(mock, AuthConfig::default()).await;

    let client = Client::new();
    let resp = client
        .post(format!("{}/api/result/test-err", srv.base_url))
        .header("content-type", "application/json")
        .body(r#"{"urls": ["https://example.com"]}"#)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn test_handle_get_result_and_delete() {
    let mock = MockRunner::with_fn(|_id, _req| {
        let dir = TempDir::new()?.keep();
        create_fake_sitespeed_result(&dir);
        Ok(dir)
    });
    let srv = setup_test_server(mock, AuthConfig::default()).await;
    let client = Client::new();

    let resp = client
        .post(format!("{}/api/result/browse-test", srv.base_url))
        .header("content-type", "application/json")
        .body(r#"{"urls": ["https://example.com"]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = client
        .get(format!("{}/result/browse-test/index.html", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/html"), "content-type was {ct}");

    let resp = client
        .delete(format!("{}/api/result/browse-test", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_handle_get_result_not_found() {
    let srv = setup_test_server(MockRunner::empty(), AuthConfig::default()).await;
    let resp = reqwest::get(format!("{}/result/nonexistent/index.html", srv.base_url))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_handle_get_screenshot() {
    let mock = MockRunner::with_fn(|_id, _req| {
        let dir = TempDir::new()?.keep();
        create_fake_sitespeed_result(&dir);
        Ok(dir)
    });
    let srv = setup_test_server(mock, AuthConfig::default()).await;
    let client = Client::new();

    let resp = client
        .post(format!("{}/api/result/screenshot-test", srv.base_url))
        .header("content-type", "application/json")
        .body(r#"{"urls": ["https://example.com"]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = client
        .get(format!("{}/screenshot/screenshot-test", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
}

#[tokio::test]
async fn test_handle_get_screenshot_not_found() {
    let srv = setup_test_server(MockRunner::empty(), AuthConfig::default()).await;
    let resp = reqwest::get(format!("{}/screenshot/nonexistent", srv.base_url))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_auth_middleware() {
    let auth = AuthConfig {
        auth_token: Some("secret-token".to_string()),
        ..Default::default()
    };
    let srv = setup_test_server(MockRunner::empty(), auth).await;
    let client = Client::new();
    let body = r#"{"urls": ["https://example.com"]}"#;

    // No token -> 401
    let resp = client
        .post(format!("{}/api/result/auth-test", srv.base_url))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong token -> 401
    let resp = client
        .post(format!("{}/api/result/auth-test", srv.base_url))
        .header("authorization", "Bearer wrong-token")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Correct token -> not 401
    let resp = client
        .post(format!("{}/api/result/auth-test", srv.base_url))
        .header("authorization", "Bearer secret-token")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);

    // Non-API path should not require auth
    let resp = client
        .get(format!("{}/result/something/index.html", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_handle_analyze_with_headers() {
    let captured: Arc<Mutex<Option<ApiAnalyzeRequest>>> = Arc::new(Mutex::new(None));
    let captured_clone = captured.clone();

    let mock = MockRunner::with_fn(move |_id, req| {
        *captured_clone.lock().unwrap() = Some(req);
        let dir = TempDir::new()?.keep();
        create_fake_sitespeed_result(&dir);
        Ok(dir)
    });
    let srv = setup_test_server(mock, AuthConfig::default()).await;

    let client = Client::new();
    let body = r#"{"urls": ["https://example.com"], "headers": {"Authorization": "Bearer test", "X-Custom": "value"}}"#;
    let resp = client
        .post(format!("{}/api/result/headers-test", srv.base_url))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let req = captured.lock().unwrap().clone().unwrap();
    let headers = req.headers.unwrap();
    assert_eq!(headers.len(), 2);
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer test")
    );
    assert_eq!(headers.get("X-Custom").map(String::as_str), Some("value"));
}
