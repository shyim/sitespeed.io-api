#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG, LAST_MODIFIED};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use sitespeed_api::handler::result_auth::AuthConfig;
use sitespeed_api::handler::{AppState, build_api_router};
use sitespeed_api::models::{
    ApiAnalyzeRequest, BrowserTime, GoogleWebVitals, Metric, PageXray, Timings,
};
use sitespeed_api::runner::Runner;
use sitespeed_api::storage::{StorageConfig, StorageService};

#[derive(Clone)]
struct MockObject {
    data: Bytes,
    content_type: String,
    last_modified: DateTime<Utc>,
    etag: String,
}

type BucketStore = Arc<RwLock<HashMap<(String, String), MockObject>>>;

fn http_date(dt: DateTime<Utc>) -> String {
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

async fn s3_put(
    State(store): State<BucketStore>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let digest = Sha256::digest(&body);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let etag = format!("\"{hex}\"");

    let obj = MockObject {
        data: body,
        content_type: ct,
        last_modified: Utc::now(),
        etag: etag.clone(),
    };
    store.write().unwrap().insert((bucket, key), obj);

    let mut resp_headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&etag) {
        resp_headers.insert(ETAG, v);
    }
    (StatusCode::OK, resp_headers).into_response()
}

async fn s3_get(
    State(store): State<BucketStore>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
) -> Response {
    let obj = store.read().unwrap().get(&(bucket, key)).cloned();
    match obj {
        Some(o) => {
            let mut resp_headers = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(&o.content_type) {
                resp_headers.insert(CONTENT_TYPE, v);
            }
            if let Ok(v) = HeaderValue::from_str(&o.etag) {
                resp_headers.insert(ETAG, v);
            }
            if let Ok(v) = HeaderValue::from_str(&http_date(o.last_modified)) {
                resp_headers.insert(LAST_MODIFIED, v);
            }
            if let Ok(v) = HeaderValue::from_str(&o.data.len().to_string()) {
                resp_headers.insert(CONTENT_LENGTH, v);
            }
            (StatusCode::OK, resp_headers, o.data).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            [(CONTENT_TYPE, "application/xml")],
            "<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>",
        )
            .into_response(),
    }
}

async fn s3_delete(
    State(store): State<BucketStore>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
) -> Response {
    store.write().unwrap().remove(&(bucket, key));
    StatusCode::NO_CONTENT.into_response()
}

pub async fn start_s3_mock() -> StorageConfig {
    let store: BucketStore = Arc::new(RwLock::new(HashMap::new()));
    let app = Router::new()
        .route(
            "/{bucket}/{*key}",
            get(s3_get).put(s3_put).delete(s3_delete),
        )
        .with_state(store);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    StorageConfig {
        service_url: format!("http://{addr}"),
        access_key: "test".to_string(),
        secret_key: "test".to_string(),
        bucket_name: "sitespeed-results".to_string(),
        disable_payload_signing: true,
    }
}

pub type RunFn = Arc<dyn Fn(&str, ApiAnalyzeRequest) -> Result<PathBuf> + Send + Sync>;

pub struct MockRunner {
    run_fn: Option<RunFn>,
}

impl MockRunner {
    pub fn empty() -> Self {
        Self { run_fn: None }
    }

    pub fn with_fn<F>(f: F) -> Self
    where
        F: Fn(&str, ApiAnalyzeRequest) -> Result<PathBuf> + Send + Sync + 'static,
    {
        Self {
            run_fn: Some(Arc::new(f)),
        }
    }
}

#[async_trait]
impl Runner for MockRunner {
    async fn run_analysis(&self, id: &str, req: ApiAnalyzeRequest) -> Result<PathBuf> {
        match &self.run_fn {
            Some(f) => f(id, req),
            None => Err(anyhow!("not implemented")),
        }
    }

    async fn cleanup_orphaned(&self) -> Result<()> {
        Ok(())
    }

    async fn cleanup_stale_result_dirs(&self, _max_age_minutes: u64) {}

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

pub fn create_fake_sitespeed_result(dir: &Path) {
    let screenshot_dir = dir
        .join("pages")
        .join("example_com")
        .join("data")
        .join("screenshots")
        .join("1");
    fs::create_dir_all(&screenshot_dir).unwrap();
    fs::write(
        screenshot_dir.join("afterPageCompleteCheck.png"),
        b"fake-png-data",
    )
    .unwrap();

    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let browsertime = BrowserTime {
        google_web_vitals: Some(GoogleWebVitals {
            ttfb: Some(Metric { median: 123.45 }),
            largest_contentful_paint: Some(Metric { median: 1200.5 }),
            first_contentful_paint: Some(Metric { median: 800.3 }),
            cumulative_layout_shift: Some(Metric { median: 0.05 }),
            total_blocking_time: None,
        }),
        timings: Some(Timings {
            fully_loaded: Some(Metric { median: 2567.89 }),
        }),
    };
    fs::write(
        data_dir.join("browsertime.summary-total.json"),
        serde_json::to_vec(&browsertime).unwrap(),
    )
    .unwrap();

    let pagexray = PageXray {
        transfer_size: Some(Metric { median: 524288.0 }),
    };
    fs::write(
        data_dir.join("pagexray.summary-total.json"),
        serde_json::to_vec(&pagexray).unwrap(),
    )
    .unwrap();

    fs::write(dir.join("index.html"), b"<html><body>Results</body></html>").unwrap();
}

pub struct TestServer {
    pub base_url: String,
    pub storage: Arc<StorageService>,
    pub _cache_dir: TempDir,
}

pub async fn setup_test_server(runner: MockRunner, auth: AuthConfig) -> TestServer {
    let cfg = start_s3_mock().await;
    let storage = Arc::new(StorageService::new_with_config(cfg).await.unwrap());
    let cache_dir = TempDir::new().unwrap();
    let state = AppState::new(storage.clone(), Arc::new(runner), auth)
        .with_cache_dir(cache_dir.path().to_path_buf());

    let app = build_api_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    TestServer {
        base_url: format!("http://{addr}"),
        storage,
        _cache_dir: cache_dir,
    }
}
