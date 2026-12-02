use std::env;
use std::io::{self, Write};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use chrono::Utc;
use opentelemetry::global;
use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry::trace::{Span as OtelSpan, Status, TraceContextExt};
use opentelemetry::{KeyValue, Value as OtelValue};
use opentelemetry_otlp::SpanExporter;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use opentelemetry_sdk::trace::SdkTracerProvider;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

pub const SERVICE_NAME: &str = "sitespeed-api";

/// Separates an analysis failure cause from the pod or container log tail appended
/// to the returned error.
pub const LOGS_MARKER: &str = "\nLogs:\n";
const LOG_TAIL_LIMIT: usize = 2048;
const STATUS_LIMIT: usize = 512;
pub const POD_LOG_ATTR_KEY: &str = "sitespeed.pod_log";

pub struct ObservabilityGuard {
    provider: Option<SdkTracerProvider>,
}

impl ObservabilityGuard {
    pub fn shutdown(&mut self) -> Result<()> {
        if let Some(provider) = self.provider.take() {
            provider
                .shutdown()
                .map_err(|e| anyhow::anyhow!("shutdown OpenTelemetry provider: {e}"))?;
        }
        Ok(())
    }
}

impl Drop for ObservabilityGuard {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

pub fn configured_service_name() -> String {
    env::var("OTEL_SERVICE_NAME")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| SERVICE_NAME.to_string())
}

pub fn tracing_configured() -> bool {
    [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    ]
    .iter()
    .any(|k| env::var(k).ok().is_some_and(|v| !v.is_empty()))
}

pub fn datadog_status(level: &Level) -> &'static str {
    match *level {
        Level::TRACE | Level::DEBUG => "debug",
        Level::INFO => "info",
        Level::WARN => "warn",
        Level::ERROR => "error",
    }
}

pub fn setup() -> Result<ObservabilityGuard> {
    let service = configured_service_name();

    global::set_text_map_propagator(TextMapCompositePropagator::new(vec![
        Box::new(TraceContextPropagator::new()),
        Box::new(BaggagePropagator::new()),
    ]));

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(
            "info,hyper=warn,h2=warn,tower=warn,kube_client=warn,aws_smithy_runtime=warn,aws_sdk_s3=warn",
        )
    });

    let dd_layer = DatadogJsonLayer::new(
        io::stderr,
        service.clone(),
        env::var("DD_ENV").ok().filter(|v| !v.is_empty()),
        env::var("DD_VERSION").ok().filter(|v| !v.is_empty()),
    );

    if !tracing_configured() {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(dd_layer)
            .try_init();
        return Ok(ObservabilityGuard { provider: None });
    }

    let exporter = SpanExporter::builder()
        .with_http()
        .build()
        .context("create OTLP trace exporter")?;

    let resource = Resource::builder()
        .with_service_name(service.clone())
        .build();

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build();

    global::set_tracer_provider(provider.clone());

    let tracer = opentelemetry::trace::TracerProvider::tracer(&provider, service);
    let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(otel_layer)
        .with(dd_layer)
        .try_init();

    tracing::info!("OpenTelemetry tracing enabled");

    Ok(ObservabilityGuard {
        provider: Some(provider),
    })
}

/// Records `err` on the active tracing/OpenTelemetry span using the failure cause
/// as the error status description, and attaches a tail of the sitespeed pod or
/// container logs.
pub fn fail_span(span: &Span, err: &str, logs: &str) {
    let (cause, embedded) = split_failure(err);
    let effective_logs = if logs.is_empty() {
        embedded.as_str()
    } else {
        logs
    };

    span.set_status(Status::error(cause.clone()));
    span.set_attribute("exception.message", cause);
    let tail = log_tail(effective_logs, LOG_TAIL_LIMIT);
    if !tail.is_empty() {
        span.set_attribute(POD_LOG_ATTR_KEY, tail);
    }
}

