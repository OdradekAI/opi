//! pi-messages wire adapter (task 20.44, DEL-11).
//!
//! The Radius gateway accepts one POST of
//! `{ model, context, options }` to `<base>/messages`, answered by an SSE
//! stream of serialized assistant-message events plus a terminal
//! `done`/`error` event. The options object is an exact six-field whitelist
//! (`temperature`, `maxTokens`, `reasoning`, `cacheRetention`, `sessionId`,
//! `toolChoice`) — omissions stay omissions (no `auto` fill-in, no default
//! maxTokens, no context clamp), and the simple entry forwards the requested
//! thinking level verbatim without consulting the model record's level map.
//! The context is the canonical chronology projected into pi's camelCase
//! wire JSON (not a Chat-serializer conversion); mid-conversation system
//! messages stay in place because the backend natively understands pi's
//! chronology.
//!
//! Authentication arrives per call via [`Provider::stream_prepared`] with a
//! Bearer secret; the adapter never reads credentials itself.

use futures_util::StreamExt;
use secrecy::ExposeSecret;
use tokio_util::sync::CancellationToken;

use crate::api::shared::endpoint::join_endpoint;
use crate::api::shared::headers::{ProviderHeaders, chat::OptionsOverlay};
use crate::api::shared::pi_transcript::{reasoning_wire, to_pi_wire_message};
use crate::api::shared::sse::SseDataDecoder;
use crate::message::{AssistantContent, ToolCall};
use crate::model_info::{ThinkingLevel, WireApi};
use crate::provider::routes::PiMessagesRouteContext;
use crate::provider::{
    CacheRetention, EventStream, Provider, ProviderError, ProviderErrorSummary, Request,
};
use crate::stream::{AssistantStreamEvent, CostBreakdown, StopReason, Usage};

/// Resolve the wire `options.cacheRetention` member (pi
/// `resolveCacheRetention`): an explicit request value wins and maps
/// one-to-one (`Disabled` → `none`), an unset request keeps the backend
/// default (omitted) except for the legacy `PI_CACHE_RETENTION=long`
/// opt-in, which maps to `long`. No other ambient value maps.
pub fn resolve_wire_cache_retention(
    explicit: CacheRetention,
    env: Option<&str>,
) -> Option<&'static str> {
    match explicit {
        CacheRetention::None => (env == Some("long")).then_some("long"),
        CacheRetention::Disabled => Some("none"),
        CacheRetention::Short => Some("short"),
        CacheRetention::Long => Some("long"),
    }
}

/// Native tool selection for the pi-messages wire (pi `PiMessagesOptions
/// .toolChoice`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiMessagesToolChoice {
    Auto,
    None_,
    Required,
    Function { name: String },
}

impl PiMessagesToolChoice {
    fn wire_value(&self) -> serde_json::Value {
        match self {
            Self::Auto => serde_json::json!("auto"),
            Self::None_ => serde_json::json!("none"),
            Self::Required => serde_json::json!("required"),
            Self::Function { name } => serde_json::json!({
                "type": "function",
                "function": {"name": name}
            }),
        }
    }
}

/// Typed native options for the pi-messages adapter. The whitelist members
/// `temperature`, `maxTokens`, `sessionId` and `cacheRetention` flow from
/// the neutral request (they are neutral fields on every adapter); these
/// options own the pi-specific `reasoning`, `toolChoice` and `debug`
/// members plus the simple/native distinction.
#[derive(Debug, Clone)]
pub struct PiMessagesOptions {
    /// Requested thinking level; `ThinkingLevel::None` projects the wire
    /// string `"off"`.
    pub reasoning: Option<ThinkingLevel>,
    pub tool_choice: Option<PiMessagesToolChoice>,
    /// Ask the backend for debug metadata (adds `?debug=1`).
    pub debug: bool,
    simple: bool,
}

impl PiMessagesOptions {
    /// Native options: the pi-specific members ride the wire verbatim.
    pub fn native(
        reasoning: Option<ThinkingLevel>,
        tool_choice: Option<PiMessagesToolChoice>,
        debug: bool,
    ) -> Self {
        Self {
            reasoning,
            tool_choice,
            debug,
            simple: false,
        }
    }

    /// Carry the neutral tool choice into the wire options.
    /// [`PiMessagesWireAdapter::stream_simple`] resolves reasoning from the
    /// request's thinking configuration.
    pub fn from_simple(options: &crate::api::contract::SimpleOptions) -> Self {
        Self {
            reasoning: None,
            tool_choice: options.tool_choice.map(|choice| match choice {
                crate::api::contract::SimpleToolChoice::Auto => PiMessagesToolChoice::Auto,
                crate::api::contract::SimpleToolChoice::None => PiMessagesToolChoice::None_,
            }),
            debug: false,
            simple: true,
        }
    }

    fn is_simple(&self) -> bool {
        self.simple
    }
}

