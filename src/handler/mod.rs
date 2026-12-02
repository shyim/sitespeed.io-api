pub mod result_auth;

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, LAST_MODIFIED};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::json;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use url::Url;
use zip::ZipArchive;

use crate::handler::result_auth::{AuthConfig, constant_time_eq, result_auth_middleware};
use crate::models::{AnalyzeResponse, ApiAnalyzeRequest, BrowserTime, ErrorResponse, PageXray};
use crate::observability;
use crate::runner::Runner;
use crate::storage::StorageService;
use crate::zip_util;

#[derive(Clone)]
pub struct AppState {
    pub storage: Option<Arc<StorageService>>,
    pub runner: Option<Arc<dyn Runner>>,
    pub auth: AuthConfig,
    pub cache_dir: PathBuf,
}

impl AppState {
    pub fn new(storage: Arc<StorageService>, runner: Arc<dyn Runner>, auth: AuthConfig) -> Self {
        Self {
            storage: Some(storage),
            runner: Some(runner),
            auth,
            cache_dir: std::env::temp_dir().join("sitespeed-cache"),
        }
    }

    pub fn with_cache_dir(mut self, cache_dir: PathBuf) -> Self {
        self.cache_dir = cache_dir;
        self
    }
}

/// Builds the core application router with route-level result authentication
/// and API bearer authentication mounted identically to the Go service.
pub fn build_api_router(state: AppState) -> Router {
    let result_routes = Router::new()
        .route("/result/{id}", get(handle_get_result_root))
        .route("/result/{id}/", get(handle_get_result_root))
        .route("/result/{id}/{*path}", get(handle_get_result))
        .route("/screenshot/{id}", get(handle_get_screenshot))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            result_auth_middleware,
        ));

    Router::new()
        .route("/healthz", get(handle_health))
        .route(
            "/api/result/{id}",
            post(handle_analyze).delete(handle_delete_result),
        )
        .merge(result_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

pub async fn auth_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.uri().path().starts_with("/api")
        && let Some(auth_token) = state.auth.auth_token.as_deref()
    {
        let provided = bearer_token(req.headers()).unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), auth_token.as_bytes()) {
            return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
        }
    }
    next.run(req).await
}

pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ")
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty() && !id.contains("..") && !id.contains('/') && !id.contains('\\')
}

fn render_error(status: StatusCode, msg: impl Into<String>, details: Option<String>) -> Response {
    (
        status,
        Json(ErrorResponse {
            error: msg.into(),
            details,
        }),
    )
        .into_response()
}

