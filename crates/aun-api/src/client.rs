//! Hand-written runtime behind the generated operations: HTTP, retries with backoff, the auth
//! refresh hook and error mapping.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use aun_common::Error;
use aun_common::tenant::{self, DEFAULT_TENANT_ID, Tenant};
use reqwest::{Method, StatusCode, header};

use crate::Result;

/// Supplies access tokens and refreshes them. `aun-auth` implements this for the active account.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// The current access token, if signed in.
    async fn access_token(&self) -> Option<String>;
    /// Called once after a 401: refresh and return the new token, or `None` if sign-in is needed.
    async fn refresh(&self) -> Result<Option<String>>;
}

/// Exponential backoff with full jitter.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Attempts including the first one.
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(300),
            max_delay: Duration::from_secs(10),
        }
    }
}

impl RetryPolicy {
    /// No retries (tests, or callers that queue failures themselves).
    pub fn none() -> Self {
        Self {
            max_attempts: 1,
            ..Self::default()
        }
    }

    /// Delay before retry number `attempt` (1-based), honouring a server `Retry-After`.
    pub fn delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(ra) = retry_after {
            return ra;
        }
        let exp = self
            .base_delay
            .saturating_mul(1u32.checked_shl(attempt.saturating_sub(1)).unwrap_or(u32::MAX));
        let cap = exp.min(self.max_delay);
        // Full jitter in [cap/2, cap] keeps retries spread without collapsing to zero.
        let jitter = fastrand_f64();
        cap.mul_f64(0.5 + jitter / 2.0)
    }
}

/// A tiny xorshift so we don't pull in `rand` just for jitter.
pub(crate) fn fastrand_f64() -> f64 {
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};
    thread_local! {
        static STATE: Cell<u64> = Cell::new(
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9E37_79B9) | 1
        );
    }
    STATE.with(|s| {
        let mut x = s.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        (x >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// Client configuration.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// e.g. `https://videos.api.qa.alummahnow.net` (no trailing slash needed).
    pub base_url: String,
    /// e.g. `AlUmmahNow-iOS/1.2.0 aun-core/0.1.0`.
    pub user_agent: String,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub retry: RetryPolicy,
    /// Sent as `Accept-Language` (e.g. `ar`, `en`).
    pub locale: Option<String>,
    /// Sent as `X-AUN-Client` (e.g. `aun-ios/1.4.0 (iPadOS 18.1)`): which app and OS is calling, for the
    /// servers' request origin (errors and analytics; no identifier). Defaults to
    /// `aun-core/<version> (<os>)` with the compile target's OS.
    pub client: String,
}

impl ApiConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            user_agent: format!("aun-core/{}", aun_common::VERSION),
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(15),
            retry: RetryPolicy::default(),
            locale: None,
            client: default_client(),
        }
    }
}

/// The OS name the servers classify (`ios`, `android`, `macos`, `windows`, `linux`).
pub fn target_os_name() -> &'static str {
    if cfg!(target_os = "ios") {
        "iOS"
    } else if cfg!(target_os = "android") {
        "Android"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "unknown"
    }
}

/// `aun-core/<version> (<os>)`: what `X-AUN-Client` says when the app gave nothing more precise.
pub fn default_client() -> String {
    format!("aun-core/{} ({})", aun_common::VERSION, target_os_name())
}

/// A value safe for the `X-AUN-Client` header: `<app>/<version> (<os> <osver>)`, ASCII, at most
/// 120 characters; anything else falls back to [`default_client`].
pub fn sanitize_client(value: &str) -> String {
    let v = value.trim();
    let ok = !v.is_empty()
        && v.len() <= 120
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || " ./_-+()".contains(c));
    if ok { v.to_owned() } else { default_client() }
}

/// Whether an operation needs a bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// Send the token if we have one (public endpoints personalise when signed in).
    #[default]
    Optional,
    Required,
    /// Send no bearer token, even if the caller is signed in.
    Anonymous,
}

/// A multipart form (thumbnail/image uploads).
#[derive(Debug, Default)]
pub struct Multipart {
    pub fields: Vec<(String, String)>,
    pub files: Vec<MultipartFile>,
}