/// pi-messages wire state for one dispatch. The registered provider profile
/// keeps only route, catalog and client state.
#[derive(Clone)]
pub struct PiMessagesWireAdapter {
    provider: PiMessagesRouteContext,
    native_options: Option<PiMessagesOptions>,
}

impl PiMessagesWireAdapter {
    pub fn new(provider: PiMessagesRouteContext) -> Self {
        Self {
            provider,
            native_options: None,
        }
    }

    pub fn with_options(provider: PiMessagesRouteContext, options: PiMessagesOptions) -> Self {
        Self {
            provider,
            native_options: Some(options),
        }
    }

    pub fn stream_simple(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        self.provider
            .stream_prepared_with_options(request, auth, self.native_options.clone())
    }
}

impl PiMessagesRouteContext {
    /// Build a per-call wire adapter without storing native options on the
    /// registered provider profile.
    pub fn with_native_options(self, options: PiMessagesOptions) -> PiMessagesWireAdapter {
        PiMessagesWireAdapter::with_options(self, options)
    }
}

impl PiMessagesRouteContext {
    fn resolve_model(&self, requested: &str) -> Option<&crate::provider::ModelInfo> {
        let id = requested.strip_prefix("radius:").unwrap_or(requested);
        self.models
            .iter()
            .find(|model| model.id == id)
            .or_else(|| self.models.iter().find(|model| model.id == requested))
    }

    /// The neutral entry (pi `streamSimple`): the simple bypass forwards the
    /// requested thinking level verbatim — no level-map clamp, no default
    /// maxTokens, no context clamp — and maps only the neutral tool choice.
    pub fn stream_simple(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        let options =
            PiMessagesOptions::from_simple(&crate::api::contract::SimpleOptions::default());
        self.stream_prepared_with_options(request, auth, Some(options))
    }

    fn unknown_model_error(&self, requested: &str) -> ProviderError {
        ProviderError::Config(ProviderErrorSummary::sanitized(format!(
            "unknown radius model: {requested}"
        )))
    }

    fn build_request_body_with_options(
        &self,
        request: &Request,
        native_options: Option<&PiMessagesOptions>,
        auth_env: &crate::auth::AuthEnv,
    ) -> Result<serde_json::Value, ProviderError> {
        let model = self
            .resolve_model(&request.model)
            .ok_or_else(|| self.unknown_model_error(&request.model))?;
        let options = native_options;

        let projection = crate::transcript::compile_request_projection(
            request,
            self.id(),
            Some(model),
            crate::WireApi::PiMessages,
        )?;
        let context: Vec<serde_json::Value> = projection
            .replay
            .messages
            .iter()
            .map(to_pi_wire_message)
            .collect();

        let mut wire_options = serde_json::Map::new();
        if let Some(temperature) = request.temperature {
            wire_options.insert("temperature".into(), serde_json::json!(temperature));
        }
        if let Some(max_tokens) = request.max_tokens {
            wire_options.insert("maxTokens".into(), serde_json::json!(max_tokens));
        }
        // Native options own the reasoning member; the simple entry derives
        // it from the request's thinking config (verbatim, unclamped).
        let reasoning = match options {
            Some(options) if !options.is_simple() => options.reasoning,
            Some(_) if request.thinking.enabled => Some(request.thinking.level),
            _ => None,
        };
        if let Some(level) = reasoning {
            wire_options.insert("reasoning".into(), serde_json::json!(reasoning_wire(level)));
        }
        let env_retention = auth_env
            .get("PI_CACHE_RETENTION")
            .or_else(|| request.callbacks.auth_env().get("PI_CACHE_RETENTION"))
            .map(|value| value.expose_secret())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| crate::api::shared::env::provider_env_value("PI_CACHE_RETENTION", None));
        if let Some(retention) =
            resolve_wire_cache_retention(request.cache_retention, env_retention.as_deref())
        {
            wire_options.insert("cacheRetention".into(), serde_json::json!(retention));
        }
        if let Some(session) = &request.session_id {
            wire_options.insert("sessionId".into(), serde_json::json!(session));
        }
        if let Some(choice) = options.and_then(|options| options.tool_choice.as_ref()) {
            wire_options.insert("toolChoice".into(), choice.wire_value());
        }

        Ok(serde_json::json!({
            "model": model.id,
            "context": { "messages": context },
            "options": wire_options,
        }))
    }

    fn uses_debug(&self, native_options: Option<&PiMessagesOptions>) -> bool {
        native_options.is_some_and(|options| options.debug)
    }
}