fn format_http_date(dt: DateTime<Utc>) -> String {
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

struct RemoveDirOnDrop(PathBuf);
impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RemoveFileOnDrop(PathBuf);
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub async fn handle_health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

pub async fn handle_analyze(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let span = tracing::info_span!("handler.HandleAnalyze", "analysis.id" = %id);
    let _enter = span.enter();

    if !is_valid_id(&id) {
        span.set_status(opentelemetry::trace::Status::error("invalid analysis id"));
        return (StatusCode::BAD_REQUEST, "Invalid ID").into_response();
    }

    let req: ApiAnalyzeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(err) => {
            span.set_status(opentelemetry::trace::Status::error("invalid request body"));
            tracing::debug!("Invalid request body: {err}");
            return (StatusCode::BAD_REQUEST, "Invalid Request Body").into_response();
        }
    };
    span.set_attribute("analysis.url_count", req.urls.len() as i64);

    if req.urls.is_empty() || req.urls.len() > 5 {
        span.set_status(opentelemetry::trace::Status::error("invalid url count"));
        return render_error(
            StatusCode::BAD_REQUEST,
            "URLs must be between 1 and 5 items",
            None,
        );
    }

    for u in &req.urls {
        if Url::parse(u).is_err() {
            span.set_status(opentelemetry::trace::Status::error("invalid request url"));
            return render_error(StatusCode::BAD_REQUEST, format!("Invalid URL: {u}"), None);
        }
    }

    let Some(runner) = state.runner.as_ref() else {
        return render_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Runner not configured",
            None,
        );
    };
    let Some(storage) = state.storage.as_ref() else {
        return render_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Storage not configured",
            None,
        );
    };

    tracing::info!(
        "Starting sitespeed analysis for {id} with URLs: {:?}",
        req.urls
    );

    let result_dir = match runner.run_analysis(&id, req).await {
        Ok(dir) => dir,
        Err(err) => {
            let err_str = err.to_string();
            observability::fail_span(&span, &err_str, "");
            observability::log_failure(&err_str);
            return render_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to run sitespeed analysis",
                Some(err_str),
            );
        }
    };
    let _result_dir_guard = RemoveDirOnDrop(result_dir.clone());

    tracing::info!("Sitespeed analysis completed for {id}");

    let pages_dir = result_dir.join("pages");
    let first_page = match fs::read_dir(&pages_dir) {
        Ok(entries) => entries
            .flatten()
            .find(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned()),
        Err(_) => None,
    };

    let Some(first_page) = first_page else {
        span.set_status(opentelemetry::trace::Status::error(
            "web vital data not found",
        ));
        return render_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Web vital data not found",
            None,
        );
    };

    let webvital_path = result_dir
        .join("data")
        .join("browsertime.summary-total.json");
    let pagexray_path = result_dir.join("data").join("pagexray.summary-total.json");

    let bt_bytes = match fs::read(&webvital_path) {
        Ok(b) => b,
        Err(_) => {
            span.set_status(opentelemetry::trace::Status::error(
                "web vital data missing",
            ));
            return render_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Web vital data not found",
                None,
            );
        }
    };

    let browsertime_data: BrowserTime = match serde_json::from_slice(&bt_bytes) {
        Ok(d) => d,
        Err(_) => {
            span.set_status(opentelemetry::trace::Status::error(
                "failed to parse web vital data",
            ));
            return render_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to parse web vital data",
                None,
            );
        }
    };

    let pagexray_data: PageXray = match fs::read(&pagexray_path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(d) => d,
            Err(err) => {
                tracing::error!("Failed to parse pagexray data: {err}");
                PageXray::default()
            }
        },
        Err(_) => PageXray::default(),
    };

    let screenshot_path = result_dir
        .join("pages")
        .join(&first_page)
        .join("data")
        .join("screenshots")
        .join("1")
        .join("afterPageCompleteCheck.png");
    let s3_screenshot_path = format!("results/{id}/screenshot.png");

    if screenshot_path.exists()
        && let Err(err) = storage
            .upload_file(&s3_screenshot_path, &screenshot_path)
            .await
    {
        tracing::error!("Failed to upload screenshot: {err}");
    }

    let temp_dir = std::env::temp_dir();
    let zip_path = temp_dir.join(format!("{id}.zip"));
    let _ = fs::remove_file(&zip_path);
    let _zip_guard = RemoveFileOnDrop(zip_path.clone());

    let result_dir_for_zip = result_dir.clone();
    let zip_path_for_zip = zip_path.clone();
    let zip_res = tokio::task::spawn_blocking(move || {
        zip_util::zip_directory(&result_dir_for_zip, &zip_path_for_zip)
    })
    .await;

    match zip_res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            span.set_status(opentelemetry::trace::Status::error(
                "failed to create result zip",
            ));
            return render_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create zip",
                Some(err.to_string()),
            );
        }
        Err(err) => {
            span.set_status(opentelemetry::trace::Status::error(
                "failed to create result zip",
            ));
            return render_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create zip",
                Some(err.to_string()),
            );
        }
    }

    if let Err(err) = storage
        .upload_file(&format!("results/{id}/result.zip"), &zip_path)
        .await
    {
        span.set_status(opentelemetry::trace::Status::error(
            "failed to upload result zip",
        ));
        return render_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to upload zip",
            Some(err.to_string()),
        );
    }

    // Clean local cache if present.
    let _ = fs::remove_file(state.cache_dir.join(format!("{id}.zip")));
    let _ = fs::remove_file(state.cache_dir.join(format!("{id}-screenshot.png")));

    let mut resp = AnalyzeResponse::default();
    if let Some(gwv) = browsertime_data.google_web_vitals {
        if let Some(m) = gwv.ttfb {
            resp.ttfb = m.median;
        }
        if let Some(m) = gwv.largest_contentful_paint {
            resp.largest_contentful_paint = m.median;
        }
        if let Some(m) = gwv.first_contentful_paint {
            resp.first_contentful_paint = m.median;
        }
        if let Some(m) = gwv.cumulative_layout_shift {
            resp.cumulative_layout_shift = m.median;
        }
    }
    if let Some(timings) = browsertime_data.timings
        && let Some(m) = timings.fully_loaded
    {
        resp.fully_loaded = m.median;
    }
    if let Some(m) = pagexray_data.transfer_size {
        resp.transfer_size = m.median;
    }

    (StatusCode::OK, Json(resp)).into_response()
}

