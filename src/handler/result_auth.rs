use std::collections::HashMap;
use std::env;
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::handler::{AppState, bearer_token};

pub const RESULT_AUTH_SECRET_ENV: &str = "RESULT_AUTH_SECRET";
pub const RESULT_AUTH_TTL_ENV: &str = "RESULT_AUTH_TTL";

const RESULT_AUTH_COOKIE_NAME: &str = "sitespeed_result_auth";
const RESULT_AUTH_SIG_PARAM: &str = "sig";
const RESULT_AUTH_EXP_PARAM: &str = "expires";

/// Bounds how long the browser keeps the grant for an otherwise non-expiring
/// link, so a shared machine does not stay unlocked forever.
const DEFAULT_RESULT_AUTH_COOKIE_TTL: Duration = Duration::from_secs(3600);

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Default)]
pub struct AuthConfig {
    pub auth_token: Option<String>,
    pub result_auth_secret: Option<String>,
    pub result_auth_ttl: Option<Duration>,
}

impl AuthConfig {
    pub fn from_env() -> Self {
        let auth_token = env::var("AUTH_TOKEN").ok().filter(|v| !v.is_empty());
        let result_auth_secret = env::var(RESULT_AUTH_SECRET_ENV)
            .ok()
            .filter(|v| !v.is_empty());
        let result_auth_ttl = env::var(RESULT_AUTH_TTL_ENV)
            .ok()
            .filter(|v| !v.is_empty())
            .and_then(|v| humantime::parse_duration(&v).ok())
            .filter(|d| !d.is_zero());

        Self {
            auth_token,
            result_auth_secret,
            result_auth_ttl,
        }
    }
}

/// Returns the URL-safe unpadded base64 HMAC-SHA256 signature that authorises
/// access to the report and screenshot of `id`.
///
/// `expires` is a unix timestamp in seconds; pass `0` for a link that never
/// expires.
pub fn sign_result(secret: &str, id: &str, expires: i64) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any size");
    // The newline separator stops `id` and `expires` from being interchangeable.
    mac.update(format!("{id}\n{expires}").as_bytes());
    let result = mac.finalize().into_bytes();
    URL_SAFE_NO_PAD.encode(result)
}

/// Returns a unix expiry timestamp for a link valid for `delta`, meant to be
/// passed both to `sign_result` and as the `expires` query parameter.
pub fn result_link_expiry(delta: chrono::Duration) -> i64 {
    (Utc::now() + delta).timestamp()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResultGrant {
    sig: String,
    expires: i64,
}

impl ResultGrant {
    fn encode(&self) -> String {
        format!("{}.{}", self.expires, self.sig)
    }

    fn parse(s: &str) -> Option<Self> {
        let (exp_part, sig) = s.split_once('.')?;
        if sig.is_empty() {
            return None;
        }
        let expires = exp_part.parse::<i64>().ok()?;
        if expires < 0 {
            return None;
        }
        Some(Self {
            sig: sig.to_string(),
            expires,
        })
    }

    fn valid(&self, secret: &str, id: &str, now: DateTime<Utc>) -> bool {
        if self.sig.is_empty() {
            return false;
        }
        if self.expires != 0 && now.timestamp() >= self.expires {
            return false;
        }
        let expected = sign_result(secret, id, self.expires);
        constant_time_eq(expected.as_bytes(), self.sig.as_bytes())
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

fn grant_from_query(query: Option<&str>) -> Option<ResultGrant> {
    let query = query?;
    let mut sig: Option<String> = None;
    let mut expires: i64 = 0;

    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == RESULT_AUTH_SIG_PARAM {
            if !v.is_empty() {
                sig = Some(v.into_owned());
            }
        } else if k == RESULT_AUTH_EXP_PARAM && !v.is_empty() {
            expires = v.parse::<i64>().ok()?;
        }
    }

    let sig = sig?;
    Some(ResultGrant { sig, expires })
}

fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn result_auth_cookie_ttl(
    grant: &ResultGrant,
    configured_ttl: Option<Duration>,
    now: DateTime<Utc>,
) -> Option<Duration> {
    let mut ttl = configured_ttl.unwrap_or(DEFAULT_RESULT_AUTH_COOKIE_TTL);
    if grant.expires != 0 {
        let remaining_secs = grant.expires - now.timestamp();
        if remaining_secs <= 0 {
            return None;
        }
        let remaining = Duration::from_secs(remaining_secs as u64);
        if remaining < ttl {
            ttl = remaining;
        }
    }
    if ttl.is_zero() { None } else { Some(ttl) }
}

fn build_set_cookie_header(
    grant: &ResultGrant,
    configured_ttl: Option<Duration>,
    now: DateTime<Utc>,
) -> Option<HeaderValue> {
    let ttl = result_auth_cookie_ttl(grant, configured_ttl, now)?;
    let max_age = ttl.as_secs();
    let cookie = format!(
        "{RESULT_AUTH_COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}",
        grant.encode()
    );
    HeaderValue::from_str(&cookie).ok()
}

/// Protects `/result/...` and `/screenshot/...` with signed links when
/// `RESULT_AUTH_SECRET` is configured.
pub async fn result_auth_middleware(
    State(state): State<AppState>,
    Path(params): Path<HashMap<String, String>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(secret) = state.auth.result_auth_secret.as_deref() else {
        return next.run(req).await;
    };

    let Some(id) = params.get("id").filter(|s| !s.is_empty()) else {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    };

    // Escape hatch for callers that already hold the API bearer token.
    if let Some(token) = state.auth.auth_token.as_deref()
        && let Some(provided) = bearer_token(req.headers())
        && constant_time_eq(provided.as_bytes(), token.as_bytes())
    {
        return next.run(req).await;
    }

    let now = Utc::now();

    if let Some(grant) = grant_from_query(req.uri().query())
        && grant.valid(secret, id, now)
    {
        let cookie_hdr = build_set_cookie_header(&grant, state.auth.result_auth_ttl, now);
        let mut resp = next.run(req).await;
        if let Some(hdr) = cookie_hdr {
            resp.headers_mut().append(SET_COOKIE, hdr);
        }
        return resp;
    }

    if let Some(cookie_val) = cookie_value(req.headers(), RESULT_AUTH_COOKIE_NAME)
        && let Some(grant) = ResultGrant::parse(&cookie_val)
        && grant.valid(secret, id, now)
    {
        return next.run(req).await;
    }

    (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
}