#[derive(Debug)]
pub struct MultipartFile {
    pub field: String,
    pub file_name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default)]
pub enum Body {
    #[default]
    None,
    Json(serde_json::Value),
    Multipart(Multipart),
}

/// A fully described request; generated methods build one and hand it to `execute_*`.
#[derive(Debug)]
pub struct RequestSpec {
    pub method: Method,
    /// Path starting with `/`, already percent-encoded.
    pub path: String,
    pub operation_id: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    pub auth: AuthMode,
    /// Makes a non-idempotent request safe to retry (the server dedupes on it).
    pub idempotency_key: Option<String>,
    /// Caps the attempts for this request below the client's [`RetryPolicy`]. Interactive
    /// requests such as search suggestions set `Some(1)`: the next keystroke is the retry.
    pub max_attempts: Option<u32>,
    /// The approved agent that asked for this call (desktop Studio's agent sessions,
    /// AUN-AGENTS-LOCAL `AGT-D17`). Sent as `X-AUN-Agent` after
    /// [`aun_common::agent_marker::sanitize_agent_name`]; a name with nothing printable left
    /// fails the call instead of silently dropping the marker. `None` sends no marker.
    pub agent_name: Option<String>,
}

impl RequestSpec {
    pub fn new(method: Method, path: String, operation_id: impl Into<String>) -> Self {
        Self {
            method,
            path,
            operation_id: operation_id.into(),
            query: vec![],
            headers: vec![],
            body: Body::None,
            auth: AuthMode::Optional,
            idempotency_key: None,
            max_attempts: None,
            agent_name: None,
        }
    }

    /// Marks this call as asked for by `agent_name` (see [`Self::agent_name`]).
    pub fn with_agent(mut self, agent_name: impl Into<String>) -> Self {
        self.agent_name = Some(agent_name.into());
        self
    }

    fn retry_safe(&self) -> bool {
        matches!(
            self.method,
            Method::GET | Method::HEAD | Method::PUT | Method::DELETE | Method::OPTIONS
        ) || self.idempotency_key.is_some()
    }
}

/// Percent-encodes one path segment. Empty and dot-only segments (`.`, `..`, `...`) are
/// rejected: URL parsers normalise `%2E%2E` back to `..`, so encoding them is not enough to stop
/// a parameter value from changing which route is called.
pub fn encode_path(segment: &str) -> Result<String> {
    if segment.is_empty() {
        return Err(Error::invalid_input("empty path parameter".into()));
    }
    if segment.bytes().all(|b| b == b'.') {
        return Err(Error::invalid_input(format!(
            "invalid path parameter {segment:?}"
        )));
    }
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    Ok(out)
}

/// The api-videos client. Cheap to clone; share one per account.
#[derive(Clone)]
pub struct ApiClient {
    config: Arc<ApiConfig>,
    http: reqwest::Client,
    auth: Option<Arc<dyn AuthProvider>>,
    /// The account this client acts as, when bound to one.
    account_id: Option<String>,
    /// The tenant this client calls; `None` is `default`.
    tenant: Option<Arc<Tenant>>,
}

impl std::fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiClient")
            .field("base_url", &self.config.base_url)
            .field("auth", &self.auth.is_some())
            .field("account_id", &self.account_id)
            .field("tenant", &self.tenant_id())
            .finish()
    }
}

/// A raw response for callers that work with JSON directly (the FFI `request` escape hatch).
#[derive(Debug, Clone, PartialEq)]
pub struct RawResponse {
    pub status: u16,
    pub body: String,
    /// UTF-8 response headers. Names are lowercase and repeated fields retain separate values.
    pub headers: Vec<(String, String)>,
}

impl RawResponse {
    /// The first value for a response header, looked up case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Headers managed exclusively by the client; callers may not override them.
pub fn is_reserved_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "host"
            | "content-length"
            | "transfer-encoding"
            | "x-aun-client"
            | "x-aun-agent"
    )
}

/// The `X-AUN-Agent` header value for a request's agent name: `Ok(None)` when the call has no
/// agent, an error when the reported name has nothing printable left.
pub fn agent_header(agent_name: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = agent_name else {
        return Ok(None);
    };
    match aun_common::agent_marker::sanitize_agent_name(raw) {
        Some(name) => Ok(Some(aun_common::agent_marker::agent_header_value(&name))),
        None => Err(Error::InvalidInput {
            code: Some("invalid_agent_name".into()),
            message: "agent name has no printable characters".into(),
        }),
    }
}