pub async fn handle_get_result_root(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    serve_result(state, id, String::new()).await
}

pub async fn handle_get_result(
    State(state): State<AppState>,
    AxumPath((id, path)): AxumPath<(String, String)>,
) -> Response {
    serve_result(state, id, path).await
}

async fn serve_result(state: AppState, id: String, mut path: String) -> Response {
    let span = tracing::info_span!("handler.HandleGetResult", "analysis.id" = %id);
    let _enter = span.enter();

    if !is_valid_id(&id) {
        span.set_status(opentelemetry::trace::Status::error("invalid analysis id"));
        return (StatusCode::BAD_REQUEST, "Invalid ID").into_response();
    }

    let Some(storage) = state.storage.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let zip_path = state.cache_dir.join(format!("{id}.zip"));

    if !zip_path.exists() {
        if let Err(err) = fs::create_dir_all(&state.cache_dir) {
            span.set_status(opentelemetry::trace::Status::error(
                "failed to create cache dir",
            ));
            tracing::error!("Failed to create cache dir: {err}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
        }
        if let Err(err) = storage
            .download_file(&format!("results/{id}/result.zip"), &zip_path)
            .await
        {
            let _ = fs::remove_file(&zip_path);
            span.set_status(opentelemetry::trace::Status::error(
                "failed to download result zip",
            ));
            tracing::debug!("Failed to download result zip: {err}");
            return StatusCode::NOT_FOUND.into_response();
        }
    }

    let path_trimmed = path.trim_start_matches('/');
    path = if path_trimmed.is_empty() {
        "index.html".to_string()
    } else {
        path_trimmed.replace('\\', "/")
    };

    let read_res = tokio::task::spawn_blocking(move || read_entry_from_zip(&zip_path, &path)).await;

    match read_res {
        Ok(Ok(Some(entry))) => {
            let mut headers = HeaderMap::new();
            if let Ok(ct) = HeaderValue::from_str(&entry.content_type) {
                headers.insert(CONTENT_TYPE, ct);
            }
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=604800"),
            );
            if let Ok(lm) = HeaderValue::from_str(&format_http_date(entry.last_modified)) {
                headers.insert(LAST_MODIFIED, lm);
            }
            (StatusCode::OK, headers, entry.bytes).into_response()
        }
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(err)) => {
            span.set_status(opentelemetry::trace::Status::error(
                "failed to open result zip",
            ));
            tracing::debug!("Failed to read zip entry: {err}");
            StatusCode::NOT_FOUND.into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to open file").into_response(),
    }
}

struct ZipEntryData {
    bytes: Vec<u8>,
    content_type: String,
    last_modified: DateTime<Utc>,
}

