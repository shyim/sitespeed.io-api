use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 8080;
pub const DEFAULT_SERVICE_NAME: &str = "sitespeed-api";
pub const DEFAULT_S3_BUCKET: &str = "sitespeed-results";
pub const DEFAULT_SITESPEED_IMAGE: &str = "sitespeedio/sitespeed.io:latest";
pub const DEFAULT_RESULT_BASE_DIR: &str = "/tmp/sitespeed-results";
pub const DEFAULT_ANALYSIS_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_MAX_CONCURRENT: usize = 5;
pub const DEFAULT_K8S_NAMESPACE: &str = "default";

const K8S_SERVICEACCOUNT_NAMESPACE_PATH: &str =
    "/var/run/secrets/kubernetes.io/serviceaccount/namespace";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunnerType {
    #[default]
    Docker,
    Kubernetes,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthConfig {
    pub auth_token: Option<String>,
    pub result_auth_secret: Option<String>,
    pub result_auth_ttl: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageConfig {
    pub service_url: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket_name: String,
    pub disable_payload_signing: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            service_url: String::new(),
            access_key: String::new(),
            secret_key: String::new(),
            bucket_name: DEFAULT_S3_BUCKET.to_string(),
            disable_payload_signing: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerConfig {
    pub image: String,
    pub result_base_dir: PathBuf,
    pub timeout: Duration,
    pub max_concurrent: usize,
    pub docker_network: String,
    pub k8s_namespace: String,
    pub k8s_node_selector: Option<BTreeMap<String, String>>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_SITESPEED_IMAGE.to_string(),
            result_base_dir: PathBuf::from(DEFAULT_RESULT_BASE_DIR),
            timeout: DEFAULT_ANALYSIS_TIMEOUT,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            docker_network: String::new(),
            k8s_namespace: DEFAULT_K8S_NAMESPACE.to_string(),
            k8s_node_selector: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservabilityConfig {
    pub service_name: String,
    pub tracing_enabled: bool,
    pub dd_env: Option<String>,
    pub dd_version: Option<String>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            service_name: DEFAULT_SERVICE_NAME.to_string(),
            tracing_enabled: false,
            dd_env: None,
            dd_version: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub port: u16,
    pub runner_type: RunnerType,
    pub auth: AuthConfig,
    pub storage: StorageConfig,
    pub runner: RunnerConfig,
    pub observability: ObservabilityConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            runner_type: RunnerType::default(),
            auth: AuthConfig::default(),
            storage: StorageConfig::default(),
            runner: RunnerConfig::default(),
            observability: ObservabilityConfig::default(),
        }
    }
}

impl AppConfig {
    /// Loads the complete application configuration from process environment
    /// variables (plus the in-cluster Kubernetes namespace file when present).
    pub fn from_env() -> Self {
        let in_cluster_ns = fs::read_to_string(K8S_SERVICEACCOUNT_NAMESPACE_PATH)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self::from_lookup(|key| env::var(key).ok(), in_cluster_ns)
    }

    /// Loads configuration using a custom lookup function so tests can verify
    /// all environment variable parsing without mutating process state.
    pub fn from_lookup<F>(lookup: F, in_cluster_namespace: Option<String>) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let non_empty = |key: &str| lookup(key).filter(|v| !v.is_empty());

        let port = non_empty("PORT")
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);

        let runner_type = match non_empty("RUNNER_TYPE").as_deref() {
            Some("kubernetes") => RunnerType::Kubernetes,
            _ => RunnerType::Docker,
        };

        let auth = AuthConfig {
            auth_token: non_empty("AUTH_TOKEN"),
            result_auth_secret: non_empty("RESULT_AUTH_SECRET"),
            result_auth_ttl: non_empty("RESULT_AUTH_TTL")
                .and_then(|v| humantime::parse_duration(&v).ok())
                .filter(|d| !d.is_zero()),
        };

        let storage = StorageConfig {
            service_url: lookup("S3_SERVICE_URL").unwrap_or_default(),
            access_key: lookup("S3_ACCESS_KEY").unwrap_or_default(),
            secret_key: lookup("S3_SECRET_KEY").unwrap_or_default(),
            bucket_name: non_empty("S3_BUCKET_NAME")
                .unwrap_or_else(|| DEFAULT_S3_BUCKET.to_string()),
            disable_payload_signing: lookup("S3_DISABLE_PAYLOAD_SIGNING")
                .map(|v| v != "false")
                .unwrap_or(true),
        };

        let timeout = non_empty("ANALYSIS_TIMEOUT")
            .or_else(|| non_empty("DOCKER_TIMEOUT"))
            .and_then(|v| humantime::parse_duration(&v).ok())
            .unwrap_or(DEFAULT_ANALYSIS_TIMEOUT);

        let max_concurrent = non_empty("MAX_CONCURRENT_ANALYSES")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_CONCURRENT);

        let k8s_namespace = non_empty("K8S_NAMESPACE")
            .or(in_cluster_namespace)
            .unwrap_or_else(|| DEFAULT_K8S_NAMESPACE.to_string());

        let runner = RunnerConfig {
            image: non_empty("SITESPEED_IMAGE")
                .unwrap_or_else(|| DEFAULT_SITESPEED_IMAGE.to_string()),
            result_base_dir: non_empty("RESULT_BASE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_RESULT_BASE_DIR)),
            timeout,
            max_concurrent,
            docker_network: lookup("DOCKER_NETWORK").unwrap_or_default(),
            k8s_namespace,
            k8s_node_selector: parse_node_selector(
                &lookup("K8S_NODE_SELECTOR").unwrap_or_default(),
            ),
        };

        let tracing_enabled = non_empty("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
            || non_empty("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some();

        let observability = ObservabilityConfig {
            service_name: non_empty("OTEL_SERVICE_NAME")
                .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string()),
            tracing_enabled,
            dd_env: non_empty("DD_ENV"),
            dd_version: non_empty("DD_VERSION"),
        };

        Self {
            port,
            runner_type,
            auth,
            storage,
            runner,
            observability,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load(vars: &[(&str, &str)], in_cluster_ns: Option<&str>) -> AppConfig {
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        AppConfig::from_lookup(
            |k| map.get(k).map(|v| (*v).to_string()),
            in_cluster_ns.map(str::to_string),
        )
    }

    #[test]
    fn test_defaults() {
        let cfg = load(&[], None);
        assert_eq!(cfg, AppConfig::default());
        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.runner_type, RunnerType::Docker);
        assert_eq!(cfg.storage.bucket_name, "sitespeed-results");
        assert!(cfg.storage.disable_payload_signing);
        assert_eq!(cfg.runner.image, "sitespeedio/sitespeed.io:latest");
        assert_eq!(
            cfg.runner.result_base_dir,
            PathBuf::from("/tmp/sitespeed-results")
        );
        assert_eq!(cfg.runner.timeout, Duration::from_secs(300));
        assert_eq!(cfg.runner.max_concurrent, 5);
        assert_eq!(cfg.runner.k8s_namespace, "default");
        assert_eq!(cfg.observability.service_name, "sitespeed-api");
        assert!(!cfg.observability.tracing_enabled);
    }

    #[test]
    fn test_full_env_override() {
        let cfg = load(
            &[
                ("PORT", "9090"),
                ("RUNNER_TYPE", "kubernetes"),
                ("AUTH_TOKEN", "api-secret"),
                ("RESULT_AUTH_SECRET", "link-secret"),
                ("RESULT_AUTH_TTL", "24h"),
                ("S3_SERVICE_URL", "https://s3.example.com"),
                ("S3_ACCESS_KEY", "ak"),
                ("S3_SECRET_KEY", "sk"),
                ("S3_BUCKET_NAME", "custom-bucket"),
                ("S3_DISABLE_PAYLOAD_SIGNING", "false"),
                ("SITESPEED_IMAGE", "custom/image:1.0"),
                ("RESULT_BASE_DIR", "/var/tmp/results"),
                ("ANALYSIS_TIMEOUT", "120s"),
                ("DOCKER_TIMEOUT", "60s"),
                ("MAX_CONCURRENT_ANALYSES", "12"),
                ("DOCKER_NETWORK", "custom-net"),
                ("K8S_NAMESPACE", "perf"),
                ("K8S_NODE_SELECTOR", "disktype=ssd,pool=ci"),
                ("OTEL_SERVICE_NAME", "custom-svc"),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel:4318"),
                ("DD_ENV", "prod"),
                ("DD_VERSION", "1.2.3"),
            ],
            Some("ignored-in-cluster-ns"),
        );

        assert_eq!(cfg.port, 9090);
        assert_eq!(cfg.runner_type, RunnerType::Kubernetes);
        assert_eq!(cfg.auth.auth_token.as_deref(), Some("api-secret"));
        assert_eq!(cfg.auth.result_auth_secret.as_deref(), Some("link-secret"));
        assert_eq!(
            cfg.auth.result_auth_ttl,
            Some(Duration::from_secs(24 * 3600))
        );
        assert_eq!(cfg.storage.service_url, "https://s3.example.com");
        assert_eq!(cfg.storage.access_key, "ak");
        assert_eq!(cfg.storage.secret_key, "sk");
        assert_eq!(cfg.storage.bucket_name, "custom-bucket");
        assert!(!cfg.storage.disable_payload_signing);
        assert_eq!(cfg.runner.image, "custom/image:1.0");
        assert_eq!(
            cfg.runner.result_base_dir,
            PathBuf::from("/var/tmp/results")
        );
        assert_eq!(cfg.runner.timeout, Duration::from_secs(120));
        assert_eq!(cfg.runner.max_concurrent, 12);
        assert_eq!(cfg.runner.docker_network, "custom-net");
        assert_eq!(cfg.runner.k8s_namespace, "perf");
        assert_eq!(
            cfg.runner.k8s_node_selector,
            Some(BTreeMap::from([
                ("disktype".into(), "ssd".into()),
                ("pool".into(), "ci".into()),
            ]))
        );
        assert_eq!(cfg.observability.service_name, "custom-svc");
        assert!(cfg.observability.tracing_enabled);
        assert_eq!(cfg.observability.dd_env.as_deref(), Some("prod"));
        assert_eq!(cfg.observability.dd_version.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn test_fallbacks_and_invalid_values() {
        // Deprecated DOCKER_TIMEOUT used when ANALYSIS_TIMEOUT is absent,
        // in-cluster namespace used when K8S_NAMESPACE is absent,
        // OTEL_EXPORTER_OTLP_TRACES_ENDPOINT enables tracing,
        // invalid/zero numeric values fall back to defaults.
        let cfg = load(
            &[
                ("PORT", "not-a-port"),
                ("DOCKER_TIMEOUT", "45s"),
                ("MAX_CONCURRENT_ANALYSES", "0"),
                ("RESULT_AUTH_TTL", "0s"),
                (
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "http://otel:4318/v1/traces",
                ),
            ],
            Some("my-cluster-ns"),
        );

        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.runner.timeout, Duration::from_secs(45));
        assert_eq!(cfg.runner.max_concurrent, 5);
        assert_eq!(cfg.auth.result_auth_ttl, None);
        assert_eq!(cfg.runner.k8s_namespace, "my-cluster-ns");
        assert!(cfg.observability.tracing_enabled);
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
}
