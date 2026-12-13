//! Functional request callbacks (task 20.51, AIR-059/V-51 local slice).
//!
//! Four callback families ride an ordinary [`crate::provider::Request`] and
//! fire at source-defined timing inside the real direct adapters — never by
//! re-deriving wire facts from a normalized [`crate::provider::EventStream`]:
//!
//! - `transform_headers` — applied exactly once per logical call to the merged
//!   per-call header set (configured profile, route-managed, per-request).
//!   Protected identity/auth/signing entries may be retained unchanged when
//!   present in the input. The output may not add, change or remove them,
//!   duplicate a name, or carry an invalid name/value. Removing or rewriting a
//!   non-protected entry is the supported omission/set/removal behavior.
//! - `on_payload` — invoked after sampling/compat/wire projection with the
//!   final request body. `Ok(None)` keeps it; `Ok(Some(v))` replaces it after
//!   validation (JSON object, unchanged model identity, output budget not
//!   raised). The callback runs once per payload variant; an ordinary
//!   acquisition retry re-enters the adapter with the same variant and reuses
//!   the frozen body byte-for-byte.
//! - `on_response` — observes each HTTP attempt that reaches the adapter's
//!   response boundary. Anthropic and OpenAI-family chat observe accepted
//!   headers before streaming and rejected statuses after bounded error-body
//!   acquisition. Bedrock observes each attempt's headers before decoding the
//!   body. Gemini and Vertex report rejected statuses with an empty header
//!   list. A successful handoff seals acquisition retry.
//! - `on_raw` — invoked with each parsed provider wire event, in wire order,
//!   strictly before its normalized emission. Read-only; a failure terminates
//!   the current call with a typed error while preserving the already
//!   delivered partial.
//!
//! Callback failures are functional failures: they surface as
//! [`crate::provider::ProviderError::CallbackPhase`] (never retryable, never
//! swallowed by telemetry, never triggering a new call).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::provider::{ProviderError, ProviderErrorSummary};

/// The payload-variant label of the ordinary call path. Strict variants
/// (task 20.11) add their own labels; an ordinary acquisition retry reuses
/// this variant's frozen payload.
pub const ORDINARY_PAYLOAD_VARIANT: &str = "ordinary";

/// The payload-variant label of the single rebuilt Anthropic strict
/// downgrade (task 20.11, V-34/V-36): its own freeze slot, so the payload
/// callback re-runs once on the rebuilt body and ordinary retries of the
/// downgrade variant reuse it.
pub const STRICT_DOWNGRADE_PAYLOAD_VARIANT: &str = "anthropic_strict_downgrade";

/// A callback's typed functional failure. The detail is redacted before it
/// reaches any public error surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallbackError {
    detail: String,
}

impl CallbackError {
    /// Capture a failure detail (already free of secrets on the caller side;
    /// the public surface redacts it again defensively).
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }

    fn into_provider_error(self, phase: &str) -> ProviderError {
        ProviderError::CallbackPhase(ProviderErrorSummary::sanitized(format!(
            "{phase} callback failed: {}",
            self.detail
        )))
    }
}

impl std::fmt::Display for CallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for CallbackError {}

/// Header-transform callback: receives the merged per-call header set and
/// returns the replacement set. Protected values may be retained unchanged;
/// adding, changing or removing a protected identity is rejected.
pub type HeaderTransformFn =
    Arc<dyn Fn(&[(String, String)]) -> Result<Vec<(String, String)>, CallbackError> + Send + Sync>;

/// Payload callback: receives the post-projection wire body. `Ok(None)` keeps
/// it; `Ok(Some(v))` replaces it after validation.
pub type PayloadFn = Arc<
    dyn Fn(&serde_json::Value) -> Result<Option<serde_json::Value>, CallbackError> + Send + Sync,
>;

/// Response callback: receives the HTTP status and response headers.
pub type ResponseFn =
    Arc<dyn Fn(u16, &[(String, String)]) -> Result<(), CallbackError> + Send + Sync>;

/// Raw-event callback: receives each parsed provider wire event before
/// normalization.
pub type RawFn = Arc<dyn Fn(&serde_json::Value) -> Result<(), CallbackError> + Send + Sync>;

type HeaderList = Vec<(String, String)>;
type CallbackFuture<T> = Pin<Box<dyn Future<Output = Result<T, CallbackError>> + Send>>;
pub(crate) type NullableHeaderList = Vec<(String, Option<String>)>;
type OptionsHeaderTransform =
    Arc<dyn Fn(NullableHeaderList) -> CallbackFuture<NullableHeaderList> + Send + Sync>;
type AsyncHeaderTransformFn = Arc<dyn Fn(HeaderList) -> CallbackFuture<HeaderList> + Send + Sync>;
type AsyncPayloadFn =
    Arc<dyn Fn(serde_json::Value) -> CallbackFuture<Option<serde_json::Value>> + Send + Sync>;
