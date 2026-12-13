//! Shared HTTP client with connection pooling and proxy support (tasks 3.13, 3.12).
//!
//! Provides [`HttpClient`] wrapping `reqwest::Client` with tuned pool
//! defaults, proxy configuration, and [`HttpClientBuilder`] for custom
//! configuration. All providers should store `Arc<HttpClient>` to avoid
//! per-request client allocation.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::provider::{ProviderError, ProviderErrorSummary};

pub use crate::tls::{
    AlpnPreference, ClientIdentity, TlsConfigError, TlsKeyError, TlsOptions, TrustRoots,
};

/// Typed failure while building an [`HttpClient`].
///
/// TLS configuration inputs are validated and frozen before any network
/// I/O; rejected inputs surface as [`HttpClientBuildError::Tls`] with a
/// redacted, typed cause. Backend construction failures (for example an
/// invalid proxy URL) surface as [`HttpClientBuildError::Client`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HttpClientBuildError {
    /// TLS configuration was rejected at the pre-I/O freeze point.
    #[error("TLS configuration rejected: {0}")]
    Tls(#[from] TlsConfigError),
    /// The underlying HTTP backend failed to construct.
    #[error("HTTP client construction failed: {0}")]
    Client(#[from] reqwest::Error),
}

/// Source-qualified redirect policy for an [`HttpClient`] (RDF-22).
///
/// This is the explicit send rule for redirects: it bounds how many
/// redirect hops one logical request may lawfully follow, and is enforced
/// by the upstream backend. Cross-origin redirects (host or port change)
/// strip protected headers (`authorization`, `cookie`, `cookie2`,
/// `proxy-authorization`, `www-authenticate`) before the next hop is sent;
/// same-origin redirects preserve them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedirectPolicy {
    /// Never follow redirects: the 3xx response is returned to the caller
    /// and surfaces through provider status classification.
    None,
    /// Follow at most `n` redirects; exceeding the bound fails the request
    /// with a typed, redacted network cause ("too many redirects") and no
    /// further sends.
    Limited(usize),
}

impl Default for RedirectPolicy {
    fn default() -> Self {
        // The pinned generation source admits twenty redirect hops. This
        // explicit policy remains independent of backend defaults.
        RedirectPolicy::Limited(20)
    }
}

impl RedirectPolicy {
    /// The policy applied to requests by [`RedirectPolicy::default`].
    pub fn to_reqwest(self) -> reqwest::redirect::Policy {
        match self {
            RedirectPolicy::None => reqwest::redirect::Policy::none(),
            RedirectPolicy::Limited(n) => reqwest::redirect::Policy::limited(n),
        }
    }
}

/// Default maximum idle connections per host in the connection pool.
const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 10;

/// Default idle timeout for pooled connections.
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[cfg_attr(
    not(any(feature = "builtins", feature = "provider-protocol-common")),
    allow(dead_code)
)]
const ERROR_BODY_CLASSIFICATION_MAX_BYTES: usize = 8 * 1024;
#[cfg_attr(
    not(any(feature = "builtins", feature = "provider-protocol-common")),
    allow(dead_code)
)]
const ERROR_BODY_CLASSIFICATION_DEADLINE: Duration = Duration::from_secs(1);

/// Await the observer with the actual status and separate received header
/// fields. Decode HTTP byte strings losslessly as Latin-1.
pub(crate) async fn notify_response(
    callbacks: &crate::callbacks::RequestCallbacks,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Result<(), ProviderError> {
    if !callbacks.has_response_observer() {
        return Ok(());
    }
    let headers: Vec<_> = headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                crate::types::headers::http_header_text(value),
            )
        })
        .collect();
    callbacks
        .notify_response_async(status.as_u16(), &headers)
        .await
}

/// OpenAI, Anthropic and Google reject before returning their SDK stream.
/// Read a bounded error body, then notify before deciding whether to retry.
/// Google exposes the status alone.
#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-gemini",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
pub(crate) async fn observe_chat_rejection(
    response: reqwest::Response,
    callbacks: &crate::callbacks::RequestCallbacks,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    expose_headers: bool,
    inspect_body: bool,
) -> Result<Option<Vec<u8>>, ProviderError> {
    let status = response.status();
    if !inspect_body && !is_context_rejection_status(status) && !callbacks.has_response_observer() {
        return Ok(None);
    }
    let headers = if expose_headers {
        response.headers().clone()
    } else {
        reqwest::header::HeaderMap::new()
    };
    let body = read_bounded_error_body(response, cancel, timeout).await;
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }
    notify_response(callbacks, status, &headers).await?;
    if !expose_headers && inspect_body {
        // Google's embedded authentication status needs a complete body.
        body
    } else {
        // The received status remains usable if its optional body preview fails.
        Ok(body.ok().flatten())
    }
}

