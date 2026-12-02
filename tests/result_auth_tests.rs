mod common;

use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::get;
use chrono::Utc;
use reqwest::Client;
use tempfile::TempDir;

use sitespeed_api::handler::AppState;
use sitespeed_api::handler::result_auth::{
    AuthConfig, result_auth_middleware, result_link_expiry, sign_result,
};

use common::{MockRunner, create_fake_sitespeed_result, setup_test_server};

const TEST_SECRET: &str = "s3cr3t-signing-key";

async fn new_result_auth_server(auth: AuthConfig) -> String {
    let state = AppState {
        storage: None,
        runner: None,
        auth,
        cache_dir: std::env::temp_dir(),
    };

    let app = Router::new()
        .route("/result/{id}", get(|| async { StatusCode::OK }))
        .route("/result/{id}/", get(|| async { StatusCode::OK }))
        .route("/result/{id}/{*path}", get(|| async { StatusCode::OK }))
        .route("/screenshot/{id}", get(|| async { StatusCode::OK }))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            result_auth_middleware,
        ))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn get_with_cookie(url: &str, cookie: Option<&str>) -> reqwest::Response {
    let client = Client::new();
    let mut req = client.get(url);
    if let Some(c) = cookie {
        req = req.header("cookie", c);
    }
    req.send().await.unwrap()
}

fn extract_set_cookies(resp: &reqwest::Response) -> Vec<String> {
    resp.headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
        .collect()
}

fn cookie_pair_from_set_cookie(header: &str) -> String {
    header.split(';').next().unwrap_or("").trim().to_string()
}

#[test]
fn test_sign_result_is_deterministic_and_url_safe() {
    let sig = sign_result(TEST_SECRET, "my-analysis", 0);
    assert_eq!(sig, sign_result(TEST_SECRET, "my-analysis", 0));
    assert!(!sig.contains('+'));
    assert!(!sig.contains('/'));
    assert!(!sig.contains('='));
}

#[test]
fn test_sign_result_is_bound_to_secret_and_id() {
    let base = sign_result(TEST_SECRET, "my-analysis", 0);
    assert_ne!(base, sign_result("other-secret", "my-analysis", 0));
    assert_ne!(base, sign_result(TEST_SECRET, "other-analysis", 0));
    assert_ne!(base, sign_result(TEST_SECRET, "my-analysis", 1234));
}

#[test]
fn test_sign_result_expiry_round_trip() {
    let expires = result_link_expiry(chrono::Duration::hours(1));
    let expected = (Utc::now() + chrono::Duration::hours(1)).timestamp();
    assert!((expires - expected).abs() <= 5);
}

