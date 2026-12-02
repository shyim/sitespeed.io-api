use std::sync::Arc;
use std::time::Duration;

use crate::runner::Runner;

pub fn start(runner: Arc<dyn Runner>) -> tokio::task::JoinHandle<()> {
    let interval_secs = 5 * 60;
    tracing::info!(interval_seconds = interval_secs, "Cleanup scheduled");

    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        loop {
            ticker.tick().await;
            if let Err(err) = runner.cleanup_orphaned().await {
                tracing::error!(error = %err, "Orphaned cleanup failed");
            }
            runner.cleanup_stale_result_dirs(10).await;
        }
    })
}
