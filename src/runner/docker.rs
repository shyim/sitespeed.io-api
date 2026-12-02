use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::models::{ContainerCreateBody, EndpointSettings, HostConfig, NetworkingConfig};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, DownloadFromContainerOptionsBuilder,
    InspectImageOptions, ListContainersOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StartContainerOptions, StopContainerOptionsBuilder,
    WaitContainerOptionsBuilder,
};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use tokio::sync::Semaphore;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::models::ApiAnalyzeRequest;
use crate::observability::{self, LOGS_MARKER};
use crate::runner::{
    CONTAINER_OUTPUT_DIR, LABEL_APP, LABEL_ID, Runner, build_sitespeed_args,
    cleanup_stale_result_dirs_in, configured_image, configured_result_base_dir, extract_tar_bytes,
    parse_analysis_timeout, parse_max_concurrent,
};

pub struct DockerRunner {
    client: Docker,
    image: String,
    result_base_dir: PathBuf,
    timeout: Duration,
    network_name: String,
    semaphore: Arc<Semaphore>,
}

impl DockerRunner {
    pub async fn new() -> Result<Self> {
        let client = Docker::connect_with_defaults().context("failed to create docker client")?;

        tokio::time::timeout(Duration::from_secs(5), client.ping())
            .await
            .context("timed out pinging docker daemon")?
            .context("failed to ping docker daemon")?;

        let image = configured_image();
        let result_base_dir = configured_result_base_dir();
        let timeout = parse_analysis_timeout();
        let max_concurrent = parse_max_concurrent();
        let network_name = env::var("DOCKER_NETWORK").unwrap_or_default();

        fs::create_dir_all(&result_base_dir).context("failed to create result base dir")?;

        Ok(Self {
            client,
            image,
            result_base_dir,
            timeout,
            network_name,
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
        })
    }

    pub async fn ensure_image(&self) -> Result<()> {
        if self
            .client
            .inspect_image(&self.image, None::<InspectImageOptions>)
            .await
            .is_ok()
        {
            return Ok(());
        }

        tracing::info!("Pulling image {}", self.image);
        let opts = CreateImageOptionsBuilder::default()
            .from_image(&self.image)
            .build();
        let mut stream = self.client.create_image(Some(opts), None, None);
        while let Some(_info) = stream
            .try_next()
            .await
            .with_context(|| format!("failed to pull image {}", self.image))?
        {}
        tracing::info!("Image {} pulled", self.image);
        Ok(())
    }

    async fn remove_container(&self, container_id: &str) {
        let opts = RemoveContainerOptionsBuilder::default().force(true).build();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            self.client.remove_container(container_id, Some(opts)),
        )
        .await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::error!("Failed to remove container {container_id}: {err}");
            }
            Err(_) => {
                tracing::error!("Timed out removing container {container_id}");
            }
        }
    }

    async fn stop_container(&self, container_id: &str) {
        let opts = StopContainerOptionsBuilder::default().build();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            self.client.stop_container(container_id, Some(opts)),
        )
        .await;
        match res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::error!("Failed to stop container {container_id}: {err}");
            }
            Err(_) => {
                tracing::error!("Timed out stopping container {container_id}");
            }
        }
    }

    async fn get_container_logs(&self, container_id: &str) -> String {
        let opts = LogsOptionsBuilder::default()
            .stdout(true)
            .stderr(true)
            .tail("50")
            .build();

        let mut stream = self.client.logs(container_id, Some(opts));
        let collect_fut = async {
            let mut out = String::new();
            while let Some(chunk) = stream.try_next().await? {
                match chunk {
                    LogOutput::StdOut { message }
                    | LogOutput::StdErr { message }
                    | LogOutput::Console { message }
                    | LogOutput::StdIn { message } => {
                        out.push_str(&String::from_utf8_lossy(&message));
                    }
                }
            }
            Ok::<String, bollard::errors::Error>(out)
        };

        match tokio::time::timeout(Duration::from_secs(5), collect_fut).await {
            Ok(Ok(logs)) => logs,
            Ok(Err(err)) => format!("(failed to read logs: {err})"),
            Err(_) => "(failed to get logs: timeout)".to_string(),
        }
    }

    async fn copy_from_container(
        &self,
        container_id: &str,
        src_path: &str,
        dest_dir: &Path,
    ) -> Result<()> {
        let opts = DownloadFromContainerOptionsBuilder::default()
            .path(src_path)
            .build();

        let mut stream = self
            .client
            .download_from_container(container_id, Some(opts));
        let tar_bytes = tokio::time::timeout(Duration::from_secs(60), async {
            let mut buf = Vec::new();
            while let Some(chunk) = stream
                .try_next()
                .await
                .context("CopyFromContainer failed")?
            {
                buf.extend_from_slice(&chunk);
            }
            Ok::<Vec<u8>, anyhow::Error>(buf)
        })
        .await
        .context("CopyFromContainer timed out")??;

        let dest = dest_dir.to_path_buf();
        tokio::task::spawn_blocking(move || extract_tar_bytes(Cursor::new(tar_bytes), &dest, true))
            .await
            .context("tar extraction task panicked")??;

        Ok(())
    }
}