/// Joins a relative API `path` onto `base_url` and guarantees the resulting URL remains on the
/// exact same origin as `base_url` (preventing authority injection such as `@evil.example` or
/// scheme-relative `//evil.example` from receiving bearer tokens).
pub(crate) fn resolve_request_url(base_url: &str, path: &str) -> Result<reqwest::Url> {
    if !path.starts_with('/') || path.starts_with("//") || path.contains(['\\', '\r', '\n', '\0']) {
        return Err(Error::invalid_input(format!(
            "request path must start with a single '/': {path:?}"
        )));
    }
    let base = reqwest::Url::parse(base_url)
        .map_err(|_| Error::invalid_input(format!("invalid base_url: {base_url:?}")))?;
    let combined = format!("{}{}", base_url.trim_end_matches('/'), path);
    let url = reqwest::Url::parse(&combined)
        .map_err(|_| Error::invalid_input(format!("invalid request path: {path:?}")))?;
    if !aun_common::security::is_secure(&url)
        || url.origin() != base.origin()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Error::invalid_input(format!(
            "request path escaped base origin: {path:?}"
        )));
    }
    Ok(url)
}

impl ApiClient {
    pub fn new(config: ApiConfig) -> Result<Self> {
        aun_common::security::ensure_secure_url(&config.base_url)?;
        let http = crate::tls::http_client(&config)?;
        Ok(Self {
            config: Arc::new(config),
            http,
            auth: None,
            account_id: None,
            tenant: None,
        })
    }

    /// The same client on connections of its own, none of them open yet. A connection that is dead
    /// but was never closed stays in the pool (an HTTP/2 one takes every request), so waiting for an
    /// answer on it does not end by trying again: use this after one stood still, or on a new network.
    /// `timeout` and `connect_timeout` replace the configured ones.
    pub fn with_new_connections(&self, timeout: Duration, connect_timeout: Duration) -> Result<Self> {
        let config = ApiConfig {
            timeout,
            connect_timeout,
            ..self.config.as_ref().clone()
        };
        let http = crate::tls::http_client(&config)?;
        Ok(Self {
            config: Arc::new(config),
            http,
            ..self.clone()
        })
    }

    /// Binds the client to one tenant: its base URL must be one of the tenant's hosts, and only
    /// the tenant's own tokens are sent.
    pub fn with_tenant(mut self, tenant: Arc<Tenant>) -> Result<Self> {
        tenant.ensure_owns(&self.config.base_url)?;
        self.tenant = Some(tenant);
        Ok(self)
    }

    /// The tenant this client calls (`default` when none was given).
    pub fn tenant_id(&self) -> &str {
        self.tenant.as_ref().map_or(DEFAULT_TENANT_ID, |t| t.id())
    }

    /// Errors with `wrong_tenant` when this client calls another tenant than `tenant_id`.
    pub fn ensure_tenant(&self, tenant_id: &str) -> Result<()> {
        if self.tenant_id() == tenant_id {
            return Ok(());
        }
        Err(tenant::wrong_tenant(format!(
            "this API client is for tenant {}, not {tenant_id}",
            self.tenant_id()
        )))
    }

    /// Passes a token on only when it is this client's tenant's.
    fn own_token(&self, token: Option<String>) -> Result<Option<String>> {
        if let Some(t) = &token {
            tenant::check_token(self.tenant_id(), t)?;
        }
        Ok(token)
    }

