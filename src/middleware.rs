use std::net::SocketAddr;
use std::time::Instant;

use axum::extract::{ConnectInfo, MatchedPath, Request};
use axum::http::header::USER_AGENT;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use opentelemetry::global;
use opentelemetry_http::HeaderExtractor;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// Extracts the original client IP from `X-Forwarded-For`, falling back to
/// `X-Real-Ip` and finally the peer's remote address.
pub fn client_ip(headers: &HeaderMap, remote_addr: Option<&str>) -> String {
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        if let Some((first, _)) = xff.split_once(',') {
            return first.trim().to_string();
        }
        return xff.to_string();
    }

    if let Some(xri) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        return xri.to_string();
    }

    remote_addr.unwrap_or_default().to_string()
}

/// Middleware that extracts incoming W3C trace context, opens an HTTP server
/// span (skipping `/healthz`), and logs completed requests in Datadog JSON format.
pub async fn trace_and_log_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path == "/healthz" {
        return next.run(req).await;
    }

    let method = req.method().as_str().to_string();
    let route_pattern = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| path.clone());
    let span_name = format!("{method} {route_pattern}");

    let user_agent = req
        .headers()
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let remote_addr = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.to_string());
    let ip = client_ip(req.headers(), remote_addr.as_deref());

    let parent_cx =
        global::get_text_map_propagator(|prop| prop.extract(&HeaderExtractor(req.headers())));

    let span = tracing::info_span!(
        "http.server",
        otel.name = %span_name,
        otel.kind = "server",
        "http.request.method" = %method,
        "http.route" = %route_pattern,
        "url.path" = %path,
    );
    let _ = span.set_parent(parent_cx);

    let start = Instant::now();
    let resp = next.run(req).instrument(span.clone()).await;
    let status = resp.status().as_u16();
    let duration_ns = start.elapsed().as_nanos() as u64;

    span.set_attribute("http.response.status_code", status as i64);
    if status >= 500 {
        span.set_status(opentelemetry::trace::Status::error(format!(
            "HTTP {status}"
        )));
    }

    let _entered = span.enter();
    tracing::info!(
        "http.method" = %method,
        "http.url" = %path,
        "http.status_code" = status as i64,
        "http.useragent" = %user_agent,
        "network.client.ip" = %ip,
        duration = duration_ns,
        "Request completed"
    );

    resp
}

pub fn compression_layer() -> CompressionLayer {
    CompressionLayer::new().zstd(true).gzip(true)
}

pub fn recover_layer() -> CatchPanicLayer<fn(Box<dyn std::any::Any + Send + 'static>) -> Response> {
    fn handle_panic(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
        let msg = if let Some(s) = err.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = err.downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };

        tracing::error!("panic: {msg}");
        let span = tracing::Span::current();
        span.set_status(opentelemetry::trace::Status::error("panic"));
        span.set_attribute("exception.message", format!("panic: {msg}"));

        (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
    }

    CatchPanicLayer::custom(handle_panic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn test_client_ip() {
        struct ClientIpCase<'a> {
            name: &'a str,
            headers: &'a [(&'a str, &'a str)],
            remote: &'a str,
            expected: &'a str,
        }

        let cases = [
            ClientIpCase {
                name: "X-Forwarded-For single IP",
                headers: &[("X-Forwarded-For", "1.2.3.4")],
                remote: "10.0.0.1:1234",
                expected: "1.2.3.4",
            },
            ClientIpCase {
                name: "X-Forwarded-For multiple IPs",
                headers: &[("X-Forwarded-For", "1.2.3.4, 10.0.0.1, 10.0.0.2")],
                remote: "10.0.0.3:1234",
                expected: "1.2.3.4",
            },
            ClientIpCase {
                name: "X-Real-Ip",
                headers: &[("X-Real-Ip", "5.6.7.8")],
                remote: "10.0.0.1:1234",
                expected: "5.6.7.8",
            },
            ClientIpCase {
                name: "X-Forwarded-For takes precedence over X-Real-Ip",
                headers: &[("X-Forwarded-For", "1.2.3.4"), ("X-Real-Ip", "5.6.7.8")],
                remote: "10.0.0.1:1234",
                expected: "1.2.3.4",
            },
            ClientIpCase {
                name: "fallback to RemoteAddr",
                headers: &[],
                remote: "10.0.0.1:1234",
                expected: "10.0.0.1:1234",
            },
        ];

        for case in cases {
            let mut map = HeaderMap::new();
            for &(k, v) in case.headers {
                map.insert(
                    axum::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    HeaderValue::from_str(v).unwrap(),
                );
            }
            assert_eq!(
                client_ip(&map, Some(case.remote)),
                case.expected,
                "case: {}",
                case.name
            );
        }
    }
}