/// Direct OpenTelemetry span variant of `fail_span`.
pub fn fail_otel_span(span: &mut impl OtelSpan, err: &str, logs: &str) {
    let (cause, embedded) = split_failure(err);
    let effective_logs = if logs.is_empty() {
        embedded.as_str()
    } else {
        logs
    };

    let io_err = io::Error::other(cause.clone());
    span.record_error(&io_err);
    let tail = log_tail(effective_logs, LOG_TAIL_LIMIT);
    if !tail.is_empty() {
        span.set_attribute(KeyValue::new(POD_LOG_ATTR_KEY, OtelValue::from(tail)));
    }
    span.set_status(Status::error(cause));
}

/// Logs one structured error event whose message is the failure cause, placing the
/// pod/container log tail in the `sitespeed.pod_log` attribute.
pub fn log_failure(err: &str) {
    let (cause, logs) = split_failure(err);
    let tail = log_tail(&logs, LOG_TAIL_LIMIT);
    if !tail.is_empty() {
        tracing::error!(
            "sitespeed.pod_log" = %tail,
            "sitespeed analysis failed: {cause}"
        );
    } else {
        tracing::error!("sitespeed analysis failed: {cause}");
    }
}

/// Separates a returned analysis error into its cause and any pod logs appended
/// after `LOGS_MARKER`.
pub fn split_failure(text: &str) -> (String, String) {
    if text.is_empty() {
        return (String::new(), String::new());
    }
    match text.split_once(LOGS_MARKER) {
        None => (
            clip(first_line(text), STATUS_LIMIT).to_string(),
            String::new(),
        ),
        Some((cause, logs)) => (
            clip(first_line(cause), STATUS_LIMIT).to_string(),
            logs.to_string(),
        ),
    }
}

/// Keeps the end of `logs` within a byte budget of `limit`, starting on a line
/// boundary when one fits.
pub fn log_tail(logs: &str, limit: usize) -> String {
    let logs = logs.trim();
    if logs.is_empty() || limit == 0 {
        return String::new();
    }
    if logs.len() <= limit {
        return logs.to_string();
    }
    let mut start = logs.len() - limit;
    while start < logs.len() && !logs.is_char_boundary(start) {
        start += 1;
    }
    let tail = &logs[start..];
    if let Some(i) = tail.find('\n')
        && i < tail.len() - 1
    {
        return tail[i + 1..].trim().to_string();
    }
    tail.to_string()
}

fn first_line(text: &str) -> &str {
    let text = text.trim();
    match text.find('\n') {
        Some(i) => text[..i].trim(),
        None => text,
    }
}