    /// Attaches the token provider used for authenticated calls and refresh-on-401.
    pub fn with_auth(mut self, auth: Arc<dyn AuthProvider>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Records which account this client authenticates as. The offline queue refuses to replay
    /// one account's writes through a client bound to another.
    pub fn with_account(mut self, account_id: impl Into<String>) -> Self {
        self.account_id = Some(account_id.into());
        self
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    /// The shared HTTP client (same TLS setup), for protocols outside the OpenAPI (TUS).
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// The current bearer token, for requests made outside `execute` (TUS PATCHes).
    pub async fn bearer(&self) -> Option<String> {
        let token = match &self.auth {
            Some(a) => a.access_token().await,
            None => None,
        };
        self.own_token(token)
            .inspect_err(|e| tracing::warn!(error = %e, "token not sent"))
            .ok()
            .flatten()
    }

    /// Refreshes after a 401 seen outside `execute`.
    pub async fn refresh_bearer(&self) -> Result<Option<String>> {
        match &self.auth {
            Some(a) => self.own_token(a.refresh().await?),
            None => Ok(None),
        }
    }

    pub(crate) fn app_locale(&self) -> &'static str {
        match self
            .config
            .locale
            .as_deref()
            .and_then(|s| s.split(['-', '_', ',', ';']).next())
        {
            Some(lang) if lang.trim().eq_ignore_ascii_case("ar") => "ar",
            _ => "en",
        }
    }

    pub fn config(&self) -> &ApiConfig {
        &self.config
    }

    pub async fn execute_json<T: serde::de::DeserializeOwned>(&self, req: RequestSpec) -> Result<T> {
        let raw = self.execute(req).await?;
        let body = if raw.body.trim().is_empty() {
            "null"
        } else {
            &raw.body
        };
        serde_json::from_str(body).map_err(|e| Error::Internal(format!("decoding response: {e}")))
    }

    pub async fn execute_text(&self, req: RequestSpec) -> Result<String> {
        Ok(self.execute(req).await?.body)
    }

    pub async fn execute_empty(&self, req: RequestSpec) -> Result<()> {
        self.execute(req).await.map(|_| ())
    }

    /// Runs a request with retries and the refresh-on-401 hook. Returns 2xx and 304 responses.
    pub async fn execute(&self, req: RequestSpec) -> Result<RawResponse> {
        let policy = &self.config.retry;
        let max_attempts = req
            .max_attempts
            .map_or(policy.max_attempts, |n| n.clamp(1, policy.max_attempts.max(1)));
        let mut attempt = 0u32;
        let mut refreshed = false;
        let mut token = match (&self.auth, req.auth) {
            (Some(a), mode) if mode != AuthMode::Anonymous => a.access_token().await,
            _ => None,
        };
        token = self.own_token(token)?;
        // Checked before the first attempt so a bad marker never reaches the network.
        agent_header(req.agent_name.as_deref())?;
        if req.auth == AuthMode::Required && token.is_none() {
            return Err(Error::unauthorized(format!(
                "{} requires sign-in",
                req.operation_id
            )));
        }
        loop {
            attempt += 1;
            let result = self.send_once(&req, token.as_deref()).await;
            match result {
                Ok(raw) => return Ok(raw),
                Err((e @ (Error::Unauthorized { .. } | Error::Api { status: 401, .. }), _))
                    if !refreshed && req.auth != AuthMode::Anonymous && self.auth.is_some() =>
                {
                    refreshed = true;
                    let Some(auth) = &self.auth else {
                        return Err(e);
                    };
                    match self.own_token(auth.refresh().await?)? {
                        Some(t) => {
                            token = Some(t);
                            attempt -= 1; // the refresh retry doesn't count against the budget
                        }
                        None => return Err(e),
                    }
                }
                Err((e, retry_after)) => {
                    // A server asking us to wait longer than our longest backoff gets the error back
                    // (the offline queue reschedules) instead of a blocked call.
                    let wait_too_long = retry_after.is_some_and(|ra| ra > policy.max_delay);
                    if wait_too_long || !(e.is_retryable() && req.retry_safe() && attempt < max_attempts) {
                        return Err(match e {
                            Error::RateLimited { .. } => Error::RateLimited { retry_after },
                            other => other,
                        });
                    }
                    tracing::debug!(op = %req.operation_id, attempt, error = %e, "retrying");
                    tokio::time::sleep(policy.delay(attempt, retry_after)).await;
                }
            }
        }
    }

    async fn send_once(
        &self,
        req: &RequestSpec,
        token: Option<&str>,
    ) -> std::result::Result<RawResponse, (Error, Option<Duration>)> {
        let url = resolve_request_url(&self.config.base_url, &req.path).map_err(|e| (e, None))?;
        // Contracts with localized error bodies: the app's language, and no channel header
        let duplicates = url.path().starts_with("/api/v1/duplicates/")
            || url.path() == "/api/v1/playlist-suggestions"
            || url.path().starts_with("/api/v1/playlist-suggestions/");
        let mut rb = self.http.request(req.method.clone(), url);
        if !req.query.is_empty() {
            rb = rb.query(&req.query);
        }
        for (k, v) in &req.headers {
            if is_reserved_header(k) {
                return Err((
                    Error::invalid_input(format!("header {k} is managed by the client")),
                    None,
                ));
            }
            if !(duplicates
                && (k.eq_ignore_ascii_case("channelId") || k.eq_ignore_ascii_case("x-app-locale")))
            {
                rb = rb.header(k, v);
            }
        }
        if duplicates {
            rb = rb.header("X-App-Locale", self.app_locale());
        }
        if let Some(t) = token {
            rb = rb.bearer_auth(t);
        }
        if let Some(l) = &self.config.locale {
            rb = rb.header(header::ACCEPT_LANGUAGE, l);
        }
        if let Some(agent) = agent_header(req.agent_name.as_deref()).map_err(|e| (e, None))? {
            rb = rb.header(aun_common::agent_marker::AGENT_HEADER, agent);
        }
        if let Some(k) = &req.idempotency_key {
            rb = rb.header("Idempotency-Key", k);
        }
        rb = match &req.body {
            Body::None => rb,
            Body::Json(v) => rb.json(v),
            Body::Multipart(m) => {
                let mut form = reqwest::multipart::Form::new();
                for (k, v) in &m.fields {
                    form = form.text(k.clone(), v.clone());
                }
                for f in &m.files {
                    let part = reqwest::multipart::Part::bytes(f.bytes.clone())
                        .file_name(f.file_name.clone())
                        .mime_str(&f.mime_type)
                        .map_err(|e| (Error::invalid_input(e.to_string()), None))?;
                    form = form.part(f.field.clone(), part);
                }
                rb.multipart(form)
            }
        };
        let resp = rb.send().await.map_err(|e| (map_reqwest(e), None))?;
        let status = resp.status();
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            let headers = resp
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    let value = std::str::from_utf8(value.as_bytes()).ok()?;
                    Some((name.to_string(), value.to_owned()))
                })
                .collect();
            return Ok(RawResponse {
                status: status.as_u16(),
                body: resp.text().await.map_err(|e| (map_reqwest(e), None))?,
                headers,
            });
        }
        let retry_after = parse_retry_after(resp.headers());
        let body = resp.text().await.map_err(|e| (map_reqwest(e), None))?;
        if duplicates
            && let Ok(body) = serde_json::from_str::<aun_common::api_error::ApiErrorBody>(&body)
            && !body.success
        {
            let retry_after = retry_after.or_else(|| body.retry_after.map(Duration::from_secs));
            return Err((
                Error::Api {
                    status: status.as_u16(),
                    body: Box::new(body),
                },
                retry_after,
            ));
        }
        Err((error_from_response(status, &body, retry_after), retry_after))
    }
}

