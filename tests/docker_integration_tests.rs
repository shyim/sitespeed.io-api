use std::env;
use std::fs;
use std::time::Duration;

use sitespeed_api::config::RunnerConfig;
use sitespeed_api::models::{ApiAnalyzeRequest, BrowserTime, PageXray};
use sitespeed_api::runner::Runner;
use sitespeed_api::runner::docker::DockerRunner;
use tempfile::TempDir;

#[tokio::test]
async fn test_run_analysis_google() {
    if env::var("INTEGRATION_DOCKER")
        .unwrap_or_default()
        .is_empty()
    {
        eprintln!("skipping docker integration test; set INTEGRATION_DOCKER=1 to run");
        return;
    }

    let tmp_dir = TempDir::new().expect("create temp result dir");
    let cfg = RunnerConfig {
        result_base_dir: tmp_dir.path().to_path_buf(),
        timeout: Duration::from_secs(300),
        max_concurrent: 1,
        ..RunnerConfig::default()
    };

    let runner = DockerRunner::new(&cfg).await.expect("create docker runner");
    runner.ensure_image().await.expect("ensure sitespeed image");

    let result_dir = runner
        .run_analysis(
            "test-google",
            ApiAnalyzeRequest {
                urls: vec!["https://www.google.com".to_string()],
                headers: None,
            },
        )
        .await
        .expect("run sitespeed analysis");

    let bt_bytes = fs::read(
        result_dir
            .join("data")
            .join("browsertime.summary-total.json"),
    )
    .expect("read browsertime summary");
    let bt: BrowserTime = serde_json::from_slice(&bt_bytes).expect("parse browsertime summary");

    let gwv = bt.google_web_vitals.expect("googleWebVitals present");
    let ttfb = gwv.ttfb.expect("ttfb present").median;
    let fcp = gwv.first_contentful_paint.expect("fcp present").median;
    assert!(ttfb > 0.0);
    assert!(fcp > 0.0);

    let px_bytes = fs::read(result_dir.join("data").join("pagexray.summary-total.json"))
        .expect("read pagexray summary");
    let px: PageXray = serde_json::from_slice(&px_bytes).expect("parse pagexray summary");
    assert!(px.transfer_size.expect("transferSize present").median > 0.0);

    let pages_dir = result_dir.join("pages");
    let first_page = fs::read_dir(&pages_dir)
        .expect("read pages dir")
        .flatten()
        .find(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .expect("at least one page directory");

    let screenshot = pages_dir
        .join(first_page.file_name())
        .join("data")
        .join("screenshots")
        .join("1")
        .join("afterPageCompleteCheck.png");
    assert!(screenshot.exists(), "screenshot should exist");

    let _ = fs::remove_dir_all(&result_dir);
    runner.close().await.expect("close docker runner");
}