#[tokio::test]
async fn test_result_auth_disabled_without_secret() {
    let base = new_result_auth_server(AuthConfig {
        auth_token: Some("api-token".to_string()),
        result_auth_secret: None,
        result_auth_ttl: None,
    })
    .await;

    let resp = get_with_cookie(&format!("{base}/result/my-analysis/index.html"), None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(extract_set_cookies(&resp).is_empty());
}

#[tokio::test]
async fn test_result_auth_screenshot_accepts_signed_link() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let sig = sign_result(TEST_SECRET, "my-analysis", 0);
    let resp = get_with_cookie(&format!("{base}/screenshot/my-analysis?sig={sig}"), None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(extract_set_cookies(&resp).len(), 1);

    let expires = result_link_expiry(chrono::Duration::hours(1));
    let expiring = sign_result(TEST_SECRET, "my-analysis", expires);
    let exp_resp = get_with_cookie(
        &format!("{base}/screenshot/my-analysis?sig={expiring}&expires={expires}"),
        None,
    )
    .await;
    assert_eq!(exp_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_result_auth_rejects_unsigned_requests() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    assert_eq!(
        get_with_cookie(&format!("{base}/result/my-analysis/index.html"), None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_with_cookie(&format!("{base}/screenshot/my-analysis"), None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn test_result_auth_screenshot_is_protected() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    assert_eq!(
        get_with_cookie(&format!("{base}/screenshot/my-analysis"), None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let other = sign_result(TEST_SECRET, "other-analysis", 0);
    assert_eq!(
        get_with_cookie(&format!("{base}/screenshot/my-analysis?sig={other}"), None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let report_sig = sign_result(TEST_SECRET, "my-analysis", 0);
    assert_eq!(
        get_with_cookie(
            &format!("{base}/screenshot/guessed-id?sig={report_sig}"),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn test_result_auth_end_to_end_through_production_wiring() {
    let mock = MockRunner::with_fn(|_id, _req| {
        let dir = TempDir::new()?.keep();
        create_fake_sitespeed_result(&dir);
        Ok(dir)
    });
    let srv = setup_test_server(
        mock,
        AuthConfig {
            result_auth_secret: Some(TEST_SECRET.to_string()),
            ..Default::default()
        },
    )
    .await;

    let client = Client::new();
    let resp = client
        .post(format!("{}/api/result/e2e-test", srv.base_url))
        .header("content-type", "application/json")
        .body(r#"{"urls": ["https://example.com"]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        get_with_cookie(
            &format!("{}/result/e2e-test/index.html", srv.base_url),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    let sig = sign_result(TEST_SECRET, "e2e-test", 0);
    let signed = get_with_cookie(
        &format!("{}/result/e2e-test/index.html?sig={sig}", srv.base_url),
        None,
    )
    .await;
    assert_eq!(signed.status(), StatusCode::OK);
    let ct = signed
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/html"));
    let cookies = extract_set_cookies(&signed);
    assert_eq!(cookies.len(), 1);
    let cookie_pair = cookie_pair_from_set_cookie(&cookies[0]);

    let asset = get_with_cookie(
        &format!(
            "{}/result/e2e-test/data/browsertime.summary-total.json",
            srv.base_url
        ),
        Some(&cookie_pair),
    )
    .await;
    assert_eq!(asset.status(), StatusCode::OK);

    let shot = get_with_cookie(
        &format!("{}/screenshot/e2e-test", srv.base_url),
        Some(&cookie_pair),
    )
    .await;
    assert_eq!(shot.status(), StatusCode::OK);

    let del = client
        .delete(format!("{}/api/result/e2e-test", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::OK);

    assert_eq!(
        get_with_cookie(
            &format!("{}/result/e2e-test/index.html?sig={sig}", srv.base_url),
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_result_auth_accepts_valid_signature() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let sig = sign_result(TEST_SECRET, "my-analysis", 0);
    let resp = get_with_cookie(
        &format!("{base}/result/my-analysis/index.html?sig={sig}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let cookies = extract_set_cookies(&resp);
    assert_eq!(cookies.len(), 1);
    assert!(cookies[0].starts_with(&format!("sitespeed_result_auth=0.{sig};")));
    assert!(cookies[0].contains("HttpOnly"));
}

#[tokio::test]
async fn test_result_auth_cookie_unlocks_relative_assets() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let sig = sign_result(TEST_SECRET, "my-analysis", 0);
    let first = get_with_cookie(
        &format!("{base}/result/my-analysis/index.html?sig={sig}"),
        None,
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let cookies = extract_set_cookies(&first);
    assert_eq!(cookies.len(), 1);
    let cookie_pair = cookie_pair_from_set_cookie(&cookies[0]);

    let asset = get_with_cookie(
        &format!(
            "{base}/result/my-analysis/pages/example.com/data/screenshots/1/afterPageCompleteCheck.png"
        ),
        Some(&cookie_pair),
    )
    .await;
    assert_eq!(asset.status(), StatusCode::OK);

    let shot = get_with_cookie(
        &format!("{base}/screenshot/my-analysis"),
        Some(&cookie_pair),
    )
    .await;
    assert_eq!(shot.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_result_auth_cookie_is_bound_to_analysis_id() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let sig = sign_result(TEST_SECRET, "my-analysis", 0);
    let first = get_with_cookie(
        &format!("{base}/result/my-analysis/index.html?sig={sig}"),
        None,
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let cookie_pair = cookie_pair_from_set_cookie(&extract_set_cookies(&first)[0]);

    let other = get_with_cookie(
        &format!("{base}/result/other-analysis/index.html"),
        Some(&cookie_pair),
    )
    .await;
    assert_eq!(other.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_result_auth_accepts_expiring_signature() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        result_auth_ttl: Some(Duration::from_secs(24 * 3600)),
        ..Default::default()
    })
    .await;

    let expires = result_link_expiry(chrono::Duration::hours(1));
    let sig = sign_result(TEST_SECRET, "my-analysis", expires);
    let resp = get_with_cookie(
        &format!("{base}/result/my-analysis/index.html?sig={sig}&expires={expires}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let cookies = extract_set_cookies(&resp);
    assert_eq!(cookies.len(), 1);
    assert!(cookies[0].starts_with(&format!("sitespeed_result_auth={expires}.{sig};")));

    let max_age: i64 = cookies[0]
        .split(';')
        .find_map(|p| p.trim().strip_prefix("Max-Age="))
        .unwrap()
        .parse()
        .unwrap();
    assert!((max_age - 3600).abs() <= 60, "max_age was {max_age}");
}

#[tokio::test]
async fn test_result_auth_rejects_expired_signature() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let expires = result_link_expiry(chrono::Duration::hours(-1));
    let sig = sign_result(TEST_SECRET, "my-analysis", expires);
    let resp = get_with_cookie(
        &format!("{base}/result/my-analysis/index.html?sig={sig}&expires={expires}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(extract_set_cookies(&resp).is_empty());
}

#[tokio::test]
async fn test_result_auth_rejects_forged_and_tampered_signatures() {
    let base = new_result_auth_server(AuthConfig {
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let valid = sign_result(TEST_SECRET, "my-analysis", 0);
    let wrong_secret = sign_result("guess", "my-analysis", 0);
    let mut flipped = valid.clone();
    let replacement = if flipped.ends_with('A') { 'B' } else { 'A' };
    flipped.pop();
    flipped.push(replacement);

    assert_eq!(
        get_with_cookie(
            &format!("{base}/result/my-analysis/index.html?sig={wrong_secret}"),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_with_cookie(
            &format!("{base}/result/my-analysis/index.html?sig=notbase64%21%21"),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_with_cookie(
            &format!("{base}/result/my-analysis/index.html?sig={flipped}"),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_with_cookie(
            &format!("{base}/result/my-analysis/index.html?sig={valid}&expires=abc"),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn test_result_auth_accepts_api_bearer_token() {
    let base = new_result_auth_server(AuthConfig {
        auth_token: Some("api-token".to_string()),
        result_auth_secret: Some(TEST_SECRET.to_string()),
        ..Default::default()
    })
    .await;

    let client = Client::new();
    let ok = client
        .get(format!("{base}/result/my-analysis/index.html"))
        .header("authorization", "Bearer api-token")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    let bad = client
        .get(format!("{base}/result/my-analysis/index.html"))
        .header("authorization", "Bearer wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
}