impl PiMessagesRouteContext {
    fn stream_prepared_with_options(
        &self,
        mut request: Request,
        auth: crate::auth::ResolvedAuth,
        native_options: Option<PiMessagesOptions>,
    ) -> EventStream {
        let projection = /* frozen call */ match crate::provider::request_projection(self, &request, crate::WireApi::PiMessages) {
            Ok(facts) => facts,
            Err(error) => return Box::pin(futures_util::stream::once(async move { Err(error) })),
        };
        let event_projection = projection.clone();
        crate::stream::project_call(event_projection, || -> EventStream {
            request.callbacks = request.callbacks.ensure_call_scope();
            let bearer = match auth.scheme {
                crate::auth::AuthScheme::Bearer if !auth.secret.expose_secret().is_empty() => {
                    format!("Bearer {}", auth.secret.expose_secret())
                }
                crate::auth::AuthScheme::Bearer => {
                    let provider_id = self.id().to_owned();
                    return Box::pin(futures_util::stream::once(async move {
                        Err(ProviderError::CredentialNeeded { provider_id })
                    }));
                }
                crate::auth::AuthScheme::ApiKey
                | crate::auth::AuthScheme::AwsSigV4(_)
                | crate::auth::AuthScheme::AnthropicFederation => {
                    return Box::pin(futures_util::stream::iter(vec![Err(
                        ProviderError::Config(ProviderErrorSummary::attested_static(
                            "pi-messages accepts only Bearer authentication",
                        )),
                    )]));
                }
            };
            let model = match self.resolve_model(&request.model).cloned() {
                Some(model) => model,
                None => {
                    let error = self.unknown_model_error(&request.model);
                    return Box::pin(futures_util::stream::iter(vec![Err(error)]));
                }
            };
            if let Err(error) = self.validate_model_origin(&model) {
                return Box::pin(futures_util::stream::once(async move { Err(error) }));
            }
            let body = match self.build_request_body_with_options(
                &request,
                native_options.as_ref(),
                &auth.env,
            ) {
                Ok(body) => body,
                Err(error) => return Box::pin(futures_util::stream::iter(vec![Err(error)])),
            };

            let base = model.base_url.as_deref().unwrap_or(&self.base_url);
            let suffix = if self.uses_debug(native_options.as_ref()) {
                "messages?debug=1"
            } else {
                "messages"
            };
            let req = self.client.client().post(join_endpoint(base, suffix));
            request
                .callbacks
                .client_identity
                .get_or_insert_with(Default::default);
            let headers = ProviderHeaders::default().prepare_chat_headers(
                Some(&model),
                (self.id(), base),
                &[
                    ("authorization".into(), bearer),
                    ("accept".into(), "text/event-stream".into()),
                    ("content-type".into(), "application/json".into()),
                ],
                &request,
                OptionsOverlay::Folded,
                None,
            );

            let requested_model = model.id.clone();
            let callbacks = request.callbacks.clone();
            let cancel = request.cancel;
            let telemetry = request.telemetry_context.clone();
            let snapshot = crate::stream::ProducerSnapshot::with_projection(projection);
            let producer_snapshot = snapshot.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let producer_cancel = cancel.clone();

            let tx_closed = tx.clone();
            let producer = async move {
                let run = async {
                    let result = async {
                        let req = headers
                            .resolve(&callbacks)
                            .await?
                            .transform_assembled(&callbacks, &[])
                            .await?
                            .apply(req)?;
                        let body = callbacks
                            .apply_payload_async(crate::callbacks::ORDINARY_PAYLOAD_VARIANT, body)
                            .await?;
                        stream_pi_messages_http(
                            req,
                            body,
                            &requested_model,
                            producer_cancel.clone(),
                            callbacks,
                            producer_snapshot.clone(),
                            &tx,
                        )
                        .await
                        .map_err(|error| producer_snapshot.failure(error))
                    }
                    .await;
                    match result {
                        Ok(()) | Err(ProviderError::Cancelled) => {}
                        Err(error) => {
                            let _ =
                                crate::stream::send_or_cancel(&producer_cancel, &tx, Err(error))
                                    .await;
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = producer_cancel.cancelled() => (),
                    _ = tx_closed.closed() => (),
                    _ = run => (),
                }
            };
            if let Some(context) = telemetry {
                tokio::spawn(context.instrument(producer));
            } else {
                tokio::spawn(producer);
            }
            Box::pin(crate::stream::CancelAwareReceiverStream::with_snapshot(
                rx, cancel, snapshot,
            ))
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pi_messages_http(
    req: reqwest::RequestBuilder,
    body: serde_json::Value,
    requested_model: &str,
    cancel: CancellationToken,
    callbacks: crate::callbacks::RequestCallbacks,
    snapshot: crate::stream::ProducerSnapshot,
    tx: &tokio::sync::mpsc::Sender<Result<AssistantStreamEvent, ProviderError>>,
) -> Result<(), ProviderError> {
    let response = req.json(&body).send().await.map_err(|error| {
        if error.is_timeout() {
            ProviderError::Timeout
        } else if error.is_redirect() {
            ProviderError::Network(ProviderErrorSummary::attested_static("too many redirects"))
        } else {
            ProviderError::Network(ProviderErrorSummary::sanitized(error.to_string()))
        }
    })?;

    let status = response.status();
    if status.is_success() {
        snapshot.received_response();
    }
    // The response observer fires before the status failure and before any
    // body processing (pi onResponse ordering).
    crate::http::notify_response(&callbacks, status, response.headers()).await?;
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        return Err(map_pi_messages_status(status, &body_text));
    }
    if matches!(status.as_u16(), 204 | 205) {
        return Err(ProviderError::StreamError(
            ProviderErrorSummary::attested_static("pi-messages response has no body"),
        ));
    }

    let mut mapper = PiMessagesSseMapper::new(requested_model);
    snapshot.record(&mapper.partial());
    let mut byte_stream = response.bytes_stream();
    let mut decoder = SseDataDecoder::default();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            chunk = byte_stream.next() => chunk,
        };
        let eof = chunk.is_none();
        let frames = match chunk {
            Some(Ok(bytes)) => decoder.push(&bytes),
            Some(Err(error)) => {
                return Err(ProviderError::Network(ProviderErrorSummary::sanitized(
                    error.to_string(),
                )));
            }
            None => decoder.finish(),
        };
        for frame in frames {
            let Some(event) = parse_pi_messages_data(&frame)? else {
                continue;
            };
            callbacks.notify_raw_async(&event).await?;
            let outgoing = mapper.convert(event);
            snapshot.record_partial(mapper.partial_snapshot());
            let outgoing = outgoing?;
            if outgoing.is_terminal() {
                // A terminal frame owns the result even while the remote response stays open.
                drop(byte_stream);
                return crate::stream::send_or_cancel(&cancel, tx, Ok(outgoing))
                    .await
                    .map(|_| ());
            }
            crate::stream::send_or_cancel(&cancel, tx, Ok(outgoing)).await?;
        }
        if eof {
            return Err(ProviderError::StreamError(
                ProviderErrorSummary::attested_static(
                    "pi-messages stream ended without a terminal event",
                ),
            ));
        }
    }
}

fn invalid_event(reason: &str) -> ProviderError {
    ProviderError::StreamError(ProviderErrorSummary::sanitized(format!(
        "Invalid pi-messages streaming event: {reason}"
    )))
}

/// Decode the joined data lines. Pi skips empty and falsy payloads, and uses
/// its own structured `done` or `error` to terminate the call.
fn parse_pi_messages_data(data: &str) -> Result<Option<serde_json::Value>, ProviderError> {
    let data = crate::schema::ecma_number::js_trim(data);
    if data.is_empty() || data == "[DONE]" {
        return Ok(None);
    }
    let event: serde_json::Value =
        serde_json::from_str(data).map_err(|_| invalid_event("frame payload is not JSON"))?;
    Ok(match &event {
        serde_json::Value::Null | serde_json::Value::Bool(false) => None,
        serde_json::Value::Number(number) if number.as_f64() == Some(0.0) => None,
        serde_json::Value::String(text) if text.is_empty() => None,
        _ => Some(event),
    })
}

fn map_pi_messages_status(status: reqwest::StatusCode, body: &str) -> ProviderError {
    let message = format_pi_messages_http_error(status, body);
    match status.as_u16() {
        401 | 403 => ProviderError::AuthFailed(ProviderErrorSummary::sanitized(message)),
        429 => ProviderError::RateLimited {
            retry_after_ms: None,
        },
        408 | 504 => ProviderError::Timeout,
        code => ProviderError::ServiceFault {
            status: code,
            error_name: None,
            retry_after_ms: None,
            detail: ProviderErrorSummary::sanitized(message),
        },
    }
}

/// pi `formatPiMessagesResponseError`: `"{status} {statusText}: {suffix}"`
/// where the suffix prefers the JSON `error.message` and appends
/// `" ({code})"` when the JSON error carries a string code; the raw body is
/// the fallback suffix.
fn format_pi_messages_http_error(status: reqwest::StatusCode, body: &str) -> String {
    let status_text = status.canonical_reason().unwrap_or_default();
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let suffix = error
        .and_then(|value| value["message"].as_str())
        .unwrap_or(body);
    let code_suffix = error
        .and_then(|value| value["code"].as_str())
        .filter(|code| !code.is_empty())
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    format!("{} {status_text}: {suffix}{code_suffix}", status.as_u16())
}

/// pi `createEmptyUsage`.
fn empty_usage() -> Usage {
    Usage::default()
}

/// Stateful event converter (pi `createEventConverter`): accumulates the
/// partial assistant message, validating the typed event shapes
/// fail-closed (a delta without its start, an unknown member or a
/// malformed terminal never trusts the server).
struct PiMessagesSseMapper {
    message: crate::message::AssistantMessage,
    /// Contiguous content blocks so emitted indices also index the partial.
    blocks: Vec<AssistantContent>,
    tool_json: std::collections::HashMap<usize, crate::streaming_json::ToolCallArgumentsStream>,
}

impl Provider for PiMessagesRouteContext {
    fn validate_simple_options(
        &self,
        model: &crate::provider::ModelInfo,
        _options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        self.validate_model_origin(model)?;
        PiMessagesChatApi::new(self.clone(), model.clone()).map(|_| ())
    }

    fn replace_model_catalog(
        &mut self,
        models: Vec<crate::provider::ModelInfo>,
    ) -> Result<(), ProviderError> {
        for model in &models {
            self.validate_simple_options(model, &crate::api::contract::SimpleOptions::default())?;
        }
        self.models = models;
        Ok(())
    }

    fn prepare_simple_request(&self, _model: &crate::provider::ModelInfo, _request: &mut Request) {
        // Pi's neutral entry preserves the requested level and lets the wire
        // adapter perform its own disabled-thinking fallback.
    }

    fn skips_shared_request_preparation(&self, _model: &crate::provider::ModelInfo) -> bool {
        true
    }

    fn stream_model_resource_attempt(
        &self,
        model: crate::provider::ModelInfo,
        options: crate::api::contract::SimpleOptions,
        request: Request,
        auth: crate::auth::ResolvedAuth,
        attempt: crate::provider::AttemptContext,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        let mut provider = self.clone();
        if let Some(base_url) = model.base_url.clone() {
            provider.base_url = base_url;
        }
        provider
            .with_models(vec![model])
            .with_native_options(PiMessagesOptions::from_simple(&options))
            .stream_resource_attempt(request, auth, attempt, resources)
    }

    fn id(&self) -> &str {
        "radius"
    }

    fn models(&self) -> &[crate::provider::ModelInfo] {
        &self.models
    }

    fn stream_prepared(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        self.stream_prepared_with_options(request, auth, None)
    }
}

impl Provider for PiMessagesWireAdapter {
    fn validate_simple_options(
        &self,
        model: &crate::provider::ModelInfo,
        options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        self.provider.validate_simple_options(model, options)
    }

    fn id(&self) -> &str {
        self.provider.id()
    }

    fn prepare_simple_request(&self, _model: &crate::provider::ModelInfo, _request: &mut Request) {
        // Preserve Pi's neutral thinking level for adapter-owned validation.
    }

    fn skips_shared_request_preparation(&self, _model: &crate::provider::ModelInfo) -> bool {
        true
    }

    fn models(&self) -> &[crate::provider::ModelInfo] {
        self.provider.models()
    }

    fn stream_prepared(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        self.provider
            .stream_prepared_with_options(request, auth, self.native_options.clone())
    }
}

impl PiMessagesSseMapper {
    fn new(requested_model: &str) -> Self {
        let message = crate::message::AssistantMessage {
            projection: None,
            content: Vec::new(),
            api: crate::ApiKind::OpenAi,
            provider: "radius".to_owned(),
            deferred: None,
            model: requested_model.to_owned(),
            response_model: None,
            wire: Some(WireApi::PiMessages),
            response_id: None,
            usage: empty_usage(),
            stop_reason: StopReason::Pending,
            error_message: None,
            timestamp_ms: crate::time::now_ms(),
            diagnostics: Vec::new(),
            duration_ms: None,
            raw_stop_reason: None,
            provider_thinking_level: None,
        };
        Self {
            message,
            blocks: Vec::new(),
            tool_json: std::collections::HashMap::new(),
        }
    }

    fn partial(&self) -> crate::message::AssistantMessage {
        self.partial_snapshot().into_message()
    }

    fn partial_snapshot(&self) -> crate::stream::ToolCallDeltaPartial {
        let mut partial = self.message.clone();
        partial.content.clone_from(&self.blocks);
        crate::stream::ToolCallDeltaPartial::with_arguments(
            partial,
            self.tool_json
                .iter()
                .map(|(index, json)| (*index, json.preview()))
                .collect(),
        )
    }

    fn content_index(event: &serde_json::Value) -> Result<usize, ProviderError> {
        event
            .get("contentIndex")
            .and_then(|index| index.as_u64())
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| invalid_event("event contentIndex is not a valid index"))
    }

    fn start_block(
        &mut self,
        event: &serde_json::Value,
        content: AssistantContent,
    ) -> Result<usize, ProviderError> {
        let index = Self::content_index(event)?;
        if index == self.blocks.len() {
            self.blocks.push(content);
        } else if let Some(block) = self.blocks.get_mut(index) {
            *block = content;
        } else {
            return Err(invalid_event("contentIndex skips an unstarted block"));
        }
        self.tool_json.remove(&index);
        Ok(index)
    }

    fn convert(&mut self, event: serde_json::Value) -> Result<AssistantStreamEvent, ProviderError> {
        let kind = event
            .get("type")
            .and_then(|value| value.as_str())
            .ok_or_else(|| invalid_event("event has no type"))?;
        let outgoing = match kind {
            "start" => AssistantStreamEvent::Start {
                partial: self.partial(),
            },
            "text_start" => {
                let index = self.start_block(
                    &event,
                    AssistantContent::Text {
                        text: String::new(),
                        signature: None,
                    },
                )?;
                AssistantStreamEvent::TextStart {
                    content_index: index,
                    partial: self.partial(),
                }
            }
            "text_delta" => {
                let index = Self::content_index(&event)?;
                let delta = string_member(&event, "delta")?;
                let block = self
                    .blocks
                    .get_mut(index)
                    .ok_or_else(|| invalid_event("text_delta arrived before its text_start"))?;
                let AssistantContent::Text { text, .. } = block else {
                    return Err(invalid_event("text delta on a non-text block"));
                };
                text.push_str(&delta);
                AssistantStreamEvent::TextDelta {
                    content_index: index,
                    delta,
                    partial: self.partial(),
                }
            }
            "text_end" => {
                let index = Self::content_index(&event)?;
                let content = string_member(&event, "content")?;
                let signature = optional_string_member(&event, "contentSignature");
                let Some(block @ AssistantContent::Text { .. }) = self.blocks.get_mut(index) else {
                    return Err(invalid_event("text_end arrived before its text_start"));
                };
                *block = AssistantContent::Text {
                    text: content.clone(),
                    signature: signature.clone(),
                };
                AssistantStreamEvent::TextEnd {
                    content_index: index,
                    content,
                    partial: self.partial(),
                }
            }
            "thinking_start" => {
                let index = self.start_block(
                    &event,
                    AssistantContent::Thinking {
                        thinking: String::new(),
                        signature: None,
                    },
                )?;
                AssistantStreamEvent::ThinkingStart {
                    content_index: index,
                    partial: self.partial(),
                }
            }
            "thinking_delta" => {
                let index = Self::content_index(&event)?;
                let delta = string_member(&event, "delta")?;
                let block = self.blocks.get_mut(index).ok_or_else(|| {
                    invalid_event("thinking_delta arrived before its thinking_start")
                })?;
                let AssistantContent::Thinking { thinking, .. } = block else {
                    return Err(invalid_event("thinking delta on a non-thinking block"));
                };
                thinking.push_str(&delta);
                AssistantStreamEvent::ThinkingDelta {
                    content_index: index,
                    delta,
                    partial: self.partial(),
                }
            }
            "thinking_end" => {
                let index = Self::content_index(&event)?;
                let content = string_member(&event, "content")?;
                let signature = optional_string_member(&event, "contentSignature");
                let redacted = event
                    .get("redacted")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                let Some(block @ AssistantContent::Thinking { .. }) = self.blocks.get_mut(index)
                else {
                    return Err(invalid_event(
                        "thinking_end arrived before its thinking_start",
                    ));
                };
                *block = if redacted {
                    // pi stores the redacted payload in thinkingSignature and
                    // keeps an empty thinking string.
                    AssistantContent::RedactedThinking {
                        data: signature.clone().unwrap_or_default(),
                    }
                } else {
                    AssistantContent::Thinking {
                        thinking: content.clone(),
                        signature: signature.clone(),
                    }
                };
                AssistantStreamEvent::ThinkingEnd {
                    content_index: index,
                    content,
                    partial: self.partial(),
                }
            }
            "toolcall_start" => {
                let id = string_member(&event, "id")?;
                let tool_name = string_member(&event, "toolName")?;
                let index = self.start_block(
                    &event,
                    AssistantContent::ToolCall {
                        tool_call: ToolCall {
                            id,
                            name: tool_name,
                            arguments: "{}".to_owned(),
                            namespace: None,
                            arguments_error: None,
                            signature: None,
                        },
                    },
                )?;
                self.tool_json
                    .insert(index, crate::streaming_json::ToolCallArgumentsStream::new());
                AssistantStreamEvent::ToolCallStart {
                    content_index: index,
                    partial: self.partial(),
                }
            }
            "toolcall_delta" => {
                let index = Self::content_index(&event)?;
                let delta = string_member(&event, "delta")?;
                let json = self
                    .tool_json
                    .get_mut(&index)
                    .ok_or_else(|| invalid_event("toolcall_delta arrived before its start"))?;
                json.append(&delta);
                json.update_preview();
                AssistantStreamEvent::ToolCallDelta {
                    content_index: index,
                    delta,
                    partial: self.partial_snapshot(),
                }
            }
            "toolcall_end" => {
                let index = Self::content_index(&event)?;
                let Some(AssistantContent::ToolCall { tool_call: block }) =
                    self.blocks.get_mut(index)
                else {
                    return Err(invalid_event(
                        "toolcall_end arrived before its toolcall_start",
                    ));
                };
                let tool_call = event
                    .get("toolCall")
                    .ok_or_else(|| invalid_event("toolcall_end has no toolCall"))?;
                let id = tool_call
                    .get("id")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| invalid_event("toolCall.id is not a string"))?
                    .to_owned();
                let name = tool_call
                    .get("name")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| invalid_event("toolCall.name is not a string"))?
                    .to_owned();
                let arguments = tool_call
                    .get("arguments")
                    .and_then(|value| value.as_object())
                    .ok_or_else(|| invalid_event("toolCall.arguments is not an object"))?;
                let signature = tool_call
                    .get("thoughtSignature")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                let finalized = ToolCall {
                    id,
                    name,
                    arguments: serde_json::Value::Object(arguments.clone()).to_string(),
                    namespace: optional_string_member(tool_call, "namespace"),
                    arguments_error: optional_string_member(tool_call, "argumentsError")
                        .map(|_| "provider reported invalid tool arguments".to_owned()),
                    signature,
                };
                // The end event is authoritative, even when no deltas were
                // sent or its arguments differ from the streamed preview.
                *block = finalized.clone();
                self.tool_json.remove(&index);
                AssistantStreamEvent::ToolCallEnd {
                    content_index: index,
                    tool_call: finalized,
                    partial: self.partial(),
                }
            }
            "done" | "error" => {
                let reason = match (kind, event["reason"].as_str()) {
                    ("done", Some("stop")) => StopReason::Stop,
                    ("done", Some("length")) => StopReason::Length,
                    ("done", Some("toolUse")) => StopReason::ToolUse,
                    ("error", Some("aborted")) => StopReason::Aborted,
                    ("error", Some("error")) => StopReason::Error,
                    _ => return Err(invalid_event("invalid terminal stop reason")),
                };
                self.message.usage = parse_usage(&event)?;
                if let Some(id) = optional_string_member(&event, "responseId") {
                    self.message.response_id = Some(id);
                }
                if let Some(model) = optional_string_member(&event, "responseModel") {
                    self.message.response_model = Some(model);
                }
                if let Some(level) = optional_string_member(&event, "providerThinkingLevel") {
                    self.message.provider_thinking_level = Some(level);
                }
                if let Some(rewrite) = event.get("rewrite") {
                    self.append_rewrite_diagnostic(rewrite)?;
                }
                self.message.stop_reason = reason;
                if kind == "done" {
                    if matches!(reason, StopReason::Stop | StopReason::ToolUse)
                        && !self.tool_json.is_empty()
                    {
                        return Err(invalid_event(
                            "pi-messages completed with an unfinished tool call",
                        ));
                    }
                    AssistantStreamEvent::Done {
                        reason,
                        message: self.partial(),
                    }
                } else {
                    let detail = optional_string_member(&event, "errorMessage")
                        .map(ProviderErrorSummary::sanitized);
                    self.message.error_message = detail.as_ref().map(ToString::to_string);
                    return Err(if reason == StopReason::Aborted {
                        ProviderError::Cancelled
                    } else {
                        ProviderError::StreamError(detail.unwrap_or_else(|| {
                            ProviderErrorSummary::attested_static("pi-messages error event")
                        }))
                    });
                }
            }
            other => {
                return Err(invalid_event(&format!("unknown event type '{other}'")));
            }
        };
        Ok(outgoing)
    }