#[cfg(feature = "provider-protocol-common")]
fn is_context_rejection_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 413 | 422)
}

/// Classify client-side context rejections before discarding the body. The
/// actual HTTP status supplies the prefix. Only the Chat wire has Cerebras's
/// special handling of a confirmed empty HTTP 400.
#[cfg(feature = "provider-protocol-common")]
pub(crate) fn context_rejection_detail(
    status: reqwest::StatusCode,
    body: Option<&[u8]>,
    cerebras_chat: bool,
) -> Option<&'static str> {
    if !is_context_rejection_status(status) {
        return None;
    }
    let code = status.as_u16();
    let bodyless_cerebras = cerebras_chat && code == 400 && body == Some(&[]);
    let text = body
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .unwrap_or_default();
    let decoded = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .map(|value| value.to_string());
    let diagnostic = format!("{code}: {}", decoded.as_deref().unwrap_or(text));
    use crate::retry::CallErrorClassification;
    if bodyless_cerebras {
        return Some("context window exceeded");
    }
    match crate::retry::classify_whole_call_error("", &diagnostic) {
        CallErrorClassification::ContextOverflow if code == 413 => {
            Some("413: request exceeds the maximum size")
        }
        CallErrorClassification::ContextOverflow => Some("context window exceeded"),
        CallErrorClassification::Quota => Some("upstream quota exceeded"),
        CallErrorClassification::Transient
            if crate::message::is_context_overflow_veto(&diagnostic) =>
        {
            Some("rate limited by upstream")
        }
        _ => None,
    }
}

/// Preserve quota/billing/usage-limit facts on OpenAI-family 429 failures for
/// the explicit whole-call classifier. The typed cause and retry hint carry
/// the inputs to acquisition policy. Read code, type and message from an
/// error object or flat error body and represent a recognized limit with a
/// fixed diagnostic.
#[cfg(any(
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
pub(crate) fn openai_rate_limit_detail(body: Option<&[u8]>, cause: ProviderError) -> ProviderError {
    let Some(body) = body.and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
    else {
        return cause;
    };
    let error = body.get("error").unwrap_or(&body);
    let zhipu_limit = error
        .get("code")
        .is_some_and(|code| code.as_str() == Some("1308") || code.as_u64() == Some(1308));
    let veto = zhipu_limit
        || ["code", "type", "message"].into_iter().any(|field| {
            error
                .get(field)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|detail| crate::retry::non_retryable_limit_pattern().is_match(detail))
        });
    if veto {
        cause.with_assistant_error_detail(Some("rate limited: quota exceeded"))
    } else {
        cause
    }
}