fn map_reqwest(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::Network(format!("timeout: {e}"))
    } else if e.is_connect() {
        Error::Network(format!("connect: {e}"))
    } else if e.is_decode() || e.is_body() {
        Error::Network(format!("body: {e}"))
    } else {
        Error::Network(e.to_string())
    }
}

fn parse_retry_after(h: &header::HeaderMap) -> Option<Duration> {
    let v = h.get(header::RETRY_AFTER)?.to_str().ok()?;
    v.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Maps the flat and nested api-videos error envelopes and Chanfana validation errors.
pub(crate) fn error_from_response(status: StatusCode, body: &str, retry_after: Option<Duration>) -> Error {
    let json: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let (code, message) = match &json {
        Some(v) => {
            let err = v.get("error");
            let first_error = v.get("errors").and_then(|errors| errors.get(0));
            let code = err
                .and_then(|e| e.get("code")?.as_str())
                .or_else(|| v.get("code")?.as_str())
                .or_else(|| first_error?.get("code")?.as_str())
                .map(str::to_owned);
            let message = err
                .and_then(|e| {
                    e.as_str()
                        .map(str::to_owned)
                        .or_else(|| e.get("message")?.as_str().map(str::to_owned))
                })
                .or_else(|| v.get("message")?.as_str().map(str::to_owned))
                .or_else(|| first_error?.get("message")?.as_str().map(str::to_owned));
            (code, message)
        }
        None => (None, None),
    };
    let message = message.unwrap_or_else(|| {
        let b = body.trim();
        if b.is_empty() || b.len() > 300 {
            status.canonical_reason().unwrap_or("error").to_owned()
        } else {
            b.to_owned()
        }
    });
    match Error::from_status(status.as_u16(), code, message) {
        Error::RateLimited { .. } => Error::RateLimited { retry_after },
        e => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_path_segments() {
        assert_eq!(encode_path("abc-123").unwrap(), "abc-123");
        assert_eq!(encode_path("a b/c").unwrap(), "a%20b%2Fc");
        assert_eq!(encode_path("سلام").unwrap(), "%D8%B3%D9%84%D8%A7%D9%85");
        assert_eq!(encode_path("v1.mp4").unwrap(), "v1.mp4");
        for bad in ["", ".", "..", "..."] {
            assert!(
                matches!(encode_path(bad), Err(Error::InvalidInput { .. })),
                "{bad:?}"
            );
        }
        // Encoded separators stay inside the segment once parsed as a URL.
        let url = reqwest::Url::parse(&format!(
            "https://h/api/videos/{}/likes",
            encode_path("../x").unwrap()
        ))
        .unwrap();
        assert_eq!(url.path(), "/api/videos/..%2Fx/likes");
    }

    #[test]
    fn backoff_grows_and_caps() {
        let p = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(1),
        };
        for _ in 0..50 {
            let d1 = p.delay(1, None);
            assert!(d1 >= Duration::from_millis(50) && d1 <= Duration::from_millis(100));
            let d8 = p.delay(8, None);
            assert!(d8 >= Duration::from_millis(500) && d8 <= Duration::from_secs(1));
        }
        assert_eq!(p.delay(1, Some(Duration::from_secs(3))), Duration::from_secs(3));
    }

    #[test]
    fn maps_error_bodies() {
        let e = error_from_response(
            StatusCode::NOT_FOUND,
            r#"{"success":false,"error":"Video not found"}"#,
            None,
        );
        assert_eq!(e, Error::not_found("Video not found".into()));
        let e = error_from_response(
            StatusCode::BAD_GATEWAY,
            r#"{"error":{"code":"upstream","message":"Bunny down"}}"#,
            None,
        );
        assert_eq!(
            e,
            Error::Http {
                status: 502,
                code: Some("upstream".into()),
                message: "Bunny down".into()
            }
        );
        let e = error_from_response(
            StatusCode::BAD_REQUEST,
            r#"{"errors":[{"message":"title required"}]}"#,
            None,
        );
        assert_eq!(e, Error::invalid_input("title required".into()));
        let e = error_from_response(StatusCode::TOO_MANY_REQUESTS, "", Some(Duration::from_secs(7)));
        assert_eq!(
            e,
            Error::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            }
        );
    }

    #[test]
    fn preserves_machine_codes_on_client_errors() {
        let cases = [
            (StatusCode::UNAUTHORIZED, "unauthorized"),
            (StatusCode::FORBIDDEN, "forbidden"),
            (StatusCode::NOT_FOUND, "not_found"),
            (StatusCode::CONFLICT, "conflict"),
            (StatusCode::BAD_REQUEST, "invalid_input"),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input"),
        ];
        for (status, kind) in cases {
            for body in [
                r#"{"success":false,"code":"machine_code","error":"detail"}"#,
                r#"{"error":{"code":"machine_code","message":"detail"}}"#,
                r#"{"errors":[{"code":"machine_code","message":"detail"}]}"#,
            ] {
                let e = error_from_response(status, body, None);
                assert_eq!(e.kind(), kind);
                assert_eq!(e.code(), Some("machine_code"));
                assert!(e.to_string().ends_with(": detail"));
                assert!(!e.is_retryable());
            }
            assert_eq!(error_from_response(status, "plain detail", None).code(), None);
        }
    }
}
