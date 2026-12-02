use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::TryStreamExt;
use k8s_openapi::api::core::v1::{
    Container, ContainerStateTerminated, EmptyDirVolumeSource, Pod, PodSpec, ResourceRequirements,
    Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{
    AttachParams, DeleteParams, ListParams, LogParams, PostParams, WatchEvent, WatchParams,
};
use kube::{Api, Client, Config};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::models::ApiAnalyzeRequest;
use crate::observability::{self, LOGS_MARKER};
use crate::runner::{
    CONTAINER_OUTPUT_DIR, LABEL_APP, LABEL_ID, Runner, build_sitespeed_args,
    cleanup_stale_result_dirs_in, configured_image, configured_result_base_dir, extract_tar_bytes,
    parse_analysis_timeout, parse_max_concurrent,
};

#[derive(Debug, Clone, Copy)]
pub struct PodLifecycleTiming {
    pub deletion_timeout: Duration,
    pub deletion_poll_interval: Duration,
    pub create_max_attempts: usize,
}

impl Default for PodLifecycleTiming {
    fn default() -> Self {
        Self {
            deletion_timeout: Duration::from_secs(60),
            deletion_poll_interval: Duration::from_millis(200),
            create_max_attempts: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodApiError {
    NotFound(String),
    AlreadyExists(String),
    Conflict(String),
    Forbidden(String),
    Other(String),
}

impl std::fmt::Display for PodApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::AlreadyExists(m) => write!(f, "already exists: {m}"),
            Self::Conflict(m) => write!(f, "conflict: {m}"),
            Self::Forbidden(m) => write!(f, "forbidden: {m}"),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for PodApiError {}

impl From<kube::Error> for PodApiError {
    fn from(err: kube::Error) -> Self {
        if let kube::Error::Api(ref status) = err {
            return match status.code {
                404 => Self::NotFound(status.message.clone()),
                409 => {
                    if status.reason == "AlreadyExists" {
                        Self::AlreadyExists(status.message.clone())
                    } else {
                        Self::Conflict(status.message.clone())
                    }
                }
                403 => Self::Forbidden(status.message.clone()),
                _ => Self::Other(err.to_string()),
            };
        }
        Self::Other(err.to_string())
    }
}

/// Subset of Kubernetes Pods client used around delete/create race handling.
#[async_trait]
pub trait PodApi: Send + Sync {
    async fn get(&self, name: &str) -> std::result::Result<Pod, PodApiError>;
    async fn create(&self, pod: &Pod) -> std::result::Result<Pod, PodApiError>;
    async fn delete(&self, name: &str) -> std::result::Result<(), PodApiError>;
}

struct KubePodApi {
    api: Api<Pod>,
}

#[async_trait]
impl PodApi for KubePodApi {
    async fn get(&self, name: &str) -> std::result::Result<Pod, PodApiError> {
        self.api.get(name).await.map_err(PodApiError::from)
    }

    async fn create(&self, pod: &Pod) -> std::result::Result<Pod, PodApiError> {
        self.api
            .create(&PostParams::default(), pod)
            .await
            .map_err(PodApiError::from)
    }

    async fn delete(&self, name: &str) -> std::result::Result<(), PodApiError> {
        self.api
            .delete(name, &DeleteParams::default())
            .await
            .map(|_| ())
            .map_err(PodApiError::from)
    }
}

pub struct KubernetesRunner {
    client: Client,
    image: String,
    namespace: String,
    result_base_dir: PathBuf,
    timeout: Duration,
    semaphore: Arc<Semaphore>,
    node_selector: Option<BTreeMap<String, String>>,
    timing: PodLifecycleTiming,
}

impl KubernetesRunner {
    pub async fn new() -> Result<Self> {
        let config = Config::infer()
            .await
            .context("failed to create kubernetes config")?;
        let client = Client::try_from(config).context("failed to create kubernetes client")?;

        let image = configured_image();

        let namespace = env::var("K8S_NAMESPACE")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/namespace")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "default".to_string());

        let result_base_dir = configured_result_base_dir();
        let timeout = parse_analysis_timeout();
        let max_concurrent = parse_max_concurrent();
        let node_selector = parse_node_selector(&env::var("K8S_NODE_SELECTOR").unwrap_or_default());

        fs::create_dir_all(&result_base_dir).context("failed to create result base dir")?;

        Ok(Self {
            client,
            image,
            namespace,
            result_base_dir,
            timeout,
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            node_selector,
            timing: PodLifecycleTiming::default(),
        })
    }

    fn pods_api(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    async fn delete_pod(&self, pod_name: &str) {
        let api = self.pods_api();
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            api.delete(pod_name, &DeleteParams::default()),
        )
        .await;
        match res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::error!("Failed to delete pod {pod_name}: {err}");
            }
            Err(_) => {
                tracing::error!("Timed out deleting pod {pod_name}");
            }
        }
    }

    async fn wait_for_init_container(&self, pod_name: &str) -> Result<()> {
        let pods = self.pods_api();

        loop {
            let pod = match pods.get(pod_name).await {
                Ok(p) => p,
                Err(kube::Error::Api(ref status)) if status.code == 404 => {
                    return Err(anyhow!("pod was deleted unexpectedly"));
                }
                Err(err) => {
                    return Err(anyhow!("failed to get pod: {err}"));
                }
            };

            if pod_ready(&pod)? {
                return Ok(());
            }

            let rv = pod.metadata.resource_version.clone().unwrap_or_default();
            let wp = WatchParams::default().fields(&format!("metadata.name={pod_name}"));

            let mut stream = Box::pin(pods.watch(&wp, &rv).await.context("failed to watch pod")?);

            loop {
                match stream.try_next().await {
                    Ok(Some(WatchEvent::Added(p))) | Ok(Some(WatchEvent::Modified(p))) => {
                        if pod_ready(&p)? {
                            return Ok(());
                        }
                    }
                    Ok(Some(WatchEvent::Deleted(_))) => {
                        return Err(anyhow!("pod was deleted unexpectedly"));
                    }
                    Ok(Some(WatchEvent::Bookmark(_))) => {}
                    Ok(Some(WatchEvent::Error(err))) => {
                        tracing::error!("watch error, re-establishing watch: {err:?}");
                        break;
                    }
                    Ok(None) => {
                        break;
                    }
                    Err(err) => {
                        tracing::error!("watch stream error, re-establishing watch: {err}");
                        break;
                    }
                }
            }
        }
    }

    async fn copy_from_pod(
        &self,
        pod_name: &str,
        container_name: &str,
        src_path: &str,
        dest_dir: &Path,
    ) -> Result<()> {
        let pods = self.pods_api();
        let ap = AttachParams::default()
            .container(container_name)
            .stdout(true)
            .stderr(true)
            .stdin(false)
            .tty(false);

        let mut attached = pods
            .exec(pod_name, ["tar", "cf", "-", "-C", src_path, "."], &ap)
            .await
            .context("failed to start pod exec")?;

        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();

        let stdout_handle = attached.stdout();
        let stderr_handle = attached.stderr();

        let (stdout_res, stderr_res) = tokio::join!(
            async {
                if let Some(mut out) = stdout_handle {
                    out.read_to_end(&mut stdout_buf).await
                } else {
                    Ok(0)
                }
            },
            async {
                if let Some(mut err) = stderr_handle {
                    err.read_to_end(&mut stderr_buf).await
                } else {
                    Ok(0)
                }
            }
        );

        let status = attached.take_status();
        attached.join().await.context("exec stream join failed")?;

        stdout_res.context("failed reading exec stdout")?;
        stderr_res.context("failed reading exec stderr")?;

        if let Some(status_fut) = status
            && let Some(st) = status_fut.await
            && st.status.as_deref() != Some("Success")
        {
            let stderr_str = String::from_utf8_lossy(&stderr_buf);
            return Err(anyhow!(
                "exec failed: {} (stderr: {stderr_str})",
                st.message
                    .unwrap_or_else(|| "non-success status".to_string())
            ));
        }

        let dest = dest_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            extract_tar_bytes(Cursor::new(stdout_buf), &dest, false)
        })
        .await
        .context("tar extraction task panicked")??;

        Ok(())
    }

    async fn get_pod_logs(&self, pod_name: &str) -> String {
        let pods = self.pods_api();
        let lp = LogParams {
            container: Some("sitespeed".to_string()),
            tail_lines: Some(50),
            ..Default::default()
        };

        match tokio::time::timeout(Duration::from_secs(10), pods.logs(pod_name, &lp)).await {
            Ok(Ok(logs)) => logs,
            Ok(Err(err)) => format!("(failed to get logs: {err})"),
            Err(_) => "(failed to get logs: timeout)".to_string(),
        }
    }
}