/// Read the bounded response prefix needed for provider-specific error
/// classification.
///
/// Gemini-compatible, Codex and Bedrock HTTP error bodies use this path. The read retains at
/// most 8 KiB, completes within one second when the request has no timeout,
/// respects a stricter request timeout, and remains cancellation-aware. Errors
/// never include provider-controlled response text. A declared or observed
/// overflow returns `Ok(None)`, so callers skip embedded-code classification.
#[cfg_attr(
    not(any(feature = "builtins", feature = "provider-protocol-common")),
    allow(dead_code)
)]
pub(crate) async fn read_bounded_error_body(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
    request_timeout: Option<Duration>,
) -> Result<Option<Vec<u8>>, ProviderError> {
    let deadline = request_timeout
        .map(|timeout| timeout.min(ERROR_BODY_CLASSIFICATION_DEADLINE))
        .unwrap_or(ERROR_BODY_CLASSIFICATION_DEADLINE);
    let read = async {
        let content_length = response.content_length();
        if content_length.is_some_and(|length| {
            length > u64::try_from(ERROR_BODY_CLASSIFICATION_MAX_BYTES).unwrap_or(u64::MAX)
        }) {
            return Ok(None);
        }
        let mut body = Vec::with_capacity(ERROR_BODY_CLASSIFICATION_MAX_BYTES);
        while body.len() < ERROR_BODY_CLASSIFICATION_MAX_BYTES {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                chunk = response.chunk() => chunk,
            }
            .map_err(|error| {
                if error.is_timeout() {
                    ProviderError::Timeout
                } else {
                    ProviderError::Network(ProviderErrorSummary::attested_static(
                        "provider error response could not be read",
                    ))
                }
            })?;
            let Some(chunk) = chunk else {
                break;
            };
            let remaining = ERROR_BODY_CLASSIFICATION_MAX_BYTES - body.len();
            if chunk.len() > remaining {
                return Ok(None);
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() == ERROR_BODY_CLASSIFICATION_MAX_BYTES
            && content_length != Some(ERROR_BODY_CLASSIFICATION_MAX_BYTES as u64)
        {
            return Ok(None);
        }
        Ok(Some(body))
    };

    match tokio::time::timeout(deadline, read).await {
        Ok(result) => result,
        Err(_) if cancel.is_cancelled() => Err(ProviderError::Cancelled),
        Err(_) => Err(ProviderError::Timeout),
    }
}

/// Proxy configuration for an [`HttpClient`].
///
/// When `url` is `Some`, the client routes requests through the proxy.
/// `no_proxy` is a comma-separated list of host patterns that bypass the
/// proxy (e.g. `"localhost,*.internal"`).
#[derive(Debug, Clone, Default)]
pub struct ProxyConfig {
    /// Proxy URL (e.g. `http://proxy.example.com:8080`).
    pub url: Option<String>,
    /// Comma-separated host patterns to exclude from proxying.
    /// A `host:port` pattern excludes only that port.
    pub no_proxy: Option<String>,
}

impl ProxyConfig {
    fn normalize(&mut self) {
        if self.url.as_ref().is_some_and(|s| s.trim().is_empty()) {
            self.url = None;
        }
        if self.no_proxy.as_ref().is_some_and(|s| s.trim().is_empty()) {
            self.no_proxy = None;
        }
    }

    fn reqwest_proxy(&self) -> Result<Option<reqwest::Proxy>, reqwest::Error> {
        let Some(url) = &self.url else {
            return Ok(None);
        };
        let mut proxy = reqwest::Proxy::all(url)?;
        let Some(bypass) = &self.no_proxy else {
            return Ok(Some(proxy));
        };
        let ports: Vec<_> = bypass
            .split(',')
            .filter_map(|rule| {
                let (host, port) = rule.trim().rsplit_once(':')?;
                if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
                    return None;
                }
                Some((host.to_ascii_lowercase(), port.parse::<u16>().ok()?))
            })
            .collect();
        if !ports.is_empty() {
            let url = url.to_owned();
            proxy = reqwest::Proxy::custom(move |target| {
                let bypass = ports.iter().any(|(pattern, port)| {
                    if target.port_or_known_default() != Some(*port) {
                        return false;
                    }
                    let Some(host) = target.host_str() else {
                        return false;
                    };
                    if let Some(suffix) = pattern.strip_prefix('*') {
                        host.ends_with(suffix)
                    } else if pattern.starts_with('.') {
                        host.ends_with(pattern)
                    } else {
                        host.eq_ignore_ascii_case(pattern)
                    }
                });
                (!bypass).then(|| url.clone())
            });
        }
        Ok(Some(proxy.no_proxy(reqwest::NoProxy::from_string(bypass))))
    }
}

/// Shared HTTP client with tuned connection-pool, proxy and TLS settings.
///
/// Wraps a `reqwest::Client` with sensible defaults for LLM provider use:
/// connection pooling enabled, limited idle connections per host, a
/// reasonable idle timeout, optional proxy configuration and optional
/// source-scoped TLS configuration ([`TlsOptions`]). Designed to be
/// held as `Arc<HttpClient>` per provider or shared across providers.
/// Cloning retains the same pooled clients and frozen transport configuration.
#[derive(Debug, Clone)]
pub struct HttpClient {
    inner: reqwest::Client,
    #[cfg_attr(
        not(any(feature = "builtins", feature = "provider-protocol-common")),
        allow(dead_code)
    )]
    http1_direct: reqwest::Client,
    #[cfg(feature = "provider-anthropic")]
    federation_messages: std::sync::Arc<FederationMessagesTransport>,
    max_idle_per_host: usize,
    idle_timeout: Duration,
    proxy_config: ProxyConfig,
    tls_options: Option<TlsOptions>,
    redirect_policy: RedirectPolicy,
}