#[async_trait]
impl Runner for DockerRunner {
    async fn run_analysis(&self, id: &str, req: ApiAnalyzeRequest) -> Result<PathBuf> {
        let span = tracing::info_span!(
            "docker.RunAnalysis",
            "analysis.id" = %id,
            "docker.image" = %self.image,
            "analysis.url_count" = req.urls.len() as i64,
        );
        let _entered = span.enter();

        let _permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("timed out waiting for available analysis slot"))?;

        let args = build_sitespeed_args(&req);

        let mut labels = HashMap::new();
        labels.insert(LABEL_APP.to_string(), "true".to_string());
        labels.insert(LABEL_ID.to_string(), id.to_string());

        let host_config = HostConfig {
            shm_size: Some(2 * 1024 * 1024 * 1024),
            memory: Some(4 * 1024 * 1024 * 1024),
            nano_cpus: Some(2_000_000_000),
            ..Default::default()
        };

        let networking_config = if !self.network_name.is_empty() {
            let mut endpoints = HashMap::new();
            endpoints.insert(self.network_name.clone(), EndpointSettings::default());
            Some(NetworkingConfig {
                endpoints_config: Some(endpoints),
            })
        } else {
            None
        };

        let body = ContainerCreateBody {
            image: Some(self.image.clone()),
            cmd: Some(args),
            labels: Some(labels),
            host_config: Some(host_config),
            networking_config,
            ..Default::default()
        };

        let container_name = format!("sitespeed-{id}");
        let create_opts = CreateContainerOptionsBuilder::default()
            .name(&container_name)
            .build();

        let resp = match self.client.create_container(Some(create_opts), body).await {
            Ok(r) => r,
            Err(err) => {
                observability::fail_span(&span, &format!("failed to create container: {err}"), "");
                return Err(anyhow!("failed to create container: {err}"));
            }
        };

        let container_id = resp.id;
        span.set_attribute("docker.container_id", container_id.clone());

        if let Err(err) = self
            .client
            .start_container(&container_id, None::<StartContainerOptions>)
            .await
        {
            observability::fail_span(&span, &format!("failed to start container: {err}"), "");
            self.remove_container(&container_id).await;
            return Err(anyhow!("failed to start container: {err}"));
        }

        let wait_opts = WaitContainerOptionsBuilder::default()
            .condition("not-running")
            .build();
        let mut wait_stream = self.client.wait_container(&container_id, Some(wait_opts));

        let wait_outcome = tokio::time::timeout(self.timeout, wait_stream.try_next()).await;
        match wait_outcome {
            Ok(Ok(Some(result))) => {
                if result.status_code != 0 {
                    let logs = self.get_container_logs(&container_id).await;
                    let cause = format!(
                        "sitespeed container exited with code {}",
                        result.status_code
                    );
                    observability::fail_span(&span, &cause, &logs);
                    self.remove_container(&container_id).await;
                    return Err(anyhow!("{cause}{LOGS_MARKER}{logs}"));
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                let logs = self.get_container_logs(&container_id).await;
                let cause = format!("error waiting for container: {err}");
                observability::fail_span(&span, &cause, &logs);
                self.stop_container(&container_id).await;
                self.remove_container(&container_id).await;
                return Err(anyhow!("{cause}{LOGS_MARKER}{logs}"));
            }
            Err(_) => {
                let logs = self.get_container_logs(&container_id).await;
                let cause = "error waiting for container: deadline exceeded".to_string();
                observability::fail_span(&span, &cause, &logs);
                self.stop_container(&container_id).await;
                self.remove_container(&container_id).await;
                return Err(anyhow!("{cause}{LOGS_MARKER}{logs}"));
            }
        }

        let local_result_dir = self.result_base_dir.join(id);
        if let Err(err) = fs::remove_dir_all(&local_result_dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::error!("Failed to clean result dir: {err}");
        }
        if let Err(err) = fs::create_dir_all(&local_result_dir) {
            observability::fail_span(&span, &format!("failed to create result dir: {err}"), "");
            self.remove_container(&container_id).await;
            return Err(anyhow!("failed to create result dir: {err}"));
        }

        if let Err(err) = self
            .copy_from_container(&container_id, CONTAINER_OUTPUT_DIR, &local_result_dir)
            .await
        {
            observability::fail_span(
                &span,
                &format!("failed to copy container results: {err}"),
                "",
            );
            self.remove_container(&container_id).await;
            return Err(anyhow!("failed to copy results from container: {err}"));
        }

        self.remove_container(&container_id).await;
        Ok(local_result_dir)
    }

    async fn cleanup_orphaned(&self) -> Result<()> {
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), vec![format!("{LABEL_APP}=true")]);
        let opts = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();

        let containers = self
            .client
            .list_containers(Some(opts))
            .await
            .context("failed to list containers")?;

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let threshold = now_secs - (2 * self.timeout.as_secs() as i64);

        for c in containers {
            let Some(cid) = c.id else { continue };
            let created = c.created.unwrap_or(now_secs);
            if created < threshold {
                let short_id = &cid[..cid.len().min(12)];
                let created_rfc = DateTime::<Utc>::from_timestamp(created, 0)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_default();
                tracing::info!("Cleaning up orphaned container {short_id} (created {created_rfc})");
                self.stop_container(&cid).await;
                self.remove_container(&cid).await;
            }
        }

        Ok(())
    }

    async fn cleanup_stale_result_dirs(&self, max_age_minutes: u64) {
        let base_dir = self.result_base_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_stale_result_dirs_in(&base_dir, max_age_minutes);
        })
        .await;
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}