    fn append_rewrite_diagnostic(
        &mut self,
        rewrite: &serde_json::Value,
    ) -> Result<(), ProviderError> {
        let policy_id = rewrite
            .get("policyId")
            .and_then(|value| value.as_str())
            .ok_or_else(|| invalid_event("rewrite has no policyId"))?;
        let detail = serde_json::to_string(rewrite)
            .map_err(|_| invalid_event("rewrite impact is not serializable"))?;
        self.message
            .diagnostics
            .push(crate::stream::AssistantDiagnostic {
                kind: "pi_messages_rewrite".to_owned(),
                reason: policy_id.to_owned(),
                detail: Some(detail),
            });
        Ok(())
    }
}

fn string_member(event: &serde_json::Value, member: &str) -> Result<String, ProviderError> {
    event
        .get(member)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or_else(|| invalid_event(&format!("event member '{member}' is not a string")))
}

fn optional_string_member(event: &serde_json::Value, member: &str) -> Option<String> {
    event
        .get(member)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn parse_usage(event: &serde_json::Value) -> Result<Usage, ProviderError> {
    let usage = event
        .get("usage")
        .and_then(|value| value.as_object())
        .ok_or_else(|| invalid_event("terminal event has no usage object"))?;
    let number = |name: &str| -> Result<u32, ProviderError> {
        usage
            .get(name)
            .and_then(|value| value.as_u64())
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| invalid_event(&format!("usage member '{name}' is not a number")))
    };
    let optional = |name: &str| -> Result<Option<u64>, ProviderError> {
        match usage.get(name) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| invalid_event(&format!("usage member '{name}' is not a number"))),
        }
    };
    Ok(Usage {
        input_tokens: number("input")?,
        output_tokens: number("output")?,
        cache_read_tokens: number("cacheRead")?,
        cache_write_tokens: number("cacheWrite")?,
        cache_write_1h_tokens: optional("cacheWrite1h")?,
        reasoning_tokens: optional("reasoning")?,
        total_tokens: optional("totalTokens")?,
        service_tier: None,
        effective_service_tier: None,
        cost: parse_cost(usage.get("cost"))?,
        reported: true,
    })
}