#[cfg(feature = "provider-anthropic")]
struct FederationMessagesTransport {
    tls: rustls::ClientConfig,
    client: std::sync::OnceLock<Result<reqwest::Client, HttpClientBuildError>>,
}

#[cfg(feature = "provider-anthropic")]
impl std::fmt::Debug for FederationMessagesTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FederationMessagesTransport")
            .field("initialized", &self.client.get().is_some())
            .finish_non_exhaustive()
    }
}

impl HttpClient {
    /// Create a new client with default pool settings and no proxy.
    ///
    /// Defaults:
    /// - `pool_max_idle_per_host`: 10
    /// - `pool_idle_timeout`: 90 seconds
    /// - proxy: none
    pub fn new() -> Self {
        HttpClientBuilder::new()
            .build()
            .expect("HttpClient construction should not fail with valid defaults")
    }

    /// Access the underlying `reqwest::Client`.
    pub fn client(&self) -> &reqwest::Client {
        &self.inner
    }

    /// Classic WebSocket Upgrade uses H1 with the same frozen trust, identity,
    /// and proxy as ordinary HTTP, with redirects disabled for strict Upgrade.
    /// Its pool cannot reuse an H2 connection negotiated for another request.
    #[cfg_attr(
        not(any(feature = "builtins", feature = "provider-protocol-common")),
        allow(dead_code)
    )]
    pub(crate) fn websocket_client(&self) -> &reqwest::Client {
        &self.http1_direct
    }

    #[cfg(feature = "oauth-store")]
    pub(crate) fn oauth_client(&self) -> Result<reqwest::Client, HttpClientBuildError> {
        match self.tls_options.as_ref() {
            Some(options) if options.has_client_identity() => {
                let frozen = options
                    .clone()
                    .without_client_identity()
                    .http1_only()
                    .freeze()?;
                self.builder()
                    .build_client(frozen.config, true, RedirectPolicy::None)
            }
            _ => Ok(self.http1_direct.clone()),
        }
    }

    /// Federation grants enforce their own origin and redirect rules.
    #[cfg(feature = "provider-anthropic")]
    pub(crate) fn federation_grant_client(&self) -> &reqwest::Client {
        &self.http1_direct
    }

    /// The pinned SDK uses HTTP/1.1 for federated Messages. Keep the shared
    /// client's generation redirect policy and its already validated trust.
    #[cfg(feature = "provider-anthropic")]
    pub(crate) fn federation_messages_client(
        &self,
    ) -> Result<&reqwest::Client, &HttpClientBuildError> {
        if self.redirect_policy == RedirectPolicy::None {
            return Ok(&self.http1_direct);
        }
        self.federation_messages
            .client
            .get_or_init(|| {
                self.builder().build_client(
                    self.federation_messages.tls.clone(),
                    true,
                    self.redirect_policy,
                )
            })
            .as_ref()
    }

    /// Return the pool configuration as `(max_idle_per_host, idle_timeout)`.
    pub fn pool_config(&self) -> (usize, Duration) {
        (self.max_idle_per_host, self.idle_timeout)
    }

    /// Return the resolved proxy configuration.
    pub fn proxy_config(&self) -> &ProxyConfig {
        &self.proxy_config
    }

    #[cfg(feature = "builtins")]
    pub(crate) fn with_proxy_config(
        &self,
        proxy: ProxyConfig,
    ) -> Result<Self, HttpClientBuildError> {
        self.builder().proxy(proxy).build()
    }

    #[cfg(any(
        feature = "builtins",
        feature = "provider-anthropic",
        feature = "oauth-store"
    ))]
    fn builder(&self) -> HttpClientBuilder {
        HttpClientBuilder {
            max_idle_per_host: self.max_idle_per_host,
            idle_timeout: self.idle_timeout,
            proxy_config: self.proxy_config.clone(),
            tls_options: self.tls_options.clone(),
            redirect_policy: self.redirect_policy,
        }
    }

    /// Return the validated TLS override, if one was supplied.
    ///
    /// The value is the frozen, redacted view of the options accepted by
    /// [`HttpClientBuilder::tls`]; no key material is exposed. `None` uses
    /// the same fixed instance profile with pinned Node roots and no identity.
    pub fn tls_options(&self) -> Option<&TlsOptions> {
        self.tls_options.as_ref()
    }

    /// Return the source-qualified redirect policy.
    ///
    /// The default is [`RedirectPolicy::Limited`] with 20 hops. Requests
    /// that exceed the bound fail typed; cross-origin hops strip protected
    /// headers (see [`RedirectPolicy`]).
    pub fn redirect_policy(&self) -> RedirectPolicy {
        self.redirect_policy
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for custom `HttpClient` instances.
pub struct HttpClientBuilder {
    max_idle_per_host: usize,
    idle_timeout: Duration,
    proxy_config: ProxyConfig,
    tls_options: Option<TlsOptions>,
    redirect_policy: RedirectPolicy,
}

impl HttpClientBuilder {
    /// Create a builder with default settings.
    pub fn new() -> Self {
        Self {
            max_idle_per_host: DEFAULT_POOL_MAX_IDLE_PER_HOST,
            idle_timeout: DEFAULT_POOL_IDLE_TIMEOUT,
            proxy_config: ProxyConfig::default(),
            tls_options: None,
            redirect_policy: RedirectPolicy::default(),
        }
    }

    /// Set the source-qualified redirect policy (RDF-22).
    ///
    /// The policy bounds lawful redirect sends per logical request:
    /// [`RedirectPolicy::None`] returns 3xx responses to the caller, and
    /// [`RedirectPolicy::Limited`] fails typed ("too many redirects") once
    /// the hop count is exceeded, with no further sends either way.
    /// Cross-origin hops always strip protected headers. This replaces the
    /// implicit backend default with an explicit profile input without
    /// adding any retry, backoff or hidden-send behavior.
    pub fn redirects(mut self, policy: RedirectPolicy) -> Self {
        self.redirect_policy = policy;
        self
    }

    /// Set the maximum number of idle connections per host.
    pub fn max_idle_per_host(mut self, n: usize) -> Self {
        self.max_idle_per_host = n;
        self
    }

    /// Set the idle timeout for pooled connections.
    pub fn idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }

    /// Set explicit proxy configuration.
    ///
    /// When set, this takes precedence over environment variable detection.
    /// An empty `url` is normalized to `None` (no proxy).
    pub fn proxy(mut self, config: ProxyConfig) -> Self {
        self.proxy_config = config;
        self.proxy_config.normalize();
        self
    }

    /// Set explicit source-scoped TLS configuration (RDF-23).
    ///
    /// The options are validated and frozen by [`Self::build`]: root
    /// decoding, host-store availability, client-identity admission
    /// (profile-gated upstream signing owner) and the fixed AWS-LC
    /// TLS/ALPN/key-exchange profile are resolved before any network I/O,
    /// failing typed and redacted through [`HttpClientBuildError::Tls`].
    /// TLS inputs are new necessary public surface: the previous
    /// pool/proxy-only builder had no way to express them, and consumers
    /// must reach this path instead of building raw rustls/reqwest
    /// transports themselves.
    ///
    /// Without an override, the client uses [`TlsOptions::default`]: pinned
    /// Node roots, no client identity and H2-preferred ALPN, always with the
    /// fixed instance AWS-LC provider.
    pub fn tls(mut self, options: TlsOptions) -> Self {
        self.tls_options = Some(options);
        self
    }

    /// Build the `HttpClient`.
    ///
    /// TLS inputs are validated and frozen here, before any I/O. Returns a
    /// typed [`HttpClientBuildError`] for rejected TLS configuration and a
    /// wrapped backend error for proxy URL or client construction
    /// failures.
    ///
    /// Proxy use is explicit-only: ambient `HTTP_PROXY`/`HTTPS_PROXY`/
    /// `NO_PROXY` environment detection by the backend is disabled so the
    /// source-qualified owner makes every send decision (including
    /// [`ProxyConfig::no_proxy`] scoping) from declared inputs. Consumers
    /// that want environment-derived proxies resolve them with
    /// [`proxy_from_env`] and pass an explicit [`ProxyConfig`].
    pub fn build(self) -> Result<HttpClient, HttpClientBuildError> {
        let defaults = TlsOptions::default();
        let frozen = self.tls_options.as_ref().unwrap_or(&defaults).freeze()?;
        // Clone the already validated TLS state, including its instance provider
        // and client identity. The specialized H1 clients need no second
        // trust, credential or environment discovery.
        let mut http1_tls = frozen.config.clone();
        http1_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let inner = self.build_client(frozen.config, frozen.http1_only, self.redirect_policy)?;
        #[cfg(feature = "provider-anthropic")]
        let federation_messages = std::sync::Arc::new(FederationMessagesTransport {
            tls: http1_tls.clone(),
            client: std::sync::OnceLock::new(),
        });
        let http1_direct = self.build_client(http1_tls, true, RedirectPolicy::None)?;
        Ok(HttpClient {
            inner,
            http1_direct,
            #[cfg(feature = "provider-anthropic")]
            federation_messages,
            max_idle_per_host: self.max_idle_per_host,
            idle_timeout: self.idle_timeout,
            proxy_config: self.proxy_config,
            tls_options: self.tls_options,
            redirect_policy: self.redirect_policy,
        })
    }

    fn build_client(
        &self,
        tls: rustls::ClientConfig,
        http1_only: bool,
        redirects: RedirectPolicy,
    ) -> Result<reqwest::Client, HttpClientBuildError> {
        let mut builder = reqwest::Client::builder()
            .pool_max_idle_per_host(self.max_idle_per_host)
            .pool_idle_timeout(Some(self.idle_timeout))
            .retry(reqwest::retry::never())
            .redirect(redirects.to_reqwest())
            .referer(false)
            .no_proxy()
            .use_preconfigured_tls(tls);
        if http1_only {
            builder = builder.http1_only();
        }
        if let Some(proxy) = self.proxy_config.reqwest_proxy()? {
            builder = builder.proxy(proxy);
        }
        Ok(builder.build()?)
    }
}

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve proxy configuration from explicit values.
///
/// `https_proxy` takes precedence over `http_proxy` when both are set.
/// Empty strings are treated as `None`. This is the pure-logic core used by
/// [`proxy_from_env`] and config resolution.
pub fn resolve_proxy(
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    no_proxy: Option<&str>,
) -> ProxyConfig {
    let url = https_proxy
        .and_then(|s| {
            if s.trim().is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        })
        .or_else(|| {
            http_proxy.and_then(|s| {
                if s.trim().is_empty() {
                    None
                } else {
                    Some(s.to_string())
                }
            })
        });
    let np = no_proxy.and_then(|s| {
        if s.trim().is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    });
    ProxyConfig { url, no_proxy: np }
}