type AsyncResponseFn = Arc<dyn Fn(u16, HeaderList) -> CallbackFuture<()> + Send + Sync>;
type AsyncRawFn = Arc<dyn Fn(serde_json::Value) -> CallbackFuture<()> + Send + Sync>;

#[derive(Clone)]
enum HeaderTransform {
    Sync(HeaderTransformFn),
    Async(AsyncHeaderTransformFn),
}
#[derive(Clone)]
enum Payload {
    Sync(PayloadFn),
    Async(AsyncPayloadFn),
}
#[derive(Clone)]
enum Response {
    Sync(ResponseFn),
    Async(AsyncResponseFn),
}
#[derive(Clone)]
enum Raw {
    Sync(RawFn),
    Async(AsyncRawFn),
}

#[derive(Default)]
struct RequestCallbacksInner {
    header_transform: Option<HeaderTransform>,
    chat_headers: NullableHeaderList,
    chat_header_transform: Option<OptionsHeaderTransform>,
    #[cfg(feature = "provider-openai-responses")]
    responses_headers: Option<NullableHeaderList>,
    #[cfg(feature = "provider-openai-responses")]
    responses_header_transform: Option<OptionsHeaderTransform>,
    on_payload: Option<Payload>,
    on_response: Option<Response>,
    on_raw: Option<Raw>,
}

#[derive(Default)]
struct CallState {
    payloads: Mutex<HashMap<String, Result<serde_json::Value, ProviderError>>>,
    headers: Mutex<Option<Result<HeaderList, ProviderError>>>,
    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-openai-responses",
        feature = "provider-pi-messages"
    ))]
    header_options: tokio::sync::OnceCell<Result<NullableHeaderList, ProviderError>>,
    #[cfg(any(feature = "provider-anthropic", feature = "provider-bedrock"))]
    disable_preferred_strict: std::sync::OnceLock<bool>,
    #[cfg(feature = "provider-anthropic")]
    anthropic_threads: std::sync::OnceLock<Box<crate::api::anthropic::threads::CallPlans>>,
    // Only call-local callback execution is serialized. Cache locks are never
    // retained while awaiting a functional callback.
    execution: tokio::sync::Mutex<()>,
}

#[derive(Clone, Copy, Default)]
enum ChatCallSource {
    #[default]
    Adapter,
    Models,
    OpenCodeModels,
}

/// Functional callback definitions carried by [`crate::provider::Request`].
///
/// Cloning shares definitions. SDK call boundaries create a fresh private
/// execution scope; retries of that logical call share its frozen headers and
/// per-variant payloads. Reusing a definition set never reuses another call's
/// wire input. Synchronous builders remain available; async builders receive
/// owned input and may yield without blocking the runtime.
#[derive(Clone, Default)]
pub struct RequestCallbacks {
    inner: Arc<RequestCallbacksInner>,
    state: Arc<CallState>,
    scoped: bool,
    auth_env: Option<Arc<crate::auth::AuthEnv>>,
    auth_api_key: Option<Arc<secrecy::SecretString>>,
    pub(crate) client_identity: Option<Arc<crate::identity::ClientIdentity>>,
    chat_call_source: ChatCallSource,
    #[cfg(feature = "builtins")]
    opencode_factory: bool,
    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-openai-responses"
    ))]
    chat_resolver_headers: Option<Arc<ChatResolverHeaders>>,
    // A forwarding adapter must retain the existing attempt's variant instead
    // of creating a nested acquisition owner. This is SDK-owned call state,
    // never a caller-supplied callback or wire field.
    attempt: Option<crate::provider::AttemptContext>,
    // An observed prepared attempt may drain its adapter's cancellation tail.
    // A trusted source publishes readiness only once its cancellable producer
    // is installed. Arbitrary providers still use the explicit abort path.
    cancellation_tail: Option<Arc<std::sync::atomic::AtomicBool>>,
    // Carries the frozen acquisition policy through forwarding adapters.
    // Bedrock admits its wire send after onPayload, and the Codex WS family
    // spends its SSE fallback budget without handing control back to Models.
    #[cfg(any(
        feature = "provider-bedrock",
        feature = "provider-openai-codex-responses"
    ))]
    transport_acquisition: Option<Arc<crate::retry::AcquisitionCore>>,
}

#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
struct ChatResolverHeaders {
    provider: NullableHeaderList,
    model: NullableHeaderList,
}

impl std::fmt::Debug for RequestCallbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestCallbacks")
            .field("header_transform", &self.inner.header_transform.is_some())
            .field("on_payload", &self.inner.on_payload.is_some())
            .field("on_response", &self.inner.on_response.is_some())
            .field("on_raw", &self.inner.on_raw.is_some())
            .finish_non_exhaustive()
    }
}