fn read_entry_from_zip(
    zip_path: &Path,
    requested_path: &str,
) -> anyhow::Result<Option<ZipEntryData>> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)?;

    let mut target_name: Option<String> = None;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let name = entry.name()?;
        if name == requested_path {
            target_name = Some(name.into_owned());
            break;
        }
    }

    if target_name.is_none() && !requested_path.ends_with('/') {
        let index_path = format!("{requested_path}/index.html");
        for i in 0..archive.len() {
            let entry = archive.by_index(i)?;
            let name = entry.name()?;
            if name == index_path {
                target_name = Some(name.into_owned());
                break;
            }
        }
    }

    let Some(name) = target_name else {
        return Ok(None);
    };

    let mut entry = archive.by_name(&name)?;
    let mut buf = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut buf)?;

    let content_type = mime_guess::from_path(&name)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string();

    let last_modified = entry
        .last_modified()
        .and_then(|dt| NaiveDateTime::try_from(dt).ok())
        .map(|ndt| ndt.and_utc())
        .unwrap_or_else(Utc::now);

    Ok(Some(ZipEntryData {
        bytes: buf,
        content_type,
        last_modified,
    }))
}

pub async fn handle_delete_result(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let span = tracing::info_span!("handler.HandleDeleteResult", "analysis.id" = %id);
    let _enter = span.enter();

    if !is_valid_id(&id) {
        span.set_status(opentelemetry::trace::Status::error("invalid analysis id"));
        return (StatusCode::BAD_REQUEST, "Invalid ID").into_response();
    }

    if let Some(storage) = state.storage.as_ref() {
        if let Err(err) = storage
            .delete_file(&format!("results/{id}/result.zip"))
            .await
        {
            tracing::error!("Failed to delete result zip for {id}: {err}");
        }
        if let Err(err) = storage
            .delete_file(&format!("results/{id}/screenshot.png"))
            .await
        {
            tracing::error!("Failed to delete screenshot for {id}: {err}");
        }
    }

    let _ = fs::remove_file(state.cache_dir.join(format!("{id}.zip")));
    let _ = fs::remove_file(state.cache_dir.join(format!("{id}-screenshot.png")));

    StatusCode::OK.into_response()
}

pub async fn handle_get_screenshot(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let span = tracing::info_span!("handler.HandleGetScreenshot", "analysis.id" = %id);
    let _enter = span.enter();

    if !is_valid_id(&id) {
        span.set_status(opentelemetry::trace::Status::error("invalid analysis id"));
        return (StatusCode::BAD_REQUEST, "Invalid ID").into_response();
    }

    let Some(storage) = state.storage.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let cache_path = state.cache_dir.join(format!("{id}-screenshot.png"));
    if !cache_path.exists() {
        if let Err(err) = fs::create_dir_all(&state.cache_dir) {
            span.set_status(opentelemetry::trace::Status::error(
                "failed to create cache dir",
            ));
            tracing::error!("Failed to create cache dir: {err}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
        }
        if let Err(err) = storage
            .download_file(&format!("results/{id}/screenshot.png"), &cache_path)
            .await
        {
            let _ = fs::remove_file(&cache_path);
            span.set_status(opentelemetry::trace::Status::error(
                "failed to download screenshot",
            ));
            tracing::debug!("Failed to download screenshot: {err}");
            return StatusCode::NOT_FOUND.into_response();
        }
    }

    let metadata = match tokio::fs::metadata(&cache_path).await {
        Ok(m) => m,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let data = match tokio::fs::read(&cache_path).await {
        Ok(d) => d,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let modified: DateTime<Utc> = metadata
        .modified()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now());

    let mut headers = HeaderMap::new();
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=604800"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
    if let Ok(lm) = HeaderValue::from_str(&format_http_date(modified)) {
        headers.insert(LAST_MODIFIED, lm);
    }

    (StatusCode::OK, headers, data).into_response()
}