fn parse_cost(value: Option<&serde_json::Value>) -> Result<CostBreakdown, ProviderError> {
    let Some(cost) = value.filter(|value| !value.is_null()) else {
        return Ok(CostBreakdown::default());
    };
    let amount = |name: &str| {
        cost[name]
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or_else(|| invalid_event(&format!("usage cost '{name}' is not a valid amount")))
    };
    Ok(CostBreakdown {
        input_cost: amount("input")?,
        output_cost: amount("output")?,
        cache_read_cost: amount("cacheRead")?,
        cache_write_cost: amount("cacheWrite")?,
        total: amount("total")?,
        total_from_provider: cost["totalFromProvider"].as_bool().unwrap_or(false),
    })
}

// ---------------------------------------------------------------------------
// Public complete-Chat registration (Models four entries)
// ---------------------------------------------------------------------------

/// The registered `pi-messages` complete-Chat adapter.
#[derive(Clone)]
pub struct PiMessagesChatApi {
    api_id: crate::types::ApiId,
    provider: PiMessagesRouteContext,
    model: crate::provider::ModelInfo,
}

impl std::fmt::Debug for PiMessagesChatApi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PiMessagesChatApi")
            .field("api_id", &self.api_id)
            .finish_non_exhaustive()
    }
}

impl PiMessagesChatApi {
    /// Build the adapter over one complete Chat model record. The record
    /// must be a valid `pi-messages` wire record; anything else is a typed
    /// rejection.
    pub fn new(
        provider: PiMessagesRouteContext,
        model: crate::provider::ModelInfo,
    ) -> Result<Self, ProviderError> {
        if model.wire_api != WireApi::PiMessages
            || model.id.trim().is_empty()
            || model.validate().is_err()
        {
            return Err(ProviderError::Config(
                ProviderErrorSummary::attested_static(
                    "pi-messages adapters require a valid complete Chat model record",
                ),
            ));
        }
        Ok(Self {
            api_id: crate::types::ApiId::new("pi-messages"),
            provider,
            model,
        })
    }
}