#[async_trait]
impl Runner for KubernetesRunner {
    async fn run_analysis(&self, id: &str, req: ApiAnalyzeRequest) -> Result<PathBuf> {
        let span = tracing::info_span!(
            "kubernetes.RunAnalysis",
            "analysis.id" = %id,
            "k8s.namespace" = %self.namespace,
            "k8s.image" = %self.image,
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
        let pod_name = format!("sitespeed-{id}");

        let mut labels = BTreeMap::new();
        labels.insert(LABEL_APP.to_string(), "true".to_string());
        labels.insert(LABEL_ID.to_string(), id.to_string());

        let mut requests = BTreeMap::new();
        requests.insert("memory".to_string(), Quantity("2Gi".to_string()));
        requests.insert("cpu".to_string(), Quantity("1".to_string()));

        let mut limits = BTreeMap::new();
        limits.insert("memory".to_string(), Quantity("4Gi".to_string()));
        limits.insert("cpu".to_string(), Quantity("2".to_string()));

        let pod = Pod {
            metadata: ObjectMeta {
                name: Some(pod_name.clone()),
                namespace: Some(self.namespace.clone()),
                labels: Some(labels),
                ..Default::default()
            },
            spec: Some(PodSpec {
                restart_policy: Some("Never".to_string()),
                node_selector: self.node_selector.clone(),
                init_containers: Some(vec![Container {
                    name: "sitespeed".to_string(),
                    image: Some(self.image.clone()),
                    args: Some(args),
                    resources: Some(ResourceRequirements {
                        requests: Some(requests),
                        limits: Some(limits),
                        ..Default::default()
                    }),
                    volume_mounts: Some(vec![
                        VolumeMount {
                            name: "dshm".to_string(),
                            mount_path: "/dev/shm".to_string(),
                            ..Default::default()
                        },
                        VolumeMount {
                            name: "results".to_string(),
                            mount_path: CONTAINER_OUTPUT_DIR.to_string(),
                            ..Default::default()
                        },
                    ]),
                    ..Default::default()
                }]),
                containers: vec![Container {
                    name: "results".to_string(),
                    image: Some("busybox:1.37".to_string()),
                    command: Some(vec![
                        "sh".to_string(),
                        "-c".to_string(),
                        "sleep infinity".to_string(),
                    ]),
                    volume_mounts: Some(vec![VolumeMount {
                        name: "results".to_string(),
                        mount_path: CONTAINER_OUTPUT_DIR.to_string(),
                        read_only: Some(true),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }],
                volumes: Some(vec![
                    Volume {
                        name: "dshm".to_string(),
                        empty_dir: Some(EmptyDirVolumeSource {
                            medium: Some("Memory".to_string()),
                            size_limit: Some(Quantity("2Gi".to_string())),
                        }),
                        ..Default::default()
                    },
                    Volume {
                        name: "results".to_string(),
                        empty_dir: Some(EmptyDirVolumeSource::default()),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let pod_api = KubePodApi {
            api: self.pods_api(),
        };

        let created_pod = match ensure_pod_recreated(&pod_api, &pod, self.timing).await {
            Ok(p) => p,
            Err(err) => {
                observability::fail_span(&span, &format!("failed to create pod: {err}"), "");
                return Err(anyhow!("failed to create pod: {err}"));
            }
        };
        if let Some(name) = &created_pod.metadata.name {
            span.set_attribute("k8s.pod_name", name.clone());
        }

        let wait_res =
            tokio::time::timeout(self.timeout, self.wait_for_init_container(&pod_name)).await;
        match wait_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let logs = self.get_pod_logs(&pod_name).await;
                let err_str = err.to_string();
                observability::fail_span(&span, &err_str, &logs);
                self.delete_pod(&pod_name).await;
                return Err(anyhow!("{err_str}{LOGS_MARKER}{logs}"));
            }
            Err(_) => {
                let logs = self.get_pod_logs(&pod_name).await;
                let cause = "timed out waiting for pod: deadline exceeded".to_string();
                observability::fail_span(&span, &cause, &logs);
                self.delete_pod(&pod_name).await;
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
            self.delete_pod(&pod_name).await;
            return Err(anyhow!("failed to create result dir: {err}"));
        }

        if let Err(err) = self
            .copy_from_pod(
                &pod_name,
                "results",
                CONTAINER_OUTPUT_DIR,
                &local_result_dir,
            )
            .await
        {
            observability::fail_span(&span, &format!("failed to copy pod results: {err}"), "");
            self.delete_pod(&pod_name).await;
            return Err(anyhow!("failed to copy results from pod: {err}"));
        }

        self.delete_pod(&pod_name).await;
        Ok(local_result_dir)
    }

    async fn cleanup_orphaned(&self) -> Result<()> {
        let pods = self.pods_api();
        let lp = ListParams::default().labels(&format!("{LABEL_APP}=true"));
        let list = pods.list(&lp).await.context("failed to list pods")?;

        let threshold = Utc::now() - chrono::Duration::seconds(2 * self.timeout.as_secs() as i64);
        for pod in list.items {
            let Some(name) = pod.metadata.name else {
                continue;
            };
            let Some(ts) = pod.metadata.creation_timestamp else {
                continue;
            };
            let Some(created_dt) = chrono::DateTime::<Utc>::from_timestamp(
                ts.0.as_second(),
                ts.0.subsec_nanosecond() as u32,
            ) else {
                continue;
            };
            if created_dt < threshold {
                tracing::info!(
                    "Cleaning up orphaned pod {name} (created {})",
                    created_dt.to_rfc3339()
                );
                if let Err(err) = pods.delete(&name, &DeleteParams::default()).await {
                    tracing::error!("Failed to delete orphaned pod {name}: {err}");
                }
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

/// Parses a comma-separated list of `key=value` pairs into a node selector map.
/// Returns `None` if the input is empty or contains no valid pairs.
pub fn parse_node_selector(raw: &str) -> Option<BTreeMap<String, String>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    let mut selector = BTreeMap::new();
    for pair in raw.split(',') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() {
            continue;
        }
        selector.insert(key.to_string(), value.to_string());
    }

    if selector.is_empty() {
        None
    } else {
        Some(selector)
    }
}

/// Deletes any existing pod with the same name, waits until it is fully removed,
/// then creates the new pod (retrying on AlreadyExists/Conflict).
pub async fn ensure_pod_recreated(
    pods: &dyn PodApi,
    pod: &Pod,
    timing: PodLifecycleTiming,
) -> Result<Pod> {
    let name = pod.metadata.name.as_deref().unwrap_or_default();
    if let Err(err) = pods.delete(name).await
        && !matches!(err, PodApiError::NotFound(_))
    {
        tracing::error!("Failed to delete existing pod {name}: {err}");
    }

    wait_until_pod_deleted(pods, name, timing).await?;
    create_pod_with_retry(pods, pod, timing).await
}

/// Polls until `get` returns `NotFound` for `pod_name`, or `deletion_timeout` expires.
pub async fn wait_until_pod_deleted(
    pods: &dyn PodApi,
    pod_name: &str,
    timing: PodLifecycleTiming,
) -> Result<()> {
    let poll_fut = async {
        let mut ticker = tokio::time::interval(timing.deletion_poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            match pods.get(pod_name).await {
                Err(PodApiError::NotFound(_)) => return Ok(()),
                Err(err) => {
                    return Err(anyhow!(
                        "failed to get pod {pod_name} while waiting for deletion: {err}"
                    ));
                }
                Ok(_) => {}
            }
            ticker.tick().await;
        }
    };

    tokio::time::timeout(timing.deletion_timeout, poll_fut)
        .await
        .map_err(|_| {
            anyhow!("timed out waiting for pod {pod_name} to be deleted: deadline exceeded")
        })?
}

/// Creates a pod, retrying when the name is still held by a terminating object.
pub async fn create_pod_with_retry(
    pods: &dyn PodApi,
    pod: &Pod,
    timing: PodLifecycleTiming,
) -> Result<Pod> {
    let name = pod.metadata.name.as_deref().unwrap_or_default();
    let mut last_err: Option<PodApiError> = None;

    for attempt in 1..=timing.create_max_attempts {
        match pods.create(pod).await {
            Ok(created) => return Ok(created),
            Err(err @ (PodApiError::AlreadyExists(_) | PodApiError::Conflict(_))) => {
                tracing::error!(
                    "Create pod {name} conflict (attempt {attempt}/{}): {err}",
                    timing.create_max_attempts
                );
                last_err = Some(err);

                if let Err(del_err) = pods.delete(name).await
                    && !matches!(del_err, PodApiError::NotFound(_))
                {
                    tracing::error!("Failed to delete conflicting pod {name}: {del_err}");
                }

                if let Err(wait_err) = wait_until_pod_deleted(pods, name, timing).await {
                    return Err(anyhow!(
                        "{wait_err} (after create conflict: {})",
                        last_err.as_ref().unwrap()
                    ));
                }
            }
            Err(err) => return Err(err.into()),
        }
    }

    Err(anyhow!(
        "failed to create pod after {} attempts: {}",
        timing.create_max_attempts,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

/// Reports whether the analysis has reached the point where results can be copied:
/// the `sitespeed` init container has finished successfully and the `results`
/// sidecar is ready. Returns an error for terminal failure states.
pub fn pod_ready(pod: &Pod) -> Result<bool> {
    let Some(status) = &pod.status else {
        return Ok(false);
    };

    if let Some(init_statuses) = &status.init_container_statuses {
        for cs in init_statuses {
            if cs.name != "sitespeed" {
                continue;
            }
            if let Some(term) = cs.state.as_ref().and_then(|s| s.terminated.as_ref())
                && term.exit_code != 0
            {
                return Err(init_container_failure(term));
            }
        }
    }

    if status.phase.as_deref() == Some("Failed") {
        return Err(pod_failed_error(pod));
    }

    if let Some(statuses) = &status.container_statuses {
        for cs in statuses {
            if cs.name == "results" && cs.ready {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

fn init_container_failure(term: &ContainerStateTerminated) -> anyhow::Error {
    let mut msg = format!(
        "sitespeed init container failed with exit code {}",
        term.exit_code
    );
    if let Some(reason) = term
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        msg.push_str(&format!(" ({reason})"));
    }
    if let Some(detail) = term
        .message
        .as_deref()
        .map(|m| one_line(m, 300))
        .filter(|s| !s.is_empty())
    {
        msg.push_str(&format!(": {detail}"));
    }
    anyhow!(msg)
}

fn pod_failed_error(pod: &Pod) -> anyhow::Error {
    let mut msg = "sitespeed pod failed".to_string();
    if let Some(status) = &pod.status {
        if let Some(reason) = status
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            msg.push_str(&format!(" ({reason})"));
        }
        if let Some(detail) = status
            .message
            .as_deref()
            .map(|m| one_line(m, 300))
            .filter(|s| !s.is_empty())
        {
            msg.push_str(&format!(": {detail}"));
        }
    }
    anyhow!(msg)
}

fn one_line(text: &str, limit: usize) -> String {
    let mut text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    if let Some(i) = text.find(['\r', '\n']) {
        text = text[..i].trim();
    }
    if limit > 0 && text.len() > limit {
        let mut end = limit;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text = &text[..end];
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{ContainerState, ContainerStatus, PodStatus};
    use std::sync::Mutex;

    struct StubPods {
        state: Mutex<StubState>,
    }

    #[derive(Default)]
    struct StubState {
        exists: bool,
        terminating: bool,
        get_calls: usize,
        create_calls: usize,
        delete_calls: usize,
        after_gets_gone: usize,
        create_fail_times: usize,
        create_err: Option<PodApiError>,
    }

    impl StubPods {
        fn new(state: StubState) -> Self {
            Self {
                state: Mutex::new(state),
            }
        }
    }

    #[async_trait]
    impl PodApi for StubPods {
        async fn get(&self, name: &str) -> std::result::Result<Pod, PodApiError> {
            let mut s = self.state.lock().unwrap();
            s.get_calls += 1;
            if s.after_gets_gone > 0 && s.get_calls >= s.after_gets_gone {
                s.exists = false;
                s.terminating = false;
            }
            if !s.exists {
                return Err(PodApiError::NotFound(name.to_string()));
            }
            Ok(Pod {
                metadata: ObjectMeta {
                    name: Some(name.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
        }

        async fn delete(&self, name: &str) -> std::result::Result<(), PodApiError> {
            let mut s = self.state.lock().unwrap();
            s.delete_calls += 1;
            if !s.exists {
                return Err(PodApiError::NotFound(name.to_string()));
            }
            s.terminating = true;
            if s.after_gets_gone == 0 {
                s.exists = false;
                s.terminating = false;
            }
            Ok(())
        }

        async fn create(&self, pod: &Pod) -> std::result::Result<Pod, PodApiError> {
            let mut s = self.state.lock().unwrap();
            s.create_calls += 1;
            if let Some(err) = s.create_err.clone() {
                return Err(err);
            }
            let name = pod.metadata.name.clone().unwrap_or_default();
            if s.exists || s.terminating {
                return Err(PodApiError::AlreadyExists(name));
            }
            if s.create_fail_times > 0 {
                s.create_fail_times -= 1;
                return Err(PodApiError::AlreadyExists(name));
            }
            s.exists = true;
            Ok(pod.clone())
        }
    }

    fn fast_timing() -> PodLifecycleTiming {
        PodLifecycleTiming {
            deletion_timeout: Duration::from_secs(5),
            deletion_poll_interval: Duration::from_millis(1),
            create_max_attempts: 5,
        }
    }

    #[test]
    fn test_parse_node_selector() {
        assert_eq!(parse_node_selector(""), None);
        assert_eq!(parse_node_selector("   "), None);
        assert_eq!(
            parse_node_selector("disktype=ssd"),
            Some(BTreeMap::from([("disktype".into(), "ssd".into())]))
        );
        assert_eq!(
            parse_node_selector("disktype=ssd,pool=ci"),
            Some(BTreeMap::from([
                ("disktype".into(), "ssd".into()),
                ("pool".into(), "ci".into()),
            ]))
        );
        assert_eq!(
            parse_node_selector(" disktype = ssd , pool = ci "),
            Some(BTreeMap::from([
                ("disktype".into(), "ssd".into()),
                ("pool".into(), "ci".into()),
            ]))
        );
        assert_eq!(
            parse_node_selector("=ssd,pool=ci"),
            Some(BTreeMap::from([("pool".into(), "ci".into())]))
        );
        assert_eq!(
            parse_node_selector("broken,pool=ci"),
            Some(BTreeMap::from([("pool".into(), "ci".into())]))
        );
        assert_eq!(
            parse_node_selector("drain="),
            Some(BTreeMap::from([("drain".into(), "".into())]))
        );
    }

    #[test]
    fn test_pod_ready() {
        let init_ok = ContainerStatus {
            name: "sitespeed".to_string(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: 0,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let results_ready = ContainerStatus {
            name: "results".to_string(),
            ready: true,
            ..Default::default()
        };

        // Init running, not ready yet
        let pod = Pod {
            status: Some(PodStatus {
                phase: Some("Pending".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!pod_ready(&pod).unwrap());

        // Init done, sidecar not ready yet
        let pod = Pod {
            status: Some(PodStatus {
                init_container_statuses: Some(vec![init_ok.clone()]),
                container_statuses: Some(vec![ContainerStatus {
                    name: "results".to_string(),
                    ready: false,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!pod_ready(&pod).unwrap());

        // Ready
        let pod = Pod {
            status: Some(PodStatus {
                init_container_statuses: Some(vec![init_ok]),
                container_statuses: Some(vec![results_ready]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(pod_ready(&pod).unwrap());

        // Init container failed
        let pod = Pod {
            status: Some(PodStatus {
                init_container_statuses: Some(vec![ContainerStatus {
                    name: "sitespeed".to_string(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(pod_ready(&pod).is_err());

        // Init container OOM
        let pod = Pod {
            status: Some(PodStatus {
                init_container_statuses: Some(vec![ContainerStatus {
                    name: "sitespeed".to_string(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: 137,
                            reason: Some("OOMKilled".to_string()),
                            message: Some("Container exceeded memory limit".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = pod_ready(&pod).unwrap_err();
        assert_eq!(
            err.to_string(),
            "sitespeed init container failed with exit code 137 (OOMKilled): Container exceeded memory limit"
        );

        // Pod failed phase
        let pod = Pod {
            status: Some(PodStatus {
                phase: Some("Failed".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(pod_ready(&pod).is_err());

        // Pod evicted for memory
        let pod = Pod {
            status: Some(PodStatus {
                phase: Some("Failed".to_string()),
                reason: Some("Evicted".to_string()),
                message: Some("The node was low on resource: memory.".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = pod_ready(&pod).unwrap_err();
        assert_eq!(
            err.to_string(),
            "sitespeed pod failed (Evicted): The node was low on resource: memory."
        );
    }

    #[tokio::test]
    async fn test_wait_until_pod_deleted() {
        let timing = fast_timing();

        // Already gone
        let pods = StubPods::new(StubState {
            exists: false,
            ..Default::default()
        });
        wait_until_pod_deleted(&pods, "sitespeed-abc", timing)
            .await
            .unwrap();
        assert!(pods.state.lock().unwrap().get_calls >= 1);

        // Waits until terminating pod is gone
        let pods = StubPods::new(StubState {
            exists: true,
            terminating: true,
            after_gets_gone: 3,
            ..Default::default()
        });
        wait_until_pod_deleted(&pods, "sitespeed-abc", timing)
            .await
            .unwrap();
        assert!(pods.state.lock().unwrap().get_calls >= 3);
        assert!(!pods.state.lock().unwrap().exists);

        // Times out while still present
        let pods = StubPods::new(StubState {
            exists: true,
            terminating: true,
            ..Default::default()
        });
        let short = PodLifecycleTiming {
            deletion_timeout: Duration::from_millis(20),
            deletion_poll_interval: Duration::from_millis(1),
            create_max_attempts: 5,
        };
        let err = wait_until_pod_deleted(&pods, "sitespeed-abc", short)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out waiting for pod"));
    }

    #[tokio::test]
    async fn test_create_pod_with_retry() {
        let timing = fast_timing();
        let make_pod = || Pod {
            metadata: ObjectMeta {
                name: Some("sitespeed-abc".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        // Succeeds immediately
        let pods = StubPods::new(StubState::default());
        let got = create_pod_with_retry(&pods, &make_pod(), timing)
            .await
            .unwrap();
        assert_eq!(got.metadata.name.as_deref(), Some("sitespeed-abc"));
        assert_eq!(pods.state.lock().unwrap().create_calls, 1);

        // Retries while terminating
        let pods = StubPods::new(StubState {
            exists: true,
            terminating: true,
            after_gets_gone: 2,
            create_fail_times: 1,
            ..Default::default()
        });
        let got = create_pod_with_retry(&pods, &make_pod(), timing)
            .await
            .unwrap();
        assert_eq!(got.metadata.name.as_deref(), Some("sitespeed-abc"));
        assert!(pods.state.lock().unwrap().create_calls >= 2);
        assert!(pods.state.lock().unwrap().delete_calls >= 1);

        // Non-conflict error not retried
        let pods = StubPods::new(StubState {
            create_err: Some(PodApiError::Forbidden("denied".to_string())),
            ..Default::default()
        });
        let err = create_pod_with_retry(&pods, &make_pod(), timing)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("forbidden"));
        assert_eq!(pods.state.lock().unwrap().create_calls, 1);
    }

    #[tokio::test]
    async fn test_ensure_pod_recreated() {
        let timing = fast_timing();
        let pod = Pod {
            metadata: ObjectMeta {
                name: Some("sitespeed-shopmon-prod-environment-1".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        // Deletes terminating pod then creates
        let pods = StubPods::new(StubState {
            exists: true,
            terminating: true,
            after_gets_gone: 3,
            ..Default::default()
        });
        let got = ensure_pod_recreated(&pods, &pod, timing).await.unwrap();
        assert_eq!(got.metadata.name, pod.metadata.name);
        {
            let s = pods.state.lock().unwrap();
            assert!(s.delete_calls >= 1);
            assert!(s.create_calls >= 1);
            assert!(s.exists);
        }

        // Creates when no prior pod
        let pods = StubPods::new(StubState::default());
        let got = ensure_pod_recreated(&pods, &pod, timing).await.unwrap();
        assert_eq!(got.metadata.name, pod.metadata.name);
        assert_eq!(pods.state.lock().unwrap().create_calls, 1);
    }
}