fn clip(text: &str, limit: usize) -> &str {
    if limit == 0 || text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Custom tracing Layer that emits single-line Datadog-friendly JSON logs and
/// enriches log lines with `dd.trace_id` and `dd.span_id` whenever an active
/// OpenTelemetry span context is present.
pub struct DatadogJsonLayer<W> {
    make_writer: Arc<dyn Fn() -> W + Send + Sync>,
    service: String,
    env: Option<String>,
    version: Option<String>,
}

impl<W: Write> DatadogJsonLayer<W> {
    pub fn new<F>(
        make_writer: F,
        service: String,
        env: Option<String>,
        version: Option<String>,
    ) -> Self
    where
        F: Fn() -> W + Send + Sync + 'static,
    {
        Self {
            make_writer: Arc::new(make_writer),
            service,
            env,
            version,
        }
    }
}

struct JsonFieldVisitor {
    message: Option<String>,
    fields: Map<String, Value>,
}

impl JsonFieldVisitor {
    fn new() -> Self {
        Self {
            message: None,
            fields: Map::new(),
        }
    }

    fn insert_field(&mut self, name: &str, value: Value) {
        if name == "message" {
            self.message = match value {
                Value::String(s) => Some(s),
                other => Some(other.to_string()),
            };
            return;
        }
        // Group `http.*` and `network.client.*` into nested JSON objects to match
        // Datadog standard attributes (and the original slog.Group schema).
        if let Some(rest) = name.strip_prefix("http.") {
            let entry = self
                .fields
                .entry("http".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(map) = entry {
                map.insert(rest.to_string(), value);
            }
            return;
        }
        if let Some(rest) = name.strip_prefix("network.client.") {
            let network = self
                .fields
                .entry("network".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(net_map) = network {
                let client = net_map
                    .entry("client".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(client_map) = client {
                    client_map.insert(rest.to_string(), value);
                }
            }
            return;
        }

        self.fields.insert(name.to_string(), value);
    }
}

impl Visit for JsonFieldVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert_field(field.name(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert_field(field.name(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert_field(field.name(), Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert_field(field.name(), Value::from(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert_field(field.name(), Value::from(value));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert_field(field.name(), Value::from(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.insert_field(field.name(), Value::from(format!("{value:?}")));
    }
}

impl<S, W> Layer<S> for DatadogJsonLayer<W>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: Write + 'static,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut record = Map::new();
        record.insert(
            "timestamp".to_string(),
            Value::from(Utc::now().to_rfc3339()),
        );
        record.insert(
            "status".to_string(),
            Value::from(datadog_status(event.metadata().level())),
        );
        record.insert("service".to_string(), Value::from(self.service.clone()));
        record.insert("source".to_string(), Value::from(self.service.clone()));
        record.insert("logger.name".to_string(), Value::from(self.service.clone()));

        if let Some(env_val) = &self.env {
            record.insert("env".to_string(), Value::from(env_val.clone()));
        }
        if let Some(version_val) = &self.version {
            record.insert("version".to_string(), Value::from(version_val.clone()));
        }

        let mut visitor = JsonFieldVisitor::new();
        event.record(&mut visitor);

        if let Some(msg) = visitor.message {
            record.insert("message".to_string(), Value::from(msg));
        }
        for (k, v) in visitor.fields {
            record.insert(k, v);
        }

        // Extract OpenTelemetry trace/span IDs from the active tracing span's
        // OpenTelemetry context, falling back to the ambient OpenTelemetry context.
        let mut trace_pair: Option<(String, String)> = None;
        let current_otel = Span::current().context();
        {
            let span_ref = current_otel.span();
            let span_ctx = span_ref.span_context();
            if span_ctx.is_valid() {
                trace_pair = Some((
                    span_ctx.trace_id().to_string(),
                    span_ctx.span_id().to_string(),
                ));
            }
        }
        if trace_pair.is_none() {
            let otel_ctx = opentelemetry::Context::current();
            let span_ref = otel_ctx.span();
            let span_ctx = span_ref.span_context();
            if span_ctx.is_valid() {
                trace_pair = Some((
                    span_ctx.trace_id().to_string(),
                    span_ctx.span_id().to_string(),
                ));
            }
        }

        if let Some((trace_id, span_id)) = trace_pair {
            record.insert("dd.trace_id".to_string(), Value::from(trace_id));
            record.insert("dd.span_id".to_string(), Value::from(span_id));
        }

        if let Ok(line) = serde_json::to_string(&Value::Object(record)) {
            let mut writer = (self.make_writer)();
            let _ = writeln!(writer, "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{Tracer, TracerProvider};
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::trace::{SpanData, SpanProcessor};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Default, Debug)]
    struct SpanRecorder {
        ended: Arc<Mutex<Vec<SpanData>>>,
    }

    impl SpanProcessor for SpanRecorder {
        fn on_start(
            &self,
            _span: &mut opentelemetry_sdk::trace::Span,
            _cx: &opentelemetry::Context,
        ) {
        }
        fn on_end(&self, span: SpanData) {
            self.ended.lock().unwrap().push(span);
        }
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _timeout: std::time::Duration) -> OTelSdkResult {
            Ok(())
        }
    }

    #[test]
    fn test_trace_handler_adds_trace_context() {
        let provider = SdkTracerProvider::builder().build();
        let tracer = provider.tracer("test");

        let buf = BufWriter::default();
        let buf_clone = buf.clone();
        let layer = DatadogJsonLayer::new(
            move || buf_clone.clone(),
            "sitespeed-api".to_string(),
            None,
            None,
        );
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let subscriber = tracing_subscriber::registry().with(otel_layer).with(layer);

        let mut expected_trace_id = String::new();
        let mut expected_span_id = String::new();

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("span");
            let _enter = span.enter();
            let cx = span.context();
            let span_ref = cx.span();
            let sc = span_ref.span_context();
            expected_trace_id = sc.trace_id().to_string();
            expected_span_id = sc.span_id().to_string();
            tracing::info!("hello world");
        });

        let output = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let record: Value = serde_json::from_str(output.trim()).unwrap();

        assert_eq!(record["message"], "hello world");
        assert_eq!(record["status"], "info");
        assert_eq!(record["dd.trace_id"], expected_trace_id);
        assert_eq!(record["dd.span_id"], expected_span_id);
        assert!(record.get("timestamp").is_some());

        let _ = provider.shutdown();
    }

    #[test]
    fn test_trace_handler_without_trace() {
        let buf = BufWriter::default();
        let buf_clone = buf.clone();
        let layer = DatadogJsonLayer::new(
            move || buf_clone.clone(),
            "sitespeed-api".to_string(),
            None,
            None,
        );
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("no trace");
        });

        let output = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let record: Value = serde_json::from_str(output.trim()).unwrap();

        assert_eq!(record["message"], "no trace");
        assert_eq!(record["status"], "info");
        assert!(record.get("dd.trace_id").is_none());
        assert!(record.get("dd.span_id").is_none());
    }

    #[test]
    fn test_split_failure_and_log_tail() {
        let err = format!(
            "sitespeed init container failed with exit code 137 (OOMKilled){LOGS_MARKER}first\nlast line"
        );
        let (cause, logs) = split_failure(&err);
        assert_eq!(
            cause,
            "sitespeed init container failed with exit code 137 (OOMKilled)"
        );
        assert_eq!(logs, "first\nlast line");
        assert_eq!(log_tail(&logs, "last line".len()), "last line");

        let (cause, logs) = split_failure("timed out waiting for pod: context deadline exceeded");
        assert_eq!(
            cause,
            "timed out waiting for pod: context deadline exceeded"
        );
        assert!(logs.is_empty());
    }

    #[test]
    fn test_fail_span_records_cause_and_log_tail() {
        let rec = SpanRecorder::default();
        let provider = SdkTracerProvider::builder()
            .with_span_processor(rec.clone())
            .build();
        let tracer = provider.tracer("test");

        let mut span = tracer.start("kubernetes.RunAnalysis");
        let err = format!(
            "sitespeed init container failed with exit code 137 (OOMKilled){LOGS_MARKER}ignored\nchrome: out of memory"
        );
        fail_otel_span(&mut span, &err, "");
        span.end();

        let ended = rec.ended.lock().unwrap();
        assert_eq!(ended.len(), 1);
        let span_data = &ended[0];
        assert_eq!(
            span_data.status,
            Status::error("sitespeed init container failed with exit code 137 (OOMKilled)")
        );
        let got_log = span_data
            .attributes
            .iter()
            .find(|kv| kv.key.as_str() == POD_LOG_ATTR_KEY)
            .map(|kv| kv.value.as_str().into_owned())
            .unwrap_or_default();
        assert_eq!(got_log, "ignored\nchrome: out of memory");

        let long = format!("{}\nchrome: out of memory", "x".repeat(3000));
        assert_eq!(log_tail(&long, 100), "chrome: out of memory");

        let _ = provider.shutdown();
    }

    #[test]
    fn test_datadog_status() {
        assert_eq!(datadog_status(&Level::DEBUG), "debug");
        assert_eq!(datadog_status(&Level::INFO), "info");
        assert_eq!(datadog_status(&Level::WARN), "warn");
        assert_eq!(datadog_status(&Level::ERROR), "error");
    }
}