impl crate::api::contract::ChatApi<PiMessagesOptions> for PiMessagesChatApi {
    fn validate_simple_options(
        &self,
        model: &crate::provider::ModelInfo,
        options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        Provider::validate_simple_options(&self.provider, model, options)
    }

    fn prepare_simple_request(&self, _model: &crate::provider::ModelInfo, _request: &mut Request) {
        // Preserve Pi's neutral thinking level for adapter-owned validation.
    }

    fn skips_shared_request_preparation(&self, _model: &crate::provider::ModelInfo) -> bool {
        true
    }

    fn api_id(&self) -> &crate::types::ApiId {
        &self.api_id
    }

    fn provider_id(&self) -> &str {
        "radius"
    }

    fn complete_record(&self) -> crate::provider::ModelInfo {
        self.model.clone()
    }

    fn simple_options(&self) -> PiMessagesOptions {
        PiMessagesOptions::from_simple(&crate::api::contract::SimpleOptions::default())
    }

    fn simple_options_for(
        &self,
        options: &crate::api::contract::SimpleOptions,
    ) -> PiMessagesOptions {
        PiMessagesOptions::from_simple(options)
    }

    fn validate_native_request(
        &self,
        model: &crate::provider::ModelInfo,
        request: &Request,
        _options: &PiMessagesOptions,
    ) -> Result<(), ProviderError> {
        if model.wire_api != WireApi::PiMessages {
            return Err(ProviderError::Config(
                ProviderErrorSummary::attested_static(
                    "pi-messages adapters require a valid complete Chat model record",
                ),
            ));
        }
        self.provider.validate_model_origin(model)?;
        crate::provider::validate_request_structure_for_model(
            self.provider_id(),
            Some(model),
            request,
        )
    }

    fn stream_prepared(
        &self,
        request: Request,
        options: PiMessagesOptions,
        auth: crate::auth::ResolvedAuth,
    ) -> EventStream {
        self.stream_model_resource_prepared(self.model.clone(), request, options, auth, None)
    }

    fn stream_model_resource_prepared(
        &self,
        model: crate::provider::ModelInfo,
        mut request: Request,
        options: PiMessagesOptions,
        auth: crate::auth::ResolvedAuth,
        _resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        if let Err(error) = self.validate_native_request(&model, &request, &options) {
            return Box::pin(futures_util::stream::once(async move { Err(error) }));
        }
        if !options.is_simple() {
            // Native reasoning owns the wire projection; neutral thinking
            // fields stay unused on this path.
            request.thinking = Default::default();
        }
        self.provider
            .clone()
            .with_models(vec![model])
            .stream_prepared_with_options(request, auth, Some(options))
    }
}