impl RequestCallbacks {
    pub(crate) fn with_attempt(&self, attempt: crate::provider::AttemptContext) -> Self {
        let mut callbacks = self.clone();
        callbacks.attempt = Some(attempt);
        callbacks
    }

    pub(crate) fn bind_cancellation_tail(
        &mut self,
        ready: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) {
        self.cancellation_tail = ready;
    }

    #[cfg(feature = "provider-openai-chat")]
    pub(crate) fn mark_cancellation_tail_ready(&self) {
        if let Some(ready) = &self.cancellation_tail {
            ready.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    #[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
    pub(crate) fn inherited_attempt(&self) -> Option<crate::provider::AttemptContext> {
        self.attempt.clone()
    }

    #[cfg(any(
        feature = "provider-bedrock",
        feature = "provider-openai-codex-responses"
    ))]
    pub(crate) fn set_transport_acquisition(&mut self, owner: Arc<crate::retry::AcquisitionCore>) {
        self.transport_acquisition = Some(owner);
    }

    #[cfg(feature = "provider-bedrock")]
    pub(crate) fn bedrock_send_token_delay(&self) -> std::time::Duration {
        self.transport_acquisition
            .as_ref()
            .map_or(std::time::Duration::ZERO, |owner| {
                owner.smithy_send_token_delay()
            })
    }

    #[cfg(feature = "provider-openai-codex-responses")]
    pub(crate) fn codex_sse_retry_limits(&self) -> crate::retry::CodexSseRetryLimits {
        self.transport_acquisition
            .as_ref()
            .map_or_else(Default::default, |owner| owner.codex_sse_retry_limits())
    }

    /// Whether a parsed raw-event observer is attached. Adapters that have no
    /// parsed wire events (for example the nonstream image operation) use this
    /// to reject the family typed before dispatch.
    pub fn has_on_raw(&self) -> bool {
        self.inner.on_raw.is_some()
    }
    /// Whether an assembled-header transform is attached. Adapters without a
    /// provider-managed header assembly step use this to reject the family
    /// typed before dispatch.
    pub fn has_header_transform(&self) -> bool {
        self.inner.header_transform.is_some()
    }
    /// An empty callback definition set.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_auth_env(&mut self, env: crate::auth::AuthEnv) {
        self.auth_env = (!env.is_empty()).then(|| Arc::new(env));
    }

    pub(crate) fn auth_env(&self) -> &crate::auth::AuthEnv {
        static EMPTY: crate::auth::AuthEnv = crate::auth::AuthEnv::new();
        self.auth_env.as_deref().unwrap_or(&EMPTY)
    }

    pub(crate) fn set_auth_api_key(&mut self, key: secrecy::SecretString) {
        self.auth_api_key = Some(Arc::new(key));
    }

    pub(crate) fn take_auth_api_key(&mut self) -> Option<Arc<secrecy::SecretString>> {
        self.auth_api_key.take()
    }

    pub(crate) fn for_call(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            state: Arc::default(),
            scoped: true,
            auth_env: self.auth_env.clone(),
            auth_api_key: self.auth_api_key.clone(),
            client_identity: self.client_identity.clone(),
            chat_call_source: ChatCallSource::Adapter,
            #[cfg(feature = "builtins")]
            opencode_factory: false,
            #[cfg(any(
                feature = "provider-anthropic",
                feature = "provider-openai-chat",
                feature = "provider-openai-responses"
            ))]
            chat_resolver_headers: None,
            attempt: None,
            cancellation_tail: None,
            #[cfg(any(
                feature = "provider-bedrock",
                feature = "provider-openai-codex-responses"
            ))]
            transport_acquisition: None,
        }
    }

    pub(crate) fn ensure_call_scope(&self) -> Self {
        if self.scoped {
            self.clone()
        } else {
            self.for_call()
        }
    }

    #[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
    pub(crate) fn for_adapter_acquisition(&self) -> Self {
        // A new acquisition needs fresh callback results and still uses the
        // routing and authentication facts set by the enclosing call.
        let mut callbacks = self.for_call();
        callbacks.chat_call_source = self.chat_call_source;
        #[cfg(feature = "builtins")]
        {
            callbacks.opencode_factory = self.opencode_factory;
        }
        #[cfg(any(
            feature = "provider-anthropic",
            feature = "provider-openai-chat",
            feature = "provider-openai-responses"
        ))]
        {
            callbacks.chat_resolver_headers = self.chat_resolver_headers.clone();
        }
        callbacks
    }

    pub(crate) fn mark_resolver_backed_chat(&mut self, provider_id: &str) {
        self.chat_call_source = match provider_id {
            "opencode" | "opencode-go" => ChatCallSource::OpenCodeModels,
            _ => ChatCallSource::Models,
        };
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-openai-responses",
        feature = "provider-pi-messages"
    ))]
    pub(crate) fn is_resolver_backed_chat(&self) -> bool {
        matches!(
            self.chat_call_source,
            ChatCallSource::Models | ChatCallSource::OpenCodeModels
        )
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-openai-responses",
        feature = "provider-pi-messages"
    ))]
    pub(crate) fn is_opencode_model_route(&self) -> bool {
        matches!(self.chat_call_source, ChatCallSource::OpenCodeModels)
    }

    #[cfg(feature = "builtins")]
    pub(crate) fn for_opencode_factory(&self) -> Self {
        let mut callbacks = self.ensure_call_scope();
        callbacks.opencode_factory = true;
        callbacks
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-pi-messages"
    ))]
    pub(crate) fn uses_opencode_factory(&self) -> bool {
        #[cfg(feature = "builtins")]
        {
            self.opencode_factory
        }
        #[cfg(not(feature = "builtins"))]
        {
            false
        }
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-openai-responses"
    ))]
    pub(crate) fn freeze_chat_resolver_headers(
        &mut self,
        provider: NullableHeaderList,
        model: NullableHeaderList,
    ) {
        if self.is_resolver_backed_chat() && (!provider.is_empty() || !model.is_empty()) {
            self.chat_resolver_headers = Some(Arc::new(ChatResolverHeaders { provider, model }));
        }
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-openai-responses"
    ))]
    pub(crate) fn chat_resolver_headers(&self) -> &[(String, Option<String>)] {
        self.chat_resolver_headers
            .as_deref()
            .map_or(&[], |headers| headers.provider.as_slice())
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-openai-responses"
    ))]
    pub(crate) fn chat_configured_model_headers(&self) -> &[(String, Option<String>)] {
        self.chat_resolver_headers
            .as_deref()
            .map_or(&[], |headers| headers.model.as_slice())
    }

    /// Snapshot session learning at the first payload build. Retries use the
    /// same preference and frozen body even if another call changes the cache.
    #[cfg(any(feature = "provider-anthropic", feature = "provider-bedrock"))]
    pub(crate) fn disable_preferred_strict(&self, session_id: Option<&str>) -> bool {
        *self
            .state
            .disable_preferred_strict
            .get_or_init(|| crate::api::strict_tool_limits::has_exceeded(session_id))
    }

    #[cfg(feature = "provider-anthropic")]
    pub(crate) fn anthropic_thread_plans(&self) -> &crate::api::anthropic::threads::CallPlans {
        self.state.anthropic_threads.get_or_init(Box::default)
    }

    fn definitions_mut(&mut self) -> &mut RequestCallbacksInner {
        Arc::get_mut(&mut self.inner)
            .expect("RequestCallbacks builders run before the set is shared")
    }

    /// Attach a synchronous assembled-header transform.
    pub fn with_header_transform(mut self, transform: HeaderTransformFn) -> Self {
        self.definitions_mut().header_transform = Some(HeaderTransform::Sync(transform));
        self
    }
    /// Attach a synchronous post-projection payload callback.
    pub fn with_on_payload(mut self, callback: PayloadFn) -> Self {
        self.definitions_mut().on_payload = Some(Payload::Sync(callback));
        self
    }
    /// Attach a synchronous response observer.
    pub fn with_on_response(mut self, callback: ResponseFn) -> Self {
        self.definitions_mut().on_response = Some(Response::Sync(callback));
        self
    }
    /// Attach a synchronous parsed raw-event observer.
    pub fn with_on_raw(mut self, callback: RawFn) -> Self {
        self.definitions_mut().on_raw = Some(Raw::Sync(callback));
        self
    }

    /// Attach an async-capable transform receiving an owned assembled-header set.
    pub fn with_async_header_transform<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(Vec<(String, String)>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<(String, String)>, CallbackError>> + Send + 'static,
    {
        self.definitions_mut().header_transform =
            Some(HeaderTransform::Async(Arc::new(move |headers| {
                Box::pin(callback(headers))
            })));
        self
    }

    /// Overlay chat header options after
    /// [`Request::extra_headers`](crate::provider::Request::extra_headers).
    /// Supports Anthropic Messages, OpenAI Chat Completions, ordinary OpenAI
    /// Responses, Gemini, native Mistral and Pi Messages. A `None` entry removes
    /// a field. An empty string sends an empty field. Provider-managed fields
    /// cannot be overridden.
    /// Anthropic Messages admits the `anthropic-beta` feature option and
    /// resolves it before the payload callback.
    pub fn with_chat_headers(mut self, options: Vec<(String, Option<String>)>) -> Self {
        self.definitions_mut().chat_headers = options;
        self
    }

    /// Transform chat header options once per resolver-backed call on the
    /// adapters supported by [`Self::with_chat_headers`]. Runs after auth
    /// and before payload. Input contains the merged options and preserves
    /// removals. Return `None` as a field value to suppress a default.
    /// Omitting the OpenCode session field permits a built-in OpenCode route
    /// to restore it from a nonempty session ID. Direct calls with injected
    /// auth skip this transform and still apply the explicit options.
    pub fn with_chat_header_transform<F, Fut>(mut self, transform: F) -> Self
    where
        F: Fn(Vec<(String, Option<String>)>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<(String, Option<String>)>, CallbackError>> + Send + 'static,
    {
        self.definitions_mut().chat_header_transform =
            Some(Arc::new(move |headers| Box::pin(transform(headers))));
        self
    }

    /// Overlay ordinary OpenAI Responses call header options after
    /// [`Request::extra_headers`](crate::provider::Request::extra_headers).
    /// A `None` entry removes that header and `Some("")` sends an empty value.
    /// This list takes precedence over the list from [`Self::with_chat_headers`].
    /// Auth and other provider-managed headers remain protected.
    #[cfg(feature = "provider-openai-responses")]
    pub fn with_openai_responses_headers(mut self, options: Vec<(String, Option<String>)>) -> Self {
        self.definitions_mut().responses_headers = Some(options);
        self
    }

    /// Transform the ordinary Responses header options of a resolver-backed
    /// [`Models`](crate::Models) chat call once, after auth and before the
    /// payload callback. Input contains the merged route, resolver, model and call
    /// options, including removals. The adapter overlays the returned options
    /// on its defaults. Return an explicit `None` to suppress a default.
    /// Built-in OpenCode and OpenCode Go restore an omitted
    /// `x-opencode-session` from the session ID before applying the defaults.
    /// Provider-managed credentials and transport headers are protected.
    /// [`Models::stream_direct`](crate::Models::stream_direct) uses the call
    /// options directly. The assembled-header transform, if set, runs later.
    /// This callback takes precedence over [`Self::with_chat_header_transform`].
    #[cfg(feature = "provider-openai-responses")]
    pub fn with_openai_responses_header_transform<F, Fut>(mut self, transform: F) -> Self
    where
        F: Fn(Vec<(String, Option<String>)>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<(String, Option<String>)>, CallbackError>> + Send + 'static,
    {
        self.definitions_mut().responses_header_transform =
            Some(Arc::new(move |headers| Box::pin(transform(headers))));
        self
    }

    #[cfg(feature = "provider-openai-responses")]
    pub(crate) fn openai_responses_headers(&self) -> (&[(String, Option<String>)], bool) {
        match &self.inner.responses_headers {
            Some(headers) => (headers, false),
            None => (&self.inner.chat_headers, true),
        }
    }

    #[cfg(feature = "provider-openai-responses")]
    pub(crate) fn uses_common_responses_header_transform(&self) -> bool {
        self.is_resolver_backed_chat()
            && self.inner.responses_header_transform.is_none()
            && self.inner.chat_header_transform.is_some()
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-pi-messages"
    ))]
    pub(crate) fn chat_headers(&self) -> &[(String, Option<String>)] {
        &self.inner.chat_headers
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-pi-messages"
    ))]
    pub(crate) fn uses_chat_header_options(&self) -> bool {
        #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
        if self.chat_resolver_headers.is_some() {
            return true;
        }
        !self.inner.chat_headers.is_empty()
            || (self.is_resolver_backed_chat() && self.inner.chat_header_transform.is_some())
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-pi-messages"
    ))]
    pub(crate) async fn transform_chat_headers(
        &self,
        options: NullableHeaderList,
    ) -> Result<NullableHeaderList, ProviderError> {
        self.transform_header_options(self.inner.chat_header_transform.as_ref(), options)
            .await
    }

    #[cfg(feature = "provider-openai-responses")]
    pub(crate) async fn transform_openai_responses_headers(
        &self,
        options: NullableHeaderList,
    ) -> Result<NullableHeaderList, ProviderError> {
        self.transform_header_options(
            self.inner
                .responses_header_transform
                .as_ref()
                .or(self.inner.chat_header_transform.as_ref()),
            options,
        )
        .await
    }

    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-openai-chat",
        feature = "provider-gemini",
        feature = "provider-openai-responses",
        feature = "provider-pi-messages"
    ))]
    async fn transform_header_options(
        &self,
        transform: Option<&OptionsHeaderTransform>,
        options: NullableHeaderList,
    ) -> Result<NullableHeaderList, ProviderError> {
        let Some(transform) = transform else {
            return Ok(options);
        };
        if !self.is_resolver_backed_chat() {
            return Ok(options);
        }
        self.state
            .header_options
            .get_or_init(|| async {
                transform(options)
                    .await
                    .map_err(|error| error.into_provider_error("header transform"))
            })
            .await
            .clone()
    }
    /// Attach an async-capable payload callback receiving the owned wire body.
    pub fn with_async_on_payload<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<serde_json::Value>, CallbackError>> + Send + 'static,
    {
        self.definitions_mut().on_payload = Some(Payload::Async(Arc::new(move |body| {
            Box::pin(callback(body))
        })));
        self
    }
    /// Attach an async-capable observer receiving owned status/header facts.
    pub fn with_async_on_response<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(u16, Vec<(String, String)>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CallbackError>> + Send + 'static,
    {
        self.definitions_mut().on_response =
            Some(Response::Async(Arc::new(move |status, headers| {
                Box::pin(callback(status, headers))
            })));
        self
    }
    /// Attach an ordered async-capable observer receiving a parsed raw wire value.
    pub fn with_async_on_raw<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CallbackError>> + Send + 'static,
    {
        self.definitions_mut().on_raw =
            Some(Raw::Async(Arc::new(move |event| Box::pin(callback(event)))));
        self
    }

    /// Whether no callback family is attached.
    pub fn is_empty(&self) -> bool {
        let empty = self.inner.header_transform.is_none()
            && self.inner.chat_headers.is_empty()
            && self.inner.chat_header_transform.is_none()
            && self.inner.on_payload.is_none()
            && self.inner.on_response.is_none()
            && self.inner.on_raw.is_none();
        #[cfg(feature = "provider-openai-responses")]
        let empty = empty
            && self
                .inner
                .responses_headers
                .as_ref()
                .is_none_or(Vec::is_empty)
            && self.inner.responses_header_transform.is_none();
        empty
    }
    /// Whether a response or raw observer is attached.
    pub fn has_wire_observers(&self) -> bool {
        self.has_response_observer() || self.inner.on_raw.is_some()
    }
    pub(crate) fn has_response_observer(&self) -> bool {
        self.inner.on_response.is_some()
    }

    /// Apply a synchronous header transform, freezing its result for this call.
    /// An async-only transform requires [`Self::apply_header_transform_async`].
    pub fn apply_header_transform(
        &self,
        merged: &[(String, String)],
    ) -> Result<HeaderList, ProviderError> {
        let transform = match self.inner.header_transform.as_ref() {
            None => return Ok(merged.to_vec()),
            Some(HeaderTransform::Sync(callback)) => callback,
            Some(HeaderTransform::Async(_)) => return Err(async_required("header transform")),
        };
        let _execution = self
            .state
            .execution
            .try_lock()
            .map_err(|_| execution_in_progress())?;
        if let Some(frozen) = self
            .state
            .headers
            .lock()
            .expect("frozen headers poisoned")
            .as_ref()
        {
            return frozen.clone();
        }
        let result = transform(merged)
            .map_err(|error| error.into_provider_error("header transform"))
            .and_then(|output| validate_headers(merged, output, None));
        *self.state.headers.lock().expect("frozen headers poisoned") = Some(result.clone());
        result
    }

    /// Apply and await the assembled-header transform once for this logical call.
    pub async fn apply_header_transform_async(
        &self,
        merged: &[(String, String)],
    ) -> Result<HeaderList, ProviderError> {
        self.apply_header_transform_with_policy(merged, None).await
    }

    pub(crate) async fn apply_header_transform_with_policy(
        &self,
        merged: &[(String, String)],
        route_managed: Option<fn(&str) -> bool>,
    ) -> Result<HeaderList, ProviderError> {
        let Some(transform) = self.inner.header_transform.as_ref() else {
            return Ok(merged.to_vec());
        };
        let _execution = self.state.execution.lock().await;
        if let Some(frozen) = self
            .state
            .headers
            .lock()
            .expect("frozen headers poisoned")
            .as_ref()
        {
            return frozen.clone();
        }
        let output = match transform {
            HeaderTransform::Sync(callback) => callback(merged),
            HeaderTransform::Async(callback) => callback(merged.to_vec()).await,
        };
        let result = output
            .map_err(|error| error.into_provider_error("header transform"))
            .and_then(|output| validate_headers(merged, output, route_managed));
        *self.state.headers.lock().expect("frozen headers poisoned") = Some(result.clone());
        result
    }

    /// Apply a synchronous payload callback and validate/freeze its variant.
    /// An async-only callback requires [`Self::apply_payload_async`].
    pub fn apply_payload(
        &self,
        variant: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ProviderError> {
        let callback = match self.inner.on_payload.as_ref() {
            None => return Ok(body),
            Some(Payload::Sync(callback)) => callback,
            Some(Payload::Async(_)) => return Err(async_required("payload")),
        };
        let _execution = self
            .state
            .execution
            .try_lock()
            .map_err(|_| execution_in_progress())?;
        if let Some(frozen) = self
            .state
            .payloads
            .lock()
            .expect("frozen payloads poisoned")
            .get(variant)
        {
            return frozen.clone();
        }
        let result = callback(&body)
            .map_err(|error| error.into_provider_error("payload"))
            .and_then(|replacement| validate_and_replace(body, replacement));
        self.state
            .payloads
            .lock()
            .expect("frozen payloads poisoned")
            .insert(variant.to_owned(), result.clone());
        result
    }

    /// Await, validate and freeze the payload callback once per admitted variant.
    pub async fn apply_payload_async(
        &self,
        variant: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ProviderError> {
        let Some(callback) = self.inner.on_payload.as_ref() else {
            return Ok(body);
        };
        let _execution = self.state.execution.lock().await;
        if let Some(frozen) = self
            .state
            .payloads
            .lock()
            .expect("frozen payloads poisoned")
            .get(variant)
        {
            return frozen.clone();
        }
        let replacement = match callback {
            Payload::Sync(callback) => callback(&body),
            Payload::Async(callback) => callback(body.clone()).await,
        };
        let result = replacement
            .map_err(|error| error.into_provider_error("payload"))
            .and_then(|replacement| validate_and_replace(body, replacement));
        self.state
            .payloads
            .lock()
            .expect("frozen payloads poisoned")
            .insert(variant.to_owned(), result.clone());
        result
    }

    /// Notify a synchronous response observer; async-only observers fail typed.
    pub fn notify_response(
        &self,
        status: u16,
        headers: &[(String, String)],
    ) -> Result<(), ProviderError> {
        match self.inner.on_response.as_ref() {
            None => Ok(()),
            Some(Response::Sync(callback)) => {
                callback(status, headers).map_err(|error| error.into_provider_error("response"))
            }
            Some(Response::Async(_)) => Err(async_required("response")),
        }
    }
    /// Await the functional response observer at the protocol's handoff point.
    pub async fn notify_response_async(
        &self,
        status: u16,
        headers: &[(String, String)],
    ) -> Result<(), ProviderError> {
        let result = match self.inner.on_response.as_ref() {
            None => return Ok(()),
            Some(Response::Sync(callback)) => callback(status, headers),
            Some(Response::Async(callback)) => callback(status, headers.to_vec()).await,
        };
        result.map_err(|error| error.into_provider_error("response"))
    }
    /// Notify a synchronous raw observer; async-only observers fail typed.
    pub fn notify_raw(&self, event: &serde_json::Value) -> Result<(), ProviderError> {
        match self.inner.on_raw.as_ref() {
            None => Ok(()),
            Some(Raw::Sync(callback)) => {
                callback(event).map_err(|error| error.into_provider_error("raw"))
            }
            Some(Raw::Async(_)) => Err(async_required("raw")),
        }
    }
    /// Await each raw observation before its normalized event is produced.
    pub async fn notify_raw_async(&self, event: &serde_json::Value) -> Result<(), ProviderError> {
        let result = match self.inner.on_raw.as_ref() {
            None => return Ok(()),
            Some(Raw::Sync(callback)) => callback(event),
            Some(Raw::Async(callback)) => callback(event.clone()).await,
        };
        result.map_err(|error| error.into_provider_error("raw"))
    }
}

fn async_required(phase: &str) -> ProviderError {
    ProviderError::CallbackPhase(ProviderErrorSummary::sanitized(format!(
        "{phase} callback requires asynchronous invocation"
    )))
}
fn execution_in_progress() -> ProviderError {
    ProviderError::CallbackPhase(ProviderErrorSummary::attested_static(
        "a callback is already executing for this logical call",
    ))
}
fn validate_headers(
    merged: &[(String, String)],
    output: HeaderList,
    route_managed: Option<fn(&str) -> bool>,
) -> Result<HeaderList, ProviderError> {
    crate::api::shared::headers::validate_transform_output(&output, merged, route_managed)
        .map_err(|error| {
            ProviderError::CallbackPhase(ProviderErrorSummary::sanitized(format!(
                "header transform output is invalid: {error}"
            )))
        })?;
    Ok(output)
}
fn validate_and_replace(
    body: serde_json::Value,
    replacement: Option<serde_json::Value>,
) -> Result<serde_json::Value, ProviderError> {
    match replacement {
        Some(replacement) => {
            validate_payload_replacement(&body, &replacement)?;
            Ok(replacement)
        }
        None => Ok(body),
    }
}

fn validate_payload_replacement(
    original: &serde_json::Value,
    replacement: &serde_json::Value,
) -> Result<(), ProviderError> {
    let fail = |rule: &str| {
        ProviderError::CallbackPhase(ProviderErrorSummary::sanitized(format!(
            "payload callback replacement violates the {rule}"
        )))
    };
    if !replacement.is_object() {
        return Err(fail("JSON object wire shape"));
    }
    if original.get("model") != replacement.get("model") {
        return Err(fail("frozen model identity"));
    }
    const BUDGET_PATHS: [&str; 5] = [
        "/max_tokens",
        "/max_completion_tokens",
        "/max_output_tokens",
        "/generationConfig/maxOutputTokens",
        "/inferenceConfig/maxTokens",
    ];
    let ceiling = BUDGET_PATHS
        .iter()
        .filter_map(|path| original.pointer(path).and_then(serde_json::Value::as_u64))
        .min();
    for path in BUDGET_PATHS {
        match replacement.pointer(path) {
            Some(value) => {
                let value = value
                    .as_u64()
                    .ok_or_else(|| fail("integer output budget wire shape"))?;
                if ceiling.is_some_and(|ceiling| value > ceiling) {
                    return Err(fail("resolved output budget ceiling"));
                }
            }
            None if original.pointer(path).is_some() => {
                return Err(fail("resolved output budget ceiling"));
            }
            None => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
pub(crate) enum OpenAiPayloadShape {
    Chat,
    Responses,
    ResponsesBackground,
}

/// Check the structural fields consumed by the streaming adapters after the
/// callback. Unknown fields and tool kinds remain available to custom routes;
/// schema contents and provider-specific semantic constraints are not checked.
#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
pub(crate) fn validate_openai_payload_shape(
    body: &serde_json::Value,
    shape: OpenAiPayloadShape,
) -> Result<(), ProviderError> {
    use serde_json::Value;

    let fail = |field: &str| {
        ProviderError::CallbackPhase(ProviderErrorSummary::sanitized(format!(
            "payload callback output has invalid OpenAI {field} wire shape"
        )))
    };
    let expected_stream = match shape {
        OpenAiPayloadShape::ResponsesBackground => false,
        OpenAiPayloadShape::Chat | OpenAiPayloadShape::Responses => true,
    };
    if body.get("stream").and_then(Value::as_bool) != Some(expected_stream) {
        return Err(fail("stream"));
    }
    match shape {
        OpenAiPayloadShape::Chat => {
            let messages = body
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| fail("messages"))?;
            if !messages.iter().all(|message| {
                message.is_object()
                    && optional_wire_field(message, "role", Value::is_string)
                    && optional_wire_field(message, "content", |content| {
                        content.is_null() || content.is_string() || object_array(content)
                    })
                    && optional_wire_field(message, "tool_calls", |calls| {
                        calls.is_null() || object_array(calls)
                    })
            }) {
                return Err(fail("messages"));
            }
            for field in ["stream_options", "response_format"] {
                if !optional_wire_field(body, field, object_or_null) {
                    return Err(fail(field));
                }
            }
        }
        OpenAiPayloadShape::Responses | OpenAiPayloadShape::ResponsesBackground => {
            if !body
                .get("input")
                .is_some_and(|input| input.is_string() || object_array(input))
            {
                return Err(fail("input"));
            }
            for field in ["reasoning", "text"] {
                if !optional_wire_field(body, field, object_or_null) {
                    return Err(fail(field));
                }
            }
        }
    }
    if !optional_wire_field(body, "tools", |tools| {
        tools.is_null()
            || tools
                .as_array()
                .is_some_and(|tools| tools.iter().all(openai_tool_shape))
    }) {
        return Err(fail("tools"));
    }
    if !optional_wire_field(body, "tool_choice", |choice| {
        choice.is_null() || choice.is_string() || choice.is_object()
    }) {
        return Err(fail("tool_choice"));
    }
    Ok(())
}

#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
fn optional_wire_field(
    value: &serde_json::Value,
    field: &str,
    accepts: fn(&serde_json::Value) -> bool,
) -> bool {
    value.get(field).is_none_or(accepts)
}

#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
fn object_array(value: &serde_json::Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(serde_json::Value::is_object))
}

#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
fn object_or_null(value: &serde_json::Value) -> bool {
    value.is_object() || value.is_null()
}

#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
fn openai_tool_shape(tool: &serde_json::Value) -> bool {
    if !tool.is_object() || !optional_wire_field(tool, "type", serde_json::Value::is_string) {
        return false;
    }
    match tool.get("type").and_then(serde_json::Value::as_str) {
        Some("function" | "custom") => {
            let valid_definition = |definition: &serde_json::Value| {
                ["name", "description"].into_iter().all(|field| {
                    optional_wire_field(definition, field, |value| {
                        value.is_string() || value.is_null()
                    })
                }) && optional_wire_field(definition, "strict", |value| {
                    value.is_boolean() || value.is_null()
                }) && optional_wire_field(definition, "parameters", |value| {
                    value.is_object() || value.is_boolean() || value.is_null()
                }) && optional_wire_field(definition, "format", object_or_null)
            };
            valid_definition(tool)
                && ["function", "custom"].into_iter().all(|field| {
                    tool.get(field)
                        .is_none_or(|value| object_or_null(value) && valid_definition(value))
                })
        }
        _ => true,
    }
}