/// Read an environment variable, preferring uppercase over lowercase.
fn env_var_case_insensitive(upper: &str, lower: &str) -> Option<String> {
    std::env::var(upper)
        .ok()
        .or_else(|| std::env::var(lower).ok())
}

/// Resolve proxy configuration from standard environment variables.
///
/// Checks both uppercase and lowercase variants of `HTTP_PROXY`,
/// `HTTPS_PROXY`, and `NO_PROXY`. Uppercase takes precedence when both
/// cases exist. `HTTPS_PROXY` takes precedence over `HTTP_PROXY`.
pub fn proxy_from_env() -> ProxyConfig {
    let https_proxy = env_var_case_insensitive("HTTPS_PROXY", "https_proxy");
    let http_proxy = env_var_case_insensitive("HTTP_PROXY", "http_proxy");
    let no_proxy = env_var_case_insensitive("NO_PROXY", "no_proxy");
    resolve_proxy(
        http_proxy.as_deref(),
        https_proxy.as_deref(),
        no_proxy.as_deref(),
    )
}

/// Redact credentials embedded in a proxy URL for safe display.
///
/// Converts `http://user:pass@host:port` to `http://***:***@host:port`.
/// URLs without credentials are returned unchanged.
pub fn redact_proxy_credentials(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let after_scheme = &url[scheme_end + 3..];
        if let Some(at_pos) = after_scheme.find('@') {
            let credentials = &after_scheme[..at_pos];
            let host_part = &after_scheme[at_pos + 1..];
            if credentials.contains(':') {
                return format!("{}***:***@{}", &url[..scheme_end + 3], host_part);
            }
            // User without password
            return format!("{}***@{}", &url[..scheme_end + 3], host_part);
        }
    }
    url.to_string()
}

// ---------------------------------------------------------------------------
// Safe provider error body excerpts
// ---------------------------------------------------------------------------

pub use crate::errors::safe_excerpt;
