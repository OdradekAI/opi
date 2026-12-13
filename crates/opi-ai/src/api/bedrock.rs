//! AWS Bedrock Converse wire adapter.
//!
//! This module owns request projection, endpoint/auth selection, SigV4
//! signing, Converse event-stream decoding and the direct Chat API. Provider
//! identity, model catalog and immutable route configuration live in
//! [`crate::providers::bedrock`].

pub mod event_stream;

use std::sync::Arc;

use futures_util::{StreamExt, stream};
use secrecy::{ExposeSecret, SecretString};
use tokio_util::sync::CancellationToken;

use crate::api::shared::headers::ProviderHeaders;
use crate::api::strict_tool_limits;
use crate::auth::aws::sigv4::{self, AwsCredentials, sign_request};
use crate::constrained_sampling::{ConstrainedSampling, StrictPreference};
use crate::message::{AssistantContent, AssistantMessage, ToolCall};
use crate::model_info::{
    bedrock_model_candidates as model_candidates,
    supports_bedrock_adaptive_thinking as supports_adaptive_thinking,
};
use crate::provider::routes::BedrockRouteContext;
use crate::provider::{
    AttemptContext, EventStream, ModelInfo, PayloadVariant, Provider, ProviderError,
    ProviderErrorSummary, Request,
};
use crate::retry::smithy as retry;
use crate::stream::{
    AssistantStreamEvent, CancelAwareReceiverStream, StopReason, Usage, send_or_cancel,
};

/// Bedrock Converse wire state for one dispatch. The registered provider
/// profile owns route, catalog, clients and retry configuration. Native
/// options stay on this short-lived adapter so a shared profile remains
/// immutable across concurrent calls.
#[derive(Clone)]
pub struct BedrockWireAdapter {
    provider: BedrockRouteContext,
    native_options: Option<BedrockOptions>,
}

struct ConversePayload {
    body: serde_json::Value,
    has_preferred_strict_tools: bool,
}

/// Shared body-builder surface used by direct adapter tests and integrations
/// that need to inspect the exact Converse JSON before dispatch.
pub trait BedrockBodyBuilder {
    fn build_converse_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, crate::provider::ProviderError>;
}

impl BedrockWireAdapter {
    pub fn new(provider: BedrockRouteContext) -> Self {
        Self {
            provider,
            native_options: None,
        }
    }

    pub fn with_options(provider: BedrockRouteContext, options: BedrockOptions) -> Self {
        Self {
            provider,
            native_options: Some(options),
        }
    }

    /// Dispatch one simple Converse attempt with resolved authentication.
    /// Use [`crate::Models`] for whole-call retry and downgrade handling.
    pub fn stream_simple(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        self.provider
            .stream_prepared_with_options(request, auth, self.native_options.clone(), None)
    }

    pub fn build_converse_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, crate::provider::ProviderError> {
        let disable_preferred_strict =
            strict_tool_limits::has_exceeded(request.session_id.as_deref());
        self.provider
            .build_converse_payload(
                request,
                None,
                self.native_options.as_ref(),
                disable_preferred_strict,
            )
            .map(|payload| payload.body)
    }
}

impl BedrockRouteContext {
    /// Build a per-call wire adapter without storing native options on the
    /// registered provider profile.
    pub fn with_native_options(self, options: BedrockOptions) -> BedrockWireAdapter {
        BedrockWireAdapter::with_options(self, options)
    }
}

impl BedrockRouteContext {
    /// Build the Converse API request body using the current session preference.
    pub fn build_converse_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, crate::provider::ProviderError> {
        let disable_preferred_strict =
            strict_tool_limits::has_exceeded(request.session_id.as_deref());
        self.build_converse_payload(request, None, None, disable_preferred_strict)
            .map(|payload| payload.body)
    }

    /// Body assembly with the dispatch region (task 20.42): GovCloud
    /// regions omit Claude `thinking.display`/binding controls until the
    /// GovCloud Converse schema catches up (pi pins the same omissions).
    fn build_converse_payload(
        &self,
        request: &Request,
        gov_region: Option<&str>,
        native_options: Option<&BedrockOptions>,
        disable_preferred_strict: bool,
    ) -> Result<ConversePayload, ProviderError> {
        let model_id = request
            .model
            .strip_prefix("bedrock:")
            .unwrap_or(&request.model);
        let selected_model = self.models.iter().find(|model| model.id == model_id);
        let projection = crate::transcript::compile_request_projection(
            request,
            &self.provider_identity,
            selected_model,
            crate::WireApi::BedrockConverseStream,
        )?;
        let transcript = projection.transcript.as_ref();
        let system_prompt = crate::transcript::get_initial_system_message(transcript.messages())
            .map(crate::transcript::system_message_text)
            .unwrap_or_default();
        let current_tools = crate::transcript::get_current_tools(transcript.messages());
        let model = self.models.iter().find(|model| model.id == model_id);
        // This model may advertise strict tool sampling.
        let supports_strict = model
            .and_then(|model| model.compat.as_bedrock_converse_stream())
            .is_some_and(|compat| compat.supports_strict_tools);

        // Canonical replay projection (task 20.7) before body building.
        let replay = &projection.replay;
        let is_claude = model
            .map(|model| is_anthropic_claude_model(&model.id, &model.display_name))
            .unwrap_or_else(|| model_id.contains("anthropic.claude"));
        let mut body = serde_json::json!({
            "messages": serialize_converse_messages(&replay.messages, is_claude),
        });

        // Cache points (task 20.42, pi `supportsPromptCaching` +
        // `resolveCacheRetention`): the default retention keeps pi's
        // "short" default, so cache points ride supported Claude models
        // unless the request disables them.
        let retention = request.cache_retention;
        let caches = retention != crate::provider::CacheRetention::Disabled
            && model.is_some_and(|model| supports_prompt_caching(&model.id, &model.display_name));
        if !system_prompt.is_empty() {
            let mut blocks = vec![serde_json::json!({"text": system_prompt})];
            if caches {
                blocks.push(cache_point_block(retention));
            }
            body["system"] = serde_json::Value::Array(blocks);
        }

        if caches
            && let Some(last) = body["messages"]
                .as_array_mut()
                .and_then(|messages| messages.last_mut())
            && last.get("role").and_then(|role| role.as_str()) == Some("user")
            && let Some(content) = last.get_mut("content").and_then(|c| c.as_array_mut())
        {
            content.push(cache_point_block(retention));
        }

        let mut inference_config = serde_json::json!({});
        let max_tokens = request.max_tokens.or_else(|| {
            model
                .filter(|_| is_claude)
                .map(|model| model.capabilities.max_output_tokens)
        });
        if let Some(max_tokens) = max_tokens {
            inference_config["maxTokens"] = serde_json::Value::Number(max_tokens.into());
        }
        if let Some(temp) = request.temperature
            && let Some(n) = serde_json::Number::from_f64(temp)
        {
            inference_config["temperature"] = serde_json::Value::Number(n);
        }
        if !request.stop_sequences.is_empty() {
            inference_config["stopSequences"] = serde_json::Value::Array(
                request
                    .stop_sequences
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            );
        }
        body["inferenceConfig"] = inference_config;

        let mut has_preferred_strict_tools = false;
        let tool_choice = native_options.and_then(|options| options.tool_choice.as_ref());
        // Disabled tools contribute no declaration and need no strict projection.
        if !current_tools.is_empty() && tool_choice != Some(&BedrockToolChoice::None_) {
            let tools = current_tools
                .iter()
                .map(|tool| {
                    let preferred = matches!(
                        tool.constrained_sampling,
                        Some(ConstrainedSampling::JsonSchema {
                            strict: StrictPreference::Prefer,
                        })
                    );
                    let strict = if disable_preferred_strict && preferred {
                        None
                    } else {
                        crate::constrained_sampling::resolve_json_schema_strict_sampling(
                            tool,
                            supports_strict,
                            &crate::constrained_sampling::NoRejectedKeywords,
                        )
                        .map_err(|error| {
                            ProviderError::Config(ProviderErrorSummary::sanitized(error.detail()))
                        })?
                    };
                    let schema = if strict == Some(true) {
                        has_preferred_strict_tools |= preferred;
                        crate::constrained_sampling::make_strict_json_schema(
                            &tool.input_schema,
                            &crate::constrained_sampling::NoRejectedKeywords,
                        )
                        .expect("resolve succeeded so the conversion succeeds")
                    } else {
                        tool.input_schema.clone()
                    };
                    let mut spec = serde_json::json!({
                        "toolSpec": {
                            "name": tool.name,
                            "description": tool.description,
                            "inputSchema": {"json": schema},
                        }
                    });
                    if strict == Some(true) {
                        spec["toolSpec"]["strict"] = serde_json::Value::Bool(true);
                    }
                    Ok(spec)
                })
                .collect::<Result<Vec<_>, crate::provider::ProviderError>>()?;
            let mut config = serde_json::json!({ "tools": tools });
            if let Some(choice) = tool_choice {
                config["toolChoice"] = match choice {
                    BedrockToolChoice::Auto => serde_json::json!({"auto": {}}),
                    BedrockToolChoice::Any => serde_json::json!({"any": {}}),
                    BedrockToolChoice::None_ => unreachable!("excluded above"),
                    BedrockToolChoice::Named(name) => serde_json::json!({"tool": {"name": name}}),
                };
            }
            body["toolConfig"] = config;
        }

        // Reasoning fields (task 20.42, pi `buildAdditionalModelRequestFields`):
        // the native `reasoning` level owns the projection; the neutral
        // entry consumes the compiled request thinking (budget table plus
        // answer-room clamp in `compile_prepared_request`).
        let model_thinking = model.is_some_and(|model| model.capabilities.supports_thinking);
        let native = native_options;
        let simple = native.is_none_or(|options| options.simple);
        let reasoning = if simple {
            (request.thinking.enabled && model_thinking).then_some(request.thinking.level)
        } else {
            native
                .and_then(|options| options.reasoning)
                .filter(|_| model_thinking)
        };
        if let Some(level) = reasoning
            && let Some(fields) = build_additional_model_request_fields(
                model,
                level,
                native,
                simple,
                &request.thinking,
                gov_region,
            )
        {
            body["additionalModelRequestFields"] = fields;
        }

        // requestMetadata rides verbatim (annex row 51): the consumption
        // path forwards pairs without local preflight validation.
        if let Some(options) = native.filter(|_| !simple)
            && (options.has_request_metadata || !options.request_metadata.is_empty())
        {
            body["requestMetadata"] = serde_json::json!(options.request_metadata);
        }

        Ok(ConversePayload {
            has_preferred_strict_tools: has_preferred_strict_tools
                && body.get("toolConfig").is_some(),
            body,
        })
    }

    /// Parse event-stream bytes and emit stream events from fixture data.
    pub fn stream_from_fixture(&self, data: &[u8], cancel: CancellationToken) -> EventStream {
        let mut buffer = data.to_vec();
        let frames = match event_stream::parse_wire_frames(&mut buffer) {
            Ok(frames) => frames,
            Err(_) => {
                return Box::pin(stream::iter(vec![Err(ProviderError::StreamError(
                    ProviderErrorSummary::attested_static(
                        "Bedrock stream contains a malformed complete frame",
                    ),
                ))]));
            }
        };
        let mut mapper = BedrockMapper::new(&self.provider_identity, "");

        let mut stream_events: Vec<Result<AssistantStreamEvent, ProviderError>> = Vec::new();
        for frame in frames {
            if let Some(fault) = frame.fault {
                stream_events.push(Err(mapper.stream_fault(fault)));
                break;
            }
            let frame = frame.event;
            // Payloads decode with replacement semantics (AIR-006): an invalid
            // byte becomes U+FFFD instead of silently dropping the
            // event text.
            let payload = String::from_utf8_lossy(&frame.payload);
            let payload_str = payload.as_ref();
            let parsed = parse_bedrock_event(&frame.event_type, payload_str);
            for event in parsed {
                match event {
                    Ok(bedrock_event) => {
                        stream_events.extend(mapper.process(bedrock_event));
                    }
                    Err(e) => {
                        stream_events.push(Err(mapper.failure(e)));
                    }
                }
            }
        }

        if let Some(pending) = mapper.flush_pending() {
            stream_events.push(pending);
        }

        let _cancel = cancel;
        Box::pin(stream::iter(stream_events))
    }

    /// Get the base URL for Bedrock runtime API.
    fn runtime_url(&self, region: &str) -> String {
        self.base_url
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"))
    }
}

impl BedrockBodyBuilder for BedrockRouteContext {
    fn build_converse_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, crate::provider::ProviderError> {
        BedrockRouteContext::build_converse_body(self, request)
    }
}

impl BedrockBodyBuilder for BedrockWireAdapter {
    fn build_converse_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, crate::provider::ProviderError> {
        BedrockWireAdapter::build_converse_body(self, request)
    }
}

impl Provider for BedrockRouteContext {
    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        _options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        validate_complete_bedrock_record(model)
    }

    fn stream_model_resource_attempt(
        &self,
        model: ModelInfo,
        options: crate::api::contract::SimpleOptions,
        request: Request,
        auth: crate::auth::ResolvedAuth,
        attempt: AttemptContext,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        BedrockWireAdapter::with_options(
            self.clone().with_models(vec![model]),
            BedrockOptions::from_simple(&options),
        )
        .stream_resource_attempt(request, auth, attempt, resources)
    }

    fn id(&self) -> &str {
        "bedrock"
    }

    fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    /// The route's static Smithy retry policy.
    fn acquisition_policy_default(&self) -> crate::retry::AcquisitionPolicy {
        self.retry.acquisition_policy()
    }

    #[cfg(feature = "builtins")]
    fn resolve_acquisition_policy(&self) -> Result<crate::retry::AcquisitionPolicy, ProviderError> {
        let Some(host) = &self.builtin_retry else {
            return Ok(self.acquisition_policy_default());
        };
        Ok(host
            .config_without_profile(self.retry.clone())?
            .acquisition_policy())
    }

    #[cfg(feature = "builtins")]
    fn resolve_acquisition_policy_for_call<'a>(
        &'a self,
        auth: &'a crate::auth::ResolvedAuth,
    ) -> crate::credential::BoxAuthFuture<'a, Result<crate::retry::AcquisitionPolicy, ProviderError>>
    {
        Box::pin(async move {
            let retry = match &self.builtin_retry {
                Some(host) => host.config_for_call(self.retry.clone(), auth).await?,
                None => self.retry.clone(),
            };
            Ok(retry.acquisition_policy())
        })
    }

    fn stream_attempt(
        &self,
        request: Request,
        auth: crate::auth::ResolvedAuth,
        attempt: AttemptContext,
    ) -> EventStream {
        self.stream_prepared_with_options(request, auth, None, Some(attempt))
    }

    fn stream_prepared(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        self.stream_prepared_with_options(request, auth, None, None)
    }
}

impl BedrockRouteContext {
    fn stream_prepared_with_options(
        &self,
        mut request: Request,
        auth: crate::auth::ResolvedAuth,
        native_options: Option<BedrockOptions>,
        attempt: Option<AttemptContext>,
    ) -> EventStream {
        let variant = attempt.map_or(PayloadVariant::Ordinary, |attempt| {
            // The invocation and per-send counter join the signed headers.
            request
                .extra_headers
                .push(("amz-sdk-invocation-id".to_owned(), attempt.invocation_id));
            request.extra_headers.push((
                "amz-sdk-request".to_owned(),
                format!("attempt={}; max={}", attempt.attempt, attempt.max_attempts),
            ));
            attempt.payload_variant
        });
        let rebuilt_strict_variant = variant == PayloadVariant::BedrockStrictDowngrade;
        let projection = /* frozen call */ match crate::provider::request_projection(self, &request, crate::WireApi::BedrockConverseStream) {
            Ok(facts) => facts,
            Err(error) => return Box::pin(futures_util::stream::once(async move { Err(error) })),
        };
        let event_projection = projection.clone();
        crate::stream::project_call(event_projection, || -> EventStream {
            request.callbacks = request.callbacks.ensure_call_scope();
            let callbacks = request.callbacks.clone();
            let cancel = request.cancel.clone();
            let model_id = request
                .model
                .strip_prefix("bedrock:")
                .map(str::to_owned)
                .unwrap_or_else(|| request.model.clone());

            // Validate model family
            if let Err(e) = self.validate_model_id(&model_id) {
                return Box::pin(stream::iter(vec![Err(e)]));
            }

            // Validate image sources -- Bedrock Converse does not support URL-sourced images
            for msg in request.context.messages() {
                if let crate::message::Message::User(user_msg) = msg {
                    for content in &user_msg.content {
                        if let crate::message::InputContent::Image {
                            source: crate::message::ImageSource::Url { .. },
                            ..
                        } = content
                        {
                            return Box::pin(stream::iter(vec![Err(
                                ProviderError::UnsupportedCapability(
                                    ProviderErrorSummary::attested_static(
                                        "URL-sourced images are not supported by Bedrock. Use base64 or bytes.",
                                    ),
                                ),
                            )]));
                        }
                    }
                }
            }

            let placeholder_mode = matches!(
                auth.provenance.source,
                crate::auth::AuthProvenanceSource::AwsSigV4 {
                    source: crate::auth::AwsCredentialSource::ProxyPlaceholder,
                }
            );
            if placeholder_mode {
                let endpoint = self.base_url.as_deref().or(auth.base_url.as_deref());
                if let Some(endpoint) = endpoint
                    && let Err(error) = BedrockRouteContext::validate_placeholder_endpoint(endpoint)
                {
                    return Box::pin(stream::iter(vec![Err(error)]));
                }
            }
            let mut credentials = None;
            let mut bearer_token = None;
            match auth.scheme {
                crate::auth::AuthScheme::AwsSigV4(creds) => credentials = Some(creds),
                crate::auth::AuthScheme::Bearer => bearer_token = Some(auth.secret.clone()),
                _ => {
                    return Box::pin(stream::iter(vec![Err(ProviderError::Config(
                        ProviderErrorSummary::attested_static(
                            "Bedrock requires prepared AWS SigV4 or Bearer authentication",
                        ),
                    ))]));
                }
            }
            // Bearer and SigV4 never attach together: exactly one attachment
            // path runs below.
            debug_assert!(credentials.is_some() != bearer_token.is_some());
            // Body assembly needs the dispatch region (task 20.42): GovCloud
            // regions omit Claude thinking display/binding fields.
            let gov_region = credentials.as_ref().map(|c| c.region.as_str());
            let disable_preferred_strict = rebuilt_strict_variant
                || callbacks.disable_preferred_strict(request.session_id.as_deref());
            let mut payload = match self.build_converse_payload(
                &request,
                gov_region,
                native_options.as_ref(),
                disable_preferred_strict,
            ) {
                Ok(payload) => payload,
                Err(error) => return Box::pin(stream::once(async move { Err(error) })),
            };

            let model_base = self
                .models
                .iter()
                .find(|model| model.id == model_id)
                .and_then(|model| model.base_url.clone());
            // A standard catalog endpoint must not replace the already resolved
            // signing region. Custom/VPC/proxy endpoints remain authoritative.
            let custom_base = model_base.clone().filter(|base| {
                placeholder_mode || !BedrockRouteContext::is_standard_endpoint(base)
            });
            let resolved_custom_base = auth
                .base_url
                .clone()
                .filter(|base| !BedrockRouteContext::is_standard_endpoint(base));
            let base_url = match (&credentials, &bearer_token) {
                (Some(credentials), _) => custom_base
                    .or(resolved_custom_base)
                    .unwrap_or_else(|| self.runtime_url(&credentials.region)),
                (None, Some(_)) => match custom_base
                    .or(resolved_custom_base)
                    .or_else(|| self.base_url.clone())
                    .or_else(|| auth.base_url.clone())
                    .or_else(|| model_base.clone())
                {
                    Some(base_url) => base_url,
                    // Bearer auth carries no SigV4 region, so the endpoint must
                    // come from the provider configuration or the resolver that
                    // selected the token.
                    None => {
                        return Box::pin(stream::iter(vec![Err(ProviderError::Config(
                            ProviderErrorSummary::attested_static(
                                "Bedrock Bearer authentication requires a configured or resolved endpoint",
                            ),
                        ))]));
                    }
                },
                (None, None) => unreachable!("one attachment path is always selected"),
            };
            // Validate the endpoint actually selected from the frozen record and
            // resolved authentication; neither may redirect placeholder signing
            // to a standard AWS endpoint after an earlier host was checked.
            if placeholder_mode
                && let Err(error) = BedrockRouteContext::validate_placeholder_endpoint(&base_url)
            {
                return Box::pin(stream::iter(vec![Err(error)]));
            }
            let timeout = request.timeout;
            let model_headers = self
                .models
                .iter()
                .find(|model| model.id == model_id)
                .map(|model| model.headers.clone())
                .unwrap_or_default();
            let extra_headers = request.extra_headers;

            let http_client = if placeholder_mode {
                match &self.placeholder_client {
                    Some(client) => client.client().clone(),
                    None => {
                        return Box::pin(stream::iter(vec![Err(ProviderError::Config(
                            ProviderErrorSummary::attested_static(
                                "Bedrock proxy-placeholder signing requires its dedicated HTTP/1.1 client",
                            ),
                        ))]));
                    }
                }
            } else {
                #[cfg(feature = "builtins")]
                let client = match &self.builtin_proxy {
                    Some(proxy) => {
                        proxy.model_client(model_base.as_deref().unwrap_or(&base_url), &auth.env)
                    }
                    None => Ok(self.client.client().clone()),
                };
                #[cfg(not(feature = "builtins"))]
                let client = Ok(self.client.client().clone());
                match client {
                    Ok(client) => client,
                    Err(error) => return Box::pin(stream::iter(vec![Err(error)])),
                }
            };

            let snapshot = crate::stream::ProducerSnapshot::with_projection(projection);
            let mut mapper = BedrockMapper::new(&self.provider_identity, &model_id);
            if rebuilt_strict_variant {
                mapper
                    .partial
                    .diagnostics
                    .push(crate::stream::AssistantDiagnostic {
                        kind: "bedrock_strict_tools_fallback".to_owned(),
                        reason: "strict_tool_limits_exceeded".to_owned(),
                        detail: None,
                    });
                snapshot.record(&mapper.partial);
            }
            let producer_snapshot = snapshot.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let producer_cancel = cancel.clone();

            let tx_closed = tx.clone();
            // Explicit frozen telemetry context (task 20.42, 20.54/AIR-055): the
            // producer task runs under the captured parent/Dispatch when
            // provided; omission observes nothing.
            let telemetry = request.telemetry_context.clone();
            let session_id = request.session_id;
            let producer = async move {
                let run = async {
                    let result = async {
                        payload.body = callbacks
                            .apply_payload_async(variant.label(), payload.body)
                            .await?;
                        Self::stream_http(
                            http_client,
                            mapper,
                            credentials,
                            bearer_token,
                            base_url,
                            &model_id,
                            payload,
                            session_id.as_deref(),
                            producer_cancel.clone(),
                            timeout,
                            model_headers,
                            extra_headers,
                            callbacks,
                            producer_snapshot.clone(),
                            &tx,
                        )
                        .await
                    }
                    .await;
                    match result {
                        Ok(()) | Err(ProviderError::Cancelled) => {}
                        Err(error) => {
                            let error = if rebuilt_strict_variant {
                                producer_snapshot.failure(error)
                            } else {
                                error
                            };
                            let _ = send_or_cancel(&producer_cancel, &tx, Err(error)).await;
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

            Box::pin(CancelAwareReceiverStream::with_snapshot(
                rx, cancel, snapshot,
            ))
        })
    }
}

impl Provider for BedrockWireAdapter {
    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        self.provider.validate_simple_options(model, options)
    }

    fn id(&self) -> &str {
        self.provider.id()
    }

    fn models(&self) -> &[ModelInfo] {
        self.provider.models()
    }

    fn acquisition_policy_default(&self) -> crate::retry::AcquisitionPolicy {
        self.provider.acquisition_policy_default()
    }

    fn resolve_acquisition_policy(&self) -> Result<crate::retry::AcquisitionPolicy, ProviderError> {
        self.provider.resolve_acquisition_policy()
    }

    fn resolve_acquisition_policy_for_call<'a>(
        &'a self,
        auth: &'a crate::auth::ResolvedAuth,
    ) -> crate::credential::BoxAuthFuture<'a, Result<crate::retry::AcquisitionPolicy, ProviderError>>
    {
        self.provider.resolve_acquisition_policy_for_call(auth)
    }

    fn stream_attempt(
        &self,
        request: Request,
        auth: crate::auth::ResolvedAuth,
        attempt: AttemptContext,
    ) -> EventStream {
        self.provider.stream_prepared_with_options(
            request,
            auth,
            self.native_options.clone(),
            Some(attempt),
        )
    }

    fn stream_prepared(&self, request: Request, auth: crate::auth::ResolvedAuth) -> EventStream {
        self.stream_simple(request, auth)
    }
}

// ---------------------------------------------------------------------------
// HTTP streaming
// ---------------------------------------------------------------------------

fn is_tls_certificate_error(error: &reqwest::Error) -> bool {
    let error: &(dyn std::error::Error + 'static) = error;
    std::iter::successors(Some(error), |cause| {
        let cause = *cause;
        // tokio-rustls puts the certificate failure inside an I/O error.
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .map(|source| source as &(dyn std::error::Error + 'static))
            .or_else(|| cause.source())
    })
    .any(|cause| {
        matches!(
            cause.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(_))
        )
    })
}

impl BedrockRouteContext {
    #[allow(clippy::too_many_arguments)]
    async fn stream_http(
        client: reqwest::Client,
        mut mapper: BedrockMapper,
        credentials: Option<AwsCredentials>,
        bearer_token: Option<SecretString>,
        base_url: String,
        model_id: &str,
        payload: ConversePayload,
        session_id: Option<&str>,
        cancel: CancellationToken,
        timeout: Option<std::time::Duration>,
        model_headers: Vec<(String, Option<String>)>,
        extra_headers: Vec<(String, String)>,
        callbacks: crate::callbacks::RequestCallbacks,
        snapshot: crate::stream::ProducerSnapshot,
        tx: &tokio::sync::mpsc::Sender<Result<AssistantStreamEvent, ProviderError>>,
    ) -> Result<(), ProviderError> {
        // Header transform (task 20.51) on the per-call set before signing;
        // the output is revalidated so no signing/identity name can enter.
        // Retry-observability headers belong to the attempt, not the frozen
        // functional transform. Preserve the freshly stamped send counter.
        let extra_headers =
            ProviderHeaders::default().merge_model_request(&model_headers, &[], &extra_headers)?;
        let (attempt_headers, transformable): (Vec<_>, Vec<_>) = extra_headers
            .into_iter()
            .partition(|(name, _)| name.to_ascii_lowercase().starts_with("amz-sdk-"));
        let mut extra_headers = callbacks
            .apply_header_transform_async(&transformable)
            .await?;
        extra_headers.extend(attempt_headers);
        let mut url = url::Url::parse(&base_url).map_err(|_| {
            ProviderError::Config(ProviderErrorSummary::attested_static(
                "invalid Bedrock endpoint",
            ))
        })?;
        let path = format!(
            "{}/model/{}/converse-stream",
            url.path().trim_end_matches('/'),
            sigv4::escape_component(model_id),
        );
        url.set_path(&path);
        // ConverseStream owns the operation path and sends no base query.
        url.set_query(None);
        let ConversePayload {
            mut body,
            has_preferred_strict_tools,
        } = payload;
        // Pi's payload hook edits the modeled command input. Preserve its
        // guardrail extension with the Converse serializer's field projection.
        if let Some(command) = body.as_object_mut() {
            match command.get_mut("guardrailConfig") {
                Some(serde_json::Value::Object(fields)) => fields.retain(|name, value| {
                    !value.is_null()
                        && matches!(
                            name.as_str(),
                            "guardrailIdentifier"
                                | "guardrailVersion"
                                | "trace"
                                | "streamProcessingMode"
                        )
                }),
                Some(serde_json::Value::Null) => {
                    command.remove("guardrailConfig");
                }
                _ => {}
            }
        }
        let payload = serde_json::to_vec(&body).unwrap_or_default();
        let host = url[url::Position::BeforeHost..url::Position::AfterPort].to_owned();

        // The producer observes cancellation and receiver closure throughout
        // this wait. Timestamp and sign only when the command can send.
        loop {
            let delay = callbacks.bedrock_send_token_delay();
            if delay.is_zero() {
                break;
            }
            tokio::time::sleep(delay).await;
        }

        // Generate time strings
        let now = std::time::SystemTime::now();
        let duration = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = duration.as_secs();
        let date_time = chrono_format(secs);
        let date_stamp = date_string(secs);

        if let Some((name, _)) = extra_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-amz-security-token"))
        {
            return Err(ProviderError::RequestFailed(
                ProviderErrorSummary::sanitized(format!(
                    "request header '{name}' is reserved for Bedrock SigV4 authentication"
                )),
            ));
        }

        let headers = match (&credentials, &bearer_token) {
            (Some(credentials), _) => {
                // SigV4 attachment: headers are frozen before signing and
                // every actual send re-signs only the timestamp with the same
                // credentials.
                let mut route_headers = vec![
                    ("host".to_owned(), host),
                    ("content-type".to_owned(), "application/json".to_owned()),
                    ("x-amz-date".to_owned(), date_time.clone()),
                    (
                        "x-amz-content-sha256".to_owned(),
                        sigv4::sha256_hex(&payload),
                    ),
                ];
                if let Some(token) = &credentials.session_token {
                    route_headers.push((
                        "x-amz-security-token".to_owned(),
                        token.expose_secret().to_owned(),
                    ));
                }
                let mut headers =
                    ProviderHeaders::default().merge_request(&route_headers, &extra_headers)?;
                let signing_headers: Vec<_> = headers
                    .iter()
                    .filter(|(name, _)| !name.eq_ignore_ascii_case("x-amz-security-token"))
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect();
                // Smithy normalizes path segments and URI-escapes the already
                // escaped request path when constructing the signature.
                let canonical_path = format!(
                    "/{}",
                    url.path()
                        .split('/')
                        .filter(|part| !part.is_empty())
                        .map(sigv4::escape_component)
                        .collect::<Vec<_>>()
                        .join("/")
                );
                let signed = sign_request(
                    "POST",
                    &canonical_path,
                    "",
                    &signing_headers,
                    &payload,
                    credentials,
                    "bedrock",
                    &date_stamp,
                    &date_time,
                );
                headers.push((
                    "authorization".to_owned(),
                    signed.authorization.expose_secret().to_owned(),
                ));
                headers
            }
            (None, Some(token)) => {
                // Bearer attachment (Bedrock API key): Authorization: Bearer
                // only. No SigV4 header is attached, so the two schemes are
                // mutually exclusive at the wire.
                let route_headers = vec![
                    ("host".to_owned(), host),
                    ("content-type".to_owned(), "application/json".to_owned()),
                ];
                let mut headers =
                    ProviderHeaders::default().merge_request(&route_headers, &extra_headers)?;
                headers.push((
                    "authorization".to_owned(),
                    format!("Bearer {}", token.expose_secret()),
                ));
                headers
            }
            (None, None) => unreachable!("one attachment path is always selected"),
        };
        let mut req = client.post(url);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        if let Some(timeout) = timeout {
            req = req.timeout(timeout);
        }
        let req = req.body(payload);

        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            response = req.send() => response,
        }
        .map_err(|error| {
            if error.is_timeout() {
                ProviderError::Timeout
            } else if is_tls_certificate_error(&error) {
                mapper
                    .failure(ProviderError::Network(
                        ProviderErrorSummary::attested_static(
                            "Bedrock TLS certificate verification failed",
                        ),
                    ))
                    .with_http_retry(crate::retry::HttpRetryAdvice::NO_RETRY)
            } else {
                ProviderError::Network(ProviderErrorSummary::sanitized(format!(
                    "Bedrock request failed: {error}"
                )))
            }
        })?;

        let status = response.status();
        mapper.response_request_id = response_request_id(response.headers());
        if !status.is_success() {
            // Smithy exposes the rejected response before its deserializer
            // reads the body or the retry strategy handles the fault.
            crate::http::notify_response(&callbacks, status, response.headers())
                .await
                .map_err(|error| mapper.http_failure(error))?;
            let error = classify_converse_response_error(
                response,
                has_preferred_strict_tools,
                session_id,
                &cancel,
                timeout,
            )
            .await;
            return Err(mapper.http_failure(error));
        }
        snapshot.received_response();
        mapper.set_snapshot(snapshot);
        crate::http::notify_response(&callbacks, status, response.headers())
            .await
            .map_err(|error| mapper.failure(error))?;
        let mut byte_stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let result: Result<(), ProviderError> = async {
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(mapper.failure(ProviderError::Cancelled)),
                    chunk = byte_stream.next() => match chunk {
                        Some(c) => c,
                        None => break,
                    },
                };

                let chunk = chunk.map_err(|error: reqwest::Error| {
                    if error.is_timeout() {
                        ProviderError::Timeout
                    } else {
                        ProviderError::StreamError(ProviderErrorSummary::sanitized(
                            error.to_string(),
                        ))
                    }
                })?;
                buffer.extend_from_slice(&chunk);

                let frames = match event_stream::parse_wire_frames(&mut buffer) {
                    Ok(frames) => frames,
                    Err(_) => {
                        let _ = send_or_cancel(
                            &cancel,
                            tx,
                            Err(mapper.failure(ProviderError::StreamError(
                                ProviderErrorSummary::attested_static(
                                    "Bedrock stream contains a malformed complete frame",
                                ),
                            ))),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                for frame in frames {
                    if let Some(fault) = frame.fault {
                        return Err(mapper.stream_fault(fault));
                    }
                    let frame = frame.event;
                    // Payloads decode with replacement semantics (AIR-006): an invalid
                    // byte becomes U+FFFD instead of silently dropping the
                    // event text.
                    let payload = String::from_utf8_lossy(&frame.payload);
                    let payload_str = payload.as_ref();
                    // Raw observer (task 20.51): the parsed smithy frame as
                    // `{type, ...payload}` before normalization; failure
                    // preserves the partial.
                    let mut raw = serde_json::json!({"type": frame.event_type});
                    if let Ok(object) = serde_json::from_str::<
                        serde_json::Map<String, serde_json::Value>,
                    >(payload_str)
                    {
                        for (key, value) in object {
                            raw[key] = value;
                        }
                    }
                    if (!mapper.saw_done || mapper.pending_stop.is_some())
                        && let Err(error) = callbacks.notify_raw_async(&raw).await
                    {
                        return Err(mapper.failure(error));
                    }
                    for event in parse_bedrock_event(&frame.event_type, payload_str) {
                        match event {
                            Ok(bedrock_event) => {
                                for item in mapper.process(bedrock_event) {
                                    if !send_or_cancel(&cancel, tx, item).await? {
                                        return Ok(());
                                    }
                                }
                            }
                            Err(e) => {
                                if !send_or_cancel(&cancel, tx, Err(mapper.failure(e))).await? {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }

            if !buffer.is_empty() {
                let _ = send_or_cancel(
                    &cancel,
                    tx,
                    Err(mapper.failure(ProviderError::StreamError(
                        ProviderErrorSummary::attested_static(
                            "Bedrock stream ended with an incomplete frame",
                        ),
                    ))),
                )
                .await?;
                return Ok(());
            }

            if let Some(pending) = mapper.flush_pending() {
                let _ = send_or_cancel(&cancel, tx, pending).await?;
            }

            if !mapper.saw_done {
                let _ = send_or_cancel(
                    &cancel,
                    tx,
                    Err(mapper.failure(ProviderError::StreamError(
                        ProviderErrorSummary::attested_static(
                            "Bedrock stream ended without terminal event",
                        ),
                    ))),
                )
                .await?;
            }

            Ok(())
        }
        .await;
        result.map_err(|cause| mapper.failure(cause))
    }
}

// ---------------------------------------------------------------------------
// Time formatting helpers
// ---------------------------------------------------------------------------

fn chrono_format(secs: u64) -> String {
    let days = secs / 86400;
    let time_of_day = secs % 86400;
    let hours = time_of_day / 3600;
    let minutes = (time_of_day % 3600) / 60;
    let seconds = time_of_day % 60;

    // Calculate date from days since epoch
    let (year, month, day) = days_to_date(days);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        year, month, day, hours, minutes, seconds
    )
}

fn date_string(secs: u64) -> String {
    let cf = chrono_format(secs);
    cf[..8].to_string()
}

fn days_to_date(days: u64) -> (u64, u64, u64) {
    // Simplified date calculation from days since 1970-01-01
    let mut y = 1970;
    let mut remaining = days;

    loop {
        let days_in_year = if is_leap(y) { 366 } else { 365 };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        y += 1;
    }

    let leap = is_leap(y);
    let month_days: [u64; 12] = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };

    let mut m = 0;
    for (i, &md) in month_days.iter().enumerate() {
        if remaining < md {
            m = i;
            break;
        }
        remaining -= md;
    }

    (y, (m + 1) as u64, remaining + 1)
}

fn is_leap(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

// ---------------------------------------------------------------------------
// Bedrock event parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum BedrockEvent {
    MessageStart,
    ContentBlockStart {
        index: usize,
        block_type: BedrockBlockType,
    },
    ContentBlockDelta {
        index: usize,
        delta: BedrockDelta,
    },
    ContentBlockStop {
        index: Option<usize>,
    },
    MessageStop {
        stop_reason: String,
    },
    Metadata {
        usage: BedrockUsage,
    },
    Exception,
}

#[derive(Debug, Clone)]
enum BedrockBlockType {
    Text,
    ToolUse {
        tool_use_id: String,
        name: String,
    },
    /// `contentBlockStart.start.reasoningContent` (task 20.42): streaming
    /// thinking blocks with signature/redacted payload handling.
    Reasoning,
}

#[derive(Debug, Clone)]
enum BedrockDelta {
    Text {
        text: String,
    },
    ToolUse {
        input: String,
    },
    /// `delta.reasoningContent` (task 20.42): text, signature or opaque
    /// redacted bytes arrive as separate deltas; signatures follow text.
    Reasoning {
        text: Option<String>,
        signature: Option<String>,
        redacted_content: Option<String>,
    },
}

#[derive(Debug, Clone, Default)]
struct BedrockUsage {
    input_tokens: u32,
    output_tokens: u32,
    cache_read_tokens: u32,
    cache_write_tokens: u32,
    /// Subset of `cache_write_tokens` on one-hour TTL cache details
    /// (task 20.42, pi `cacheDetails` reduce).
    cache_write_1h_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl BedrockUsage {
    fn into_usage(self) -> Usage {
        Usage::reported(
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.cache_write_1h_tokens,
            None,
        )
        .with_total_tokens(self.total_tokens)
    }
}

fn parse_bedrock_event(
    event_type: &str,
    payload: &str,
) -> Vec<Result<BedrockEvent, ProviderError>> {
    match event_type {
        "messageStart" => {
            let parsed: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
            if parsed["role"] == "user" {
                return vec![Err(ProviderError::StreamError(
                    ProviderErrorSummary::attested_static(
                        "Bedrock sent a user message start in an assistant response",
                    ),
                ))];
            }
            vec![Ok(BedrockEvent::MessageStart)]
        }
        "contentBlockStart" => {
            let parsed: serde_json::Value = match serde_json::from_str(payload) {
                Ok(v) => v,
                Err(e) => {
                    return vec![Err(ProviderError::StreamError(
                        ProviderErrorSummary::sanitized(format!("invalid contentBlockStart: {e}")),
                    ))];
                }
            };
            let index = parsed
                .get("contentBlockIndex")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let start = parsed
                .get("start")
                .cloned()
                .unwrap_or(serde_json::json!({}));

            let block_type = if start.get("toolUse").is_some() {
                let tu = &start["toolUse"];
                BedrockBlockType::ToolUse {
                    tool_use_id: tu
                        .get("toolUseId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: tu
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                }
            } else if start.get("reasoningContent").is_some() {
                BedrockBlockType::Reasoning
            } else {
                BedrockBlockType::Text
            };
            vec![Ok(BedrockEvent::ContentBlockStart { index, block_type })]
        }
        "contentBlockDelta" => {
            let parsed: serde_json::Value = match serde_json::from_str(payload) {
                Ok(v) => v,
                Err(e) => {
                    return vec![Err(ProviderError::StreamError(
                        ProviderErrorSummary::sanitized(format!("invalid contentBlockDelta: {e}")),
                    ))];
                }
            };
            let index = parsed
                .get("contentBlockIndex")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let delta = parsed
                .get("delta")
                .cloned()
                .unwrap_or(serde_json::json!({}));

            let bedrock_delta = if delta.get("text").is_some() {
                BedrockDelta::Text {
                    text: delta["text"].as_str().unwrap_or("").to_string(),
                }
            } else if delta.get("toolUse").is_some() {
                BedrockDelta::ToolUse {
                    input: delta["toolUse"]
                        .get("input")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                }
            } else if delta.get("reasoningContent").is_some() {
                let reasoning = &delta["reasoningContent"];
                BedrockDelta::Reasoning {
                    text: reasoning
                        .get("text")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    signature: reasoning
                        .get("signature")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    redacted_content: reasoning
                        .get("redactedContent")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                }
            } else {
                return Vec::new();
            };
            vec![Ok(BedrockEvent::ContentBlockDelta {
                index,
                delta: bedrock_delta,
            })]
        }
        "contentBlockStop" => {
            let index = serde_json::from_str::<serde_json::Value>(payload)
                .ok()
                .and_then(|value| value["contentBlockIndex"].as_u64())
                .and_then(|value| usize::try_from(value).ok());
            vec![Ok(BedrockEvent::ContentBlockStop { index })]
        }
        "messageStop" => {
            let parsed: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
            let stop_reason = parsed
                .get("stopReason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            vec![Ok(BedrockEvent::MessageStop { stop_reason })]
        }
        "metadata" => {
            let parsed: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
            let Some(usage) = parsed.get("usage").filter(|usage| usage.is_object()) else {
                return Vec::new();
            };
            // One-hour cache details sum into the 1h subset of
            // cacheCreationInputTokens (task 20.42).
            let cache_write_1h = usage
                .get("cacheDetails")
                .and_then(|v| v.as_array())
                .map(|details| {
                    details
                        .iter()
                        .filter(|detail| detail.get("ttl").and_then(|v| v.as_str()) == Some("1h"))
                        .map(|detail| {
                            detail
                                .get("inputTokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                        })
                        .sum::<u64>()
                })
                .filter(|total| *total > 0);
            vec![Ok(BedrockEvent::Metadata {
                usage: BedrockUsage {
                    input_tokens: usage
                        .get("inputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    output_tokens: usage
                        .get("outputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    cache_read_tokens: usage
                        .get("cacheReadInputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    // pi reads `cacheWriteInputTokens`; the
                    // `cacheCreationInputTokens` name stays accepted as the
                    // established opi fixture key (phase 12.6).
                    cache_write_tokens: usage
                        .get("cacheWriteInputTokens")
                        .or_else(|| usage.get("cacheCreationInputTokens"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    cache_write_1h_tokens: cache_write_1h,
                    total_tokens: usage.get("totalTokens").and_then(|value| value.as_u64()),
                },
            })]
        }
        "exception" => vec![Ok(BedrockEvent::Exception)],
        _ => Vec::new(),
    }
}

/// Map a known Converse stop reason; unmapped reasons (including the empty
/// reason) return `None` and fail typed carrying the raw value (task 20.42,
/// pi `mapStopReason` default arm plus the no-stop-reason throw).
fn map_bedrock_stop_reason(raw: &str) -> Option<StopReason> {
    match raw {
        "end_turn" | "stop_sequence" => Some(StopReason::Stop),
        "max_tokens" | "model_context_window_exceeded" => Some(StopReason::Length),
        "tool_use" => Some(StopReason::ToolUse),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// BedrockMapper: BedrockEvent ->AssistantStreamEvent
// ---------------------------------------------------------------------------

struct BedrockMapper {
    snapshot: crate::stream::ProducerSnapshot,
    partial: AssistantMessage,
    response_request_id: Option<String>,
    blocks: Vec<BlockState>,
    open_indices: std::collections::HashMap<usize, usize>,
    saw_done: bool,
    /// A modeled messageStop still has a metadata tail before EOF.
    pending_stop: Option<Result<StopReason, ProviderError>>,
}

enum BlockState {
    Text {
        text: String,
    },
    ToolUse(crate::streaming_json::text::DraftText),
    Reasoning {
        thinking: String,
        signature: String,
        /// Decoded redacted chunks; a non-empty buffer turns the block into
        /// [`AssistantContent::RedactedThinking`] at stop.
        redacted: Vec<u8>,
        redacted_started: bool,
    },
}

impl BedrockMapper {
    pub(crate) fn set_snapshot(&mut self, snapshot: crate::stream::ProducerSnapshot) {
        self.snapshot = snapshot;
        self.snapshot.record(&self.partial);
    }

    fn process(&mut self, event: BedrockEvent) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        let events = self.process_inner(event);
        self.snapshot.record(&self.partial);
        events
    }

    pub(crate) fn failure(&self, cause: ProviderError) -> ProviderError {
        let failure = self
            .snapshot
            .failure(cause.with_partial(self.partial.clone()));
        if matches!(&failure, ProviderError::StreamFailure(envelope)
            if matches!(envelope.cause(), ProviderError::Cancelled))
        {
            return failure;
        }
        // Run the redactor only when a failure will expose the identifier.
        let Some(request_id) = self
            .response_request_id
            .as_ref()
            .filter(|value| crate::errors::safe_excerpt(value) == **value)
        else {
            return failure;
        };
        failure.map_partial(|message| {
            if !message.diagnostics.iter().any(|entry| {
                entry.kind == "bedrock_response_failure" && entry.reason == "request_id"
            }) {
                message
                    .diagnostics
                    .push(crate::stream::AssistantDiagnostic {
                        kind: "bedrock_response_failure".into(),
                        reason: "request_id".into(),
                        detail: Some(request_id.clone()),
                    });
            }
        })
    }

    fn http_failure(&self, error: ProviderError) -> ProviderError {
        if self.response_request_id.is_some() {
            self.failure(error)
        } else {
            error
        }
    }

    fn new(provider: &str, model: &str) -> Self {
        Self {
            snapshot: crate::stream::ProducerSnapshot::default(),
            partial: empty_assistant_message(provider, model),
            response_request_id: None,
            blocks: Vec::new(),
            open_indices: std::collections::HashMap::new(),
            saw_done: false,
            pending_stop: None,
        }
    }

    /// Materialize the terminal with the final usage and raw stop reason.
    fn flush_pending(&mut self) -> Option<Result<AssistantStreamEvent, ProviderError>> {
        self.pending_stop.take().map(|stop| match stop {
            Ok(reason) => Ok(AssistantStreamEvent::Done {
                reason,
                message: self.partial.clone(),
            }),
            Err(cause) => Err(self.failure(cause)),
        })
    }

    fn stream_fault(&mut self, fault: event_stream::StreamFault) -> ProviderError {
        self.saw_done = true;
        self.pending_stop = None;
        self.partial
            .diagnostics
            .push(crate::stream::AssistantDiagnostic {
                kind: "bedrock_stream_error".into(),
                reason: fault.reason.into(),
                detail: Some(fault.detail.into()),
            });
        self.failure(ProviderError::StreamError(
            ProviderErrorSummary::attested_static(fault.detail),
        ))
    }

    fn process_inner(
        &mut self,
        event: BedrockEvent,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        // Allow Metadata through even after saw_done
        if self.saw_done && !matches!(event, BedrockEvent::Metadata { .. }) {
            return Vec::new();
        }

        match event {
            BedrockEvent::MessageStart => vec![Ok(AssistantStreamEvent::Start {
                partial: self.partial.clone(),
            })],
            BedrockEvent::ContentBlockStart { index, block_type } => {
                let content_index = self.blocks.len();
                if self.open_indices.contains_key(&index) {
                    return Vec::new();
                }
                self.open_indices.insert(index, content_index);
                match block_type {
                    BedrockBlockType::Text => {
                        self.blocks.push(BlockState::Text {
                            text: String::new(),
                        });
                        self.partial.content.push(AssistantContent::Text {
                            text: String::new(),
                            signature: None,
                        });
                        vec![Ok(AssistantStreamEvent::TextStart {
                            content_index,
                            partial: self.partial.clone(),
                        })]
                    }
                    BedrockBlockType::ToolUse { tool_use_id, name } => {
                        self.blocks.push(BlockState::ToolUse(Default::default()));
                        self.partial.content.push(AssistantContent::ToolCall {
                            tool_call: ToolCall {
                                id: tool_use_id,
                                name,
                                arguments: String::new(),
                                namespace: None,
                                arguments_error: None,
                                signature: None,
                            },
                        });
                        vec![Ok(AssistantStreamEvent::ToolCallStart {
                            content_index,
                            partial: self.partial.clone(),
                        })]
                    }
                    BedrockBlockType::Reasoning => {
                        self.blocks.push(BlockState::Reasoning {
                            thinking: String::new(),
                            signature: String::new(),
                            redacted: Vec::new(),
                            redacted_started: false,
                        });
                        self.partial.content.push(AssistantContent::Thinking {
                            thinking: String::new(),
                            signature: None,
                        });
                        vec![Ok(AssistantStreamEvent::ThinkingStart {
                            content_index,
                            partial: self.partial.clone(),
                        })]
                    }
                }
            }
            BedrockEvent::ContentBlockDelta { index, delta } => {
                // Converse normally introduces text or reasoning with its
                // first delta. The separate start frame primarily carries
                // metadata for tools.
                let mut events = Vec::new();
                if !self.open_indices.contains_key(&index) {
                    let block_type = match &delta {
                        BedrockDelta::Text { .. } => BedrockBlockType::Text,
                        BedrockDelta::Reasoning { .. } => BedrockBlockType::Reasoning,
                        BedrockDelta::ToolUse { .. } => return events,
                    };
                    events =
                        self.process_inner(BedrockEvent::ContentBlockStart { index, block_type });
                }
                let content_index = self.open_indices[&index];
                events.extend(match delta {
                    BedrockDelta::Text { text } => {
                        if let Some(BlockState::Text { text: acc }) =
                            self.blocks.get_mut(content_index)
                        {
                            acc.push_str(&text);
                        }
                        if let Some(AssistantContent::Text { text: acc, .. }) =
                            self.partial.content.get_mut(content_index)
                        {
                            acc.push_str(&text);
                        }
                        vec![Ok(AssistantStreamEvent::TextDelta {
                            content_index,
                            delta: text,
                            partial: self.partial.clone(),
                        })]
                    }
                    BedrockDelta::ToolUse { input } => {
                        if let Some(AssistantContent::ToolCall { tool_call }) =
                            self.partial.content.get_mut(content_index)
                        {
                            tool_call.arguments.push_str(&input);
                        }
                        vec![Ok(AssistantStreamEvent::ToolCallDelta {
                            content_index,
                            partial: match self.blocks.get_mut(content_index) {
                                Some(BlockState::ToolUse(draft)) => {
                                    crate::stream::ToolCallDeltaPartial::from_append(
                                        &mut self.partial,
                                        content_index,
                                        draft,
                                        &input,
                                    )
                                }
                                _ => self.partial.clone().into(),
                            },
                            delta: input,
                        })]
                    }
                    BedrockDelta::Reasoning {
                        text,
                        signature,
                        redacted_content,
                    } => {
                        let mut events = Vec::new();
                        if let Some(BlockState::Reasoning {
                            thinking,
                            signature: signature_acc,
                            redacted,
                            redacted_started,
                        }) = self.blocks.get_mut(content_index)
                        {
                            if let Some(text) = text.filter(|text| !text.is_empty()) {
                                thinking.push_str(&text);
                                if let Some(AssistantContent::Thinking { thinking: acc, .. }) =
                                    self.partial.content.get_mut(content_index)
                                {
                                    acc.push_str(&text);
                                }
                                events.push(Ok(AssistantStreamEvent::ThinkingDelta {
                                    content_index,
                                    delta: text,
                                    partial: self.partial.clone(),
                                }));
                            }
                            // Signatures never mix with redacted payloads: an
                            // empty buffer guards the signature accumulator.
                            if let Some(signature) =
                                signature.filter(|signature| !signature.is_empty())
                                && redacted.is_empty()
                            {
                                signature_acc.push_str(&signature);
                            }
                            if let Some(payload) =
                                redacted_content.filter(|payload| !payload.is_empty())
                            {
                                use base64::Engine as _;
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD
                                    .decode(payload.as_bytes())
                                {
                                    redacted.extend_from_slice(&bytes);
                                }
                                if !*redacted_started {
                                    *redacted_started = true;
                                    // Placeholder mirrors the Anthropic path's
                                    // redacted display text.
                                    thinking.push_str("[Reasoning redacted]");
                                    if let Some(AssistantContent::Thinking {
                                        thinking: acc, ..
                                    }) = self.partial.content.get_mut(content_index)
                                    {
                                        acc.push_str("[Reasoning redacted]");
                                    }
                                    events.push(Ok(AssistantStreamEvent::ThinkingDelta {
                                        content_index,
                                        delta: "[Reasoning redacted]".to_owned(),
                                        partial: self.partial.clone(),
                                    }));
                                }
                            }
                        }
                        events
                    }
                });
                events
            }
            BedrockEvent::ContentBlockStop { index } => {
                let content_index = if let Some(index) = index {
                    let Some(content_index) = self.open_indices.remove(&index) else {
                        return Vec::new();
                    };
                    content_index
                } else {
                    // Older synthetic fixtures omit an index.
                    let content_index = self.blocks.len().saturating_sub(1);
                    self.open_indices
                        .retain(|_, position| *position != content_index);
                    content_index
                };
                match self.blocks.get_mut(content_index) {
                    Some(BlockState::Text { text }) => {
                        vec![Ok(AssistantStreamEvent::TextEnd {
                            content_index,
                            content: text.clone(),
                            partial: self.partial.clone(),
                        })]
                    }
                    Some(BlockState::ToolUse(draft)) => {
                        *draft = Default::default();
                        let Some(AssistantContent::ToolCall { tool_call }) =
                            self.partial.content.get_mut(content_index)
                        else {
                            return Vec::new();
                        };
                        // Final textual arguments are parsed once at block
                        // end (AIR-048).
                        let (arguments, arguments_error) = ToolCall::finalize_text_arguments(
                            std::mem::take(&mut tool_call.arguments),
                        );
                        tool_call.arguments = arguments;
                        tool_call.arguments_error = arguments_error;
                        vec![Ok(AssistantStreamEvent::ToolCallEnd {
                            content_index,
                            tool_call: tool_call.clone(),
                            partial: self.partial.clone(),
                        })]
                    }
                    Some(BlockState::Reasoning {
                        thinking,
                        signature,
                        redacted,
                        redacted_started: _,
                    }) => {
                        // A buffered encrypted payload becomes an opaque
                        // redacted block; readable thinking keeps its
                        // accumulated signature.
                        if !redacted.is_empty() {
                            use base64::Engine as _;
                            if let Some(slot) = self.partial.content.get_mut(content_index) {
                                *slot = AssistantContent::RedactedThinking {
                                    data: base64::engine::general_purpose::STANDARD
                                        .encode(redacted.as_slice()),
                                };
                            }
                        } else if let Some(AssistantContent::Thinking {
                            signature: signature_slot,
                            ..
                        }) = self.partial.content.get_mut(content_index)
                            && !signature.is_empty()
                        {
                            *signature_slot = Some(signature.clone());
                        }
                        vec![Ok(AssistantStreamEvent::ThinkingEnd {
                            content_index,
                            content: thinking.clone(),
                            partial: self.partial.clone(),
                        })]
                    }
                    None => Vec::new(),
                }
            }
            BedrockEvent::MessageStop { stop_reason } => {
                self.partial.raw_stop_reason = Some(stop_reason.clone());
                self.saw_done = true;
                self.pending_stop = Some(match map_bedrock_stop_reason(&stop_reason) {
                    Some(reason) => {
                        self.partial.stop_reason = reason;
                        if matches!(reason, StopReason::Stop | StopReason::ToolUse)
                            && self.open_indices.values().any(|index| {
                                matches!(self.blocks.get(*index), Some(BlockState::ToolUse(_)))
                            })
                        {
                            return vec![Err(self.failure(ProviderError::StreamError(
                                ProviderErrorSummary::attested_static(
                                    "Bedrock completed with an unfinished tool block",
                                ),
                            )))];
                        }
                        Ok(reason)
                    }
                    // Unmapped stop reasons fail typed carrying the raw
                    // value; an empty reason means the stream settled
                    // without one (task 20.42, pi mapStopReason default
                    // arm and the no-stop-reason throw).
                    None => {
                        self.partial.stop_reason = StopReason::Error;
                        let detail = if stop_reason.is_empty() {
                            "Bedrock stream ended without a stop reason".to_owned()
                        } else {
                            format!("Provider stopped with: {stop_reason}")
                        };
                        Err(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                            detail,
                        )))
                    }
                });
                Vec::new()
            }
            BedrockEvent::Metadata { usage } => {
                self.partial.usage = usage.into_usage();
                // Keep the terminal pending until the source reaches EOF.
                // Later metadata or an observer failure can still change it.
                Vec::new()
            }
            BedrockEvent::Exception => {
                // Preserve state that did not produce a public event (usage,
                // opaque content or signatures), alongside the typed cause.
                self.saw_done = true;
                vec![Err(self.failure(ProviderError::StreamError(
                    ProviderErrorSummary::attested_static("Bedrock returned a streaming error"),
                )))]
            }
        }
    }
}

fn empty_assistant_message(provider: &str, model: &str) -> AssistantMessage {
    AssistantMessage {
        projection: None,
        content: Vec::new(),
        api: crate::ApiKind::Anthropic, // Bedrock uses Anthropic-style content
        provider: provider.into(),
        model: model.to_owned(),
        response_model: None,
        wire: Some(crate::model_info::WireApi::BedrockConverseStream),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Pending,
        error_message: None,
        timestamp_ms: crate::time::now_ms(),
        diagnostics: Vec::new(),
        duration_ms: None,
        raw_stop_reason: None,
        provider_thinking_level: None,
        deferred: None,
    }
}

// ---------------------------------------------------------------------------
// Converse API message serialization
// ---------------------------------------------------------------------------

/// Pi `<empty>`: Bedrock rejects empty content arrays and blank text blocks
/// (task 20.42, pi `EMPTY_TEXT_PLACEHOLDER`).
const EMPTY_TEXT_PLACEHOLDER: &str = "<empty>";
/// Placeholder replacing an image run inside an error tool result whose
/// images move after the turn's results (pi `ERROR_TOOL_IMAGE_PLACEHOLDER`).
const ERROR_TOOL_IMAGE_PLACEHOLDER: &str = "(image attached after the tool results)";

/// Claude models on Bedrock (pi `isAnthropicClaudeModel`): the model id
/// carries the anthropic prefix, or the user-controlled name references
/// Claude (application inference profiles).
fn is_anthropic_claude_model(id: &str, name: &str) -> bool {
    id.to_lowercase().contains("anthropic.claude")
        || id.to_lowercase().contains("anthropic/claude")
        || name.to_lowercase().contains("claude")
}

/// Models accepting a native `xhigh` effort (pi `supportsNativeXhighEffort`).
fn supports_native_xhigh_effort(id: &str, name: &str) -> bool {
    model_candidates(id, name).iter().any(|s| {
        s.contains("opus-4-7")
            || s.contains("opus-4-8")
            || s.contains("opus-5")
            || s.contains("sonnet-5")
            || s.contains("haiku-5")
            || s.contains("fable-5")
    })
}

/// Models accepting `thinking.block_binding` (pi `supportsThinkingBlockBinding`):
/// Opus 4.6 and Sonnet 4.6 reject the field.
fn supports_thinking_block_binding(id: &str, name: &str) -> bool {
    supports_native_xhigh_effort(id, name)
}

/// Claude models with explicit cache points (pi `supportsPromptCaching`):
/// Claude 3.5 Haiku, 3.7 Sonnet, 4.x and 5 families.
fn supports_prompt_caching(id: &str, name: &str) -> bool {
    let candidates = model_candidates(id, name);
    if !candidates.iter().any(|s| s.contains("claude")) {
        return false;
    }
    candidates.iter().any(|s| {
        s.contains("fable-5")
            || s.contains("opus-5")
            || s.contains("sonnet-5")
            || s.contains("haiku-5")
            || s.contains("-4-")
            || s.contains("claude-3-7-sonnet")
            || s.contains("claude-3-5-haiku")
    })
}

/// One cache point block (pi `CachePointType.DEFAULT`, `CacheTTL.ONE_HOUR`).
fn cache_point_block(retention: crate::provider::CacheRetention) -> serde_json::Value {
    match retention {
        crate::provider::CacheRetention::Long => serde_json::json!({
            "cachePoint": {"type": "default", "ttl": "1h"}
        }),
        _ => serde_json::json!({"cachePoint": {"type": "default"}}),
    }
}

/// Pi default thinking budgets for budget-based Claude models
/// (`DEFAULT_THINKING_BUDGETS` plus the xhigh/max clamp to high).
fn bedrock_default_budget(level: crate::model_info::ThinkingLevel) -> u64 {
    use crate::model_info::ThinkingLevel;
    match level {
        ThinkingLevel::Minimal => 1_024,
        ThinkingLevel::Low => 2_048,
        ThinkingLevel::Medium => 8_192,
        ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => 16_384,
        ThinkingLevel::None => 1_024,
    }
}

/// Effort mapping (pi `mapThinkingLevelToEffort`): native xhigh passes
/// through on capable models, the thinking map resolves the level, then the
/// fixed minimal/low -> low, medium -> medium, else high.
fn map_thinking_level_to_effort(
    model: Option<&ModelInfo>,
    level: crate::model_info::ThinkingLevel,
    id: &str,
    name: &str,
) -> String {
    use crate::model_info::{ThinkingLevel, ThinkingLevelMapping};
    if level == ThinkingLevel::XHigh && supports_native_xhigh_effort(id, name) {
        return "xhigh".to_owned();
    }
    // The fixed table applies to synthetic defaults. A catalog value can
    // explicitly map a level to its own wire name, such as Max to "max".
    if let Some(ThinkingLevelMapping::Mapped(mapped)) =
        model.map(|model| model.thinking_level_map.mapping(level))
    {
        return mapped.clone();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium => "medium".to_owned(),
        _ => "high".to_owned(),
    }
}

/// `additionalModelRequestFields` assembly (pi
/// `buildAdditionalModelRequestFields`, task 20.42). Claude models carry the
/// adaptive or numeric thinking shapes; gpt-oss/gpt- models their effort
/// fields; everything else gets none.
fn build_additional_model_request_fields(
    model: Option<&ModelInfo>,
    level: crate::model_info::ThinkingLevel,
    native: Option<&BedrockOptions>,
    simple: bool,
    request_thinking: &crate::provider::ThinkingConfig,
    gov_region: Option<&str>,
) -> Option<serde_json::Value> {
    use crate::model_info::ThinkingLevel;
    let id = model.map(|model| model.id.as_str()).unwrap_or_default();
    let name = model
        .map(|model| model.display_name.as_str())
        .unwrap_or_default();
    if is_anthropic_claude_model(id, name) {
        // GovCloud Bedrock rejects the Claude thinking.display field and the
        // binding controls beta until its Converse schema catches up.
        let is_gov = gov_region.is_some_and(|region| region.starts_with("us-gov-"))
            || id.to_lowercase().starts_with("us-gov.")
            || id.to_lowercase().starts_with("arn:aws-us-gov:");
        let display = (!is_gov).then(|| {
            native
                .and_then(|options| options.thinking_display)
                .unwrap_or(BedrockThinkingDisplay::Summarized)
        });
        let use_block_binding = !is_gov && supports_thinking_block_binding(id, name);
        if supports_adaptive_thinking(id, name) {
            let mut thinking = serde_json::json!({"type": "adaptive"});
            if let Some(display) = display {
                thinking["display"] = serde_json::json!(display.wire_str());
            }
            if use_block_binding {
                thinking["block_binding"] =
                    serde_json::json!({"prefix_mismatch_behavior": "drop_block"});
            }
            let mut fields = serde_json::json!({
                "thinking": thinking,
                "output_config": {"effort": map_thinking_level_to_effort(model, level, id, name)},
            });
            if use_block_binding {
                fields["anthropic_beta"] =
                    serde_json::json!(["thinking-binding-controls-2026-08-01"]);
            }
            return Some(fields);
        }
        // Budget-based Claude: custom budgets cover token-based levels
        // through high; the clamped level keys the override while the source
        // default table reads the raw level (xhigh/max clamp to high).
        let clamped = match level {
            ThinkingLevel::XHigh | ThinkingLevel::Max => ThinkingLevel::High,
            other => other,
        };
        let budget = native
            .and_then(|options| options.thinking_budgets.get(&clamped).copied())
            .or(if simple {
                request_thinking.budget_tokens
            } else {
                None
            })
            .unwrap_or_else(|| bedrock_default_budget(level));
        let mut thinking = serde_json::json!({"type": "enabled", "budget_tokens": budget});
        if let Some(display) = display {
            thinking["display"] = serde_json::json!(display.wire_str());
        }
        let mut fields = serde_json::json!({"thinking": thinking});
        // Interleaved thinking defaults on for budget-based models
        // (pi `options.interleavedThinking ?? true`).
        if native.and_then(|options| options.interleaved_thinking) != Some(false) {
            fields["anthropic_beta"] = serde_json::json!(["interleaved-thinking-2025-05-14"]);
        }
        return Some(fields);
    }
    let candidates = model_candidates(id, name);
    if candidates.iter().any(|s| s.contains("gpt-oss")) {
        // gpt-oss takes a flat reasoning_effort limited to low/medium/high.
        let effort = match level {
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            _ => "high",
        };
        return Some(serde_json::json!({"reasoning_effort": effort}));
    }
    if candidates.iter().any(|s| s.contains("gpt-")) {
        let effort = model
            .and_then(|model| model.thinking_level_map.resolve(level).ok().flatten())
            .filter(|mapped| Some(mapped.as_str()) != level.wire_name())
            .unwrap_or_else(|| match level {
                ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
                ThinkingLevel::Medium => "medium".to_owned(),
                ThinkingLevel::XHigh => "xhigh".to_owned(),
                ThinkingLevel::Max => "max".to_owned(),
                _ => "high".to_owned(),
            });
        return Some(serde_json::json!({"reasoning": {"effort": effort}}));
    }
    None
}

/// Decode stored redacted reasoning with the source's forgiving `atob`
/// semantics. Invalid or empty blobs project away; canonical strings stay owned
/// by the caller and are never rewritten by this request projection.
fn decode_redacted_content(data: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let mut encoded: Vec<u8> = data
        .bytes()
        .filter(|byte| !matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' '))
        .collect();
    if encoded.len().is_multiple_of(4) {
        for _ in 0..2 {
            if encoded.last() == Some(&b'=') {
                encoded.pop();
            }
        }
    }
    if encoded.len() % 4 == 1
        || !encoded
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    {
        return None;
    }
    let decoder = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::general_purpose::NO_PAD.with_decode_allow_trailing_bits(true),
    );
    decoder
        .decode(encoded)
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

/// Serialize replayed messages onto the Converse wire (task 20.42): blank
/// text drops, `<empty>` placeholders keep required content arrays non-empty,
/// thinking blocks replay as `reasoningContent` (signed Claude, signature-less
/// text fallback, or opaque `redactedContent`), consecutive tool results
/// share one user message, and Claude error-result images follow the turn's
/// results with a caption (pi `splitErrorToolResultImages`).
fn serialize_converse_messages(
    messages: &[crate::message::Message],
    is_claude: bool,
) -> serde_json::Value {
    fn non_blank_text(text: &str) -> Option<serde_json::Value> {
        (!text.trim().is_empty()).then(|| serde_json::json!({"text": text}))
    }

    fn image_block(
        source: &crate::message::ImageSource,
        media_type: &crate::message::MediaType,
    ) -> serde_json::Value {
        let data = match source {
            crate::message::ImageSource::Base64 { data } => data.clone(),
            crate::message::ImageSource::Bytes { data } => {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.encode(data)
            }
            // URL sources fail typed before body assembly.
            crate::message::ImageSource::Url { .. } => String::new(),
        };
        serde_json::json!({
            "image": {
                "format": media_type.as_str().split('/').next_back().unwrap_or("png"),
                "source": {"bytes": data}
            }
        })
    }

    fn sanitize_document(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(sanitize_document).collect())
            }
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .filter(|(key, _)| !key.is_empty())
                    .map(|(key, nested)| (key.clone(), sanitize_document(nested)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn tool_result_content(
        content: &[crate::message::OutputContent],
        error_split: bool,
    ) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        // Returns the in-result content blocks plus the deferred image
        // blocks for an error result about to be split.
        let mut blocks = Vec::new();
        let mut deferred_images = Vec::new();
        let mut previous_was_placeholder = false;
        for item in content {
            match item {
                crate::message::OutputContent::Text { text } => {
                    previous_was_placeholder = text == ERROR_TOOL_IMAGE_PLACEHOLDER;
                    if let Some(block) = non_blank_text(text) {
                        blocks.push(block);
                    }
                }
                crate::message::OutputContent::Image { source, media_type } => {
                    if error_split {
                        if !previous_was_placeholder {
                            blocks.push(serde_json::json!({
                                "text": ERROR_TOOL_IMAGE_PLACEHOLDER
                            }));
                        }
                        previous_was_placeholder = true;
                    } else {
                        previous_was_placeholder = false;
                    }
                    deferred_images.push(image_block(source, media_type));
                }
            }
        }
        if !error_split {
            blocks.append(&mut deferred_images);
        }
        (blocks, deferred_images)
    }

    let mut result: Vec<serde_json::Value> = Vec::new();
    // Consecutive tool results flush as one user message; Claude error
    // images follow all of the turn's results.
    let mut turn_results: Vec<serde_json::Value> = Vec::new();
    let mut turn_error_payloads: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    let flush_turn =
        |result: &mut Vec<serde_json::Value>,
         turn_results: &mut Vec<serde_json::Value>,
         turn_error_payloads: &mut Vec<(String, Vec<serde_json::Value>)>| {
            if turn_results.is_empty() && turn_error_payloads.is_empty() {
                return;
            }
            let mut content = std::mem::take(turn_results);
            for (caption, images) in turn_error_payloads.drain(..) {
                content.push(serde_json::json!({"text": caption}));
                content.extend(images);
            }
            result.push(serde_json::json!({"role": "user", "content": content}));
        };

    for msg in messages {
        match msg {
            crate::message::Message::System(_) => {
                // Unreachable after collapse + without_initial_system_message.
                unreachable!("system messages are projected out of the body list")
            }
            crate::message::Message::User(u) => {
                flush_turn(&mut result, &mut turn_results, &mut turn_error_payloads);
                let mut content: Vec<serde_json::Value> = Vec::new();
                for item in &u.content {
                    match item {
                        crate::message::InputContent::Text { text } => {
                            if let Some(block) = non_blank_text(text) {
                                content.push(block);
                            }
                        }
                        crate::message::InputContent::Image {
                            source, media_type, ..
                        } => content.push(image_block(source, media_type)),
                    }
                }
                if content.is_empty() {
                    content.push(serde_json::json!({"text": EMPTY_TEXT_PLACEHOLDER}));
                }
                result.push(serde_json::json!({"role": "user", "content": content}));
            }
            crate::message::Message::Assistant(a) => {
                flush_turn(&mut result, &mut turn_results, &mut turn_error_payloads);
                let mut content: Vec<serde_json::Value> = Vec::new();
                for item in &a.content {
                    match item {
                        AssistantContent::Text { text, .. } => {
                            if let Some(block) = non_blank_text(text) {
                                content.push(block);
                            }
                        }
                        AssistantContent::ToolCall { tool_call } => {
                            let input: serde_json::Value =
                                serde_json::from_str(&tool_call.arguments)
                                    .ok()
                                    .filter(|v: &serde_json::Value| v.is_object())
                                    .map(|v| sanitize_document(&v))
                                    .unwrap_or_else(|| serde_json::json!({}));
                            content.push(serde_json::json!({
                                "toolUse": {
                                    "toolUseId": tool_call.id,
                                    "name": tool_call.name,
                                    "input": input,
                                }
                            }));
                        }
                        AssistantContent::Thinking {
                            thinking,
                            signature,
                        } => {
                            if thinking.trim().is_empty() {
                                continue;
                            }
                            content.push(if is_claude {
                                match signature.as_deref().filter(|s| !s.trim().is_empty()) {
                                    // Signatures arrive after thinking deltas;
                                    // a partial or externally persisted message
                                    // without one replays plain text (Bedrock
                                    // rejects the unsigned reasoning block).
                                    Some(signature) => serde_json::json!({
                                        "reasoningContent": {"reasoningText": {
                                            "text": thinking,
                                            "signature": signature,
                                        }}
                                    }),
                                    None => serde_json::json!({"text": thinking}),
                                }
                            } else {
                                // Non-Anthropic models reject the signature
                                // member outright.
                                serde_json::json!({
                                    "reasoningContent": {"reasoningText": {"text": thinking}}
                                })
                            });
                        }
                        AssistantContent::RedactedThinking { data } => {
                            // Opaque payload replays as bytes; a payload that
                            // is not base64 drops instead of failing.
                            use base64::Engine as _;
                            if let Some(bytes) = decode_redacted_content(data) {
                                content.push(serde_json::json!({
                                    "reasoningContent": {"redactedContent":
                                        base64::engine::general_purpose::STANDARD.encode(bytes)}
                                }));
                            }
                        }
                    }
                }
                // Bedrock rejects empty assistant content arrays.
                if !content.is_empty() {
                    result.push(serde_json::json!({"role": "assistant", "content": content}));
                }
            }
            crate::message::Message::ToolResult(t) => {
                let error_split = is_claude
                    && t.is_error
                    && t.content
                        .iter()
                        .any(|c| matches!(c, crate::message::OutputContent::Image { .. }));
                let (mut blocks, deferred) = tool_result_content(&t.content, error_split);
                if blocks.is_empty() {
                    blocks.push(serde_json::json!({"text": EMPTY_TEXT_PLACEHOLDER}));
                }
                turn_results.push(serde_json::json!({
                    "toolResult": {
                        "toolUseId": t.tool_call_id,
                        "content": blocks,
                        "status": if t.is_error { "error" } else { "success" },
                    }
                }));
                if error_split && !deferred.is_empty() {
                    turn_error_payloads.push((
                        format!(
                            "Images from the error result of tool call {} ({}):",
                            t.tool_call_id, t.tool_name
                        ),
                        deferred,
                    ));
                }
            }
        }
    }
    flush_turn(&mut result, &mut turn_results, &mut turn_error_payloads);
    serde_json::Value::Array(result)
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

fn response_request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let value = ["x-amzn-requestid", "x-amzn-request-id", "x-amz-request-id"]
        .into_iter()
        .find_map(|name| headers.get(name))?
        .to_str()
        .ok()?
        .trim();
    // Keep the Smithy-selected identifier whole.
    (!value.is_empty() && value.len() <= 200).then(|| value.to_owned())
}

async fn classify_converse_response_error(
    response: reqwest::Response,
    has_preferred_strict_tools: bool,
    session_id: Option<&str>,
    cancel: &CancellationToken,
    timeout: Option<std::time::Duration>,
) -> ProviderError {
    use serde_json::Value;

    let status = response.status();
    let headers = response.headers();
    if matches!(status.as_u16(), 401 | 403) {
        return ProviderError::AuthFailed(ProviderErrorSummary::authentication_rejected());
    }
    let retry_after_ms = bedrock_retry_hint(headers);
    let type_header = headers.get("x-amzn-errortype").cloned();
    let body = match crate::http::read_bounded_error_body(response, cancel, timeout).await {
        Ok(Some(bytes)) if !bytes.is_empty() => match serde_json::from_slice::<Value>(&bytes) {
            Ok(body) => Some(body),
            // RestJson decodes the body before selecting the modeled name.
            // Retain the HTTP status and hint when decoding fails.
            Err(_) => return bedrock_service_fault(status, retry_after_ms, None, false),
        },
        Err(ProviderError::Cancelled) => return ProviderError::Cancelled,
        _ => None,
    };
    // A present header or code occupies its slot even when unusable.
    // serde_json's preserve_order gives the first case-insensitive code key.
    let error_name = match &type_header {
        Some(value) => value.to_str().ok(),
        None => body
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|object| {
                object
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("code"))
                    .map(|(_, value)| value)
                    .or_else(|| object.get("__type"))
            })
            .and_then(Value::as_str),
    }
    .and_then(bedrock_error_name);
    // A modeled validation rejection can arrive through a gateway with a
    // different client-error status. Keep throttling under the retry owner.
    if has_preferred_strict_tools
        && status.is_client_error()
        && status != reqwest::StatusCode::TOO_MANY_REQUESTS
        && error_name == Some("ValidationException")
        && body.as_ref().is_some_and(|body| {
            body.get("message")
                .filter(|value| !value.is_null() && value.as_str() != Some(""))
                .or_else(|| body.get("Message"))
                .and_then(Value::as_str)
                .is_some_and(strict_tool_limits::is_limit_message)
        })
    {
        if cancel.is_cancelled() {
            return ProviderError::Cancelled;
        }
        strict_tool_limits::mark_exceeded(session_id);
        return ProviderError::StrictToolLimits {
            detail: ProviderErrorSummary::attested_static("Bedrock returned ValidationException"),
        };
    }
    let overflow = error_name == Some("ValidationException")
        && body.as_ref().is_some_and(validation_context_overflow);
    bedrock_service_fault(status, retry_after_ms, error_name, overflow)
}

fn validation_context_overflow(body: &serde_json::Value) -> bool {
    body.get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|message| !message.is_empty())
        .or_else(|| body.get("Message").and_then(serde_json::Value::as_str))
        .is_some_and(|message| {
            crate::message::is_context_overflow_error(
                "bedrock",
                &format!("Validation error: {message}"),
            )
        })
}

fn bedrock_error_name(raw: &str) -> Option<&str> {
    let name = raw.split([',', ':']).next().unwrap_or_default();
    let name = name.split('#').nth(1).unwrap_or(name);
    // Only names from the Bedrock Runtime model or the Smithy retry class
    // tables can reach public errors and structured diagnostics.
    let modeled = matches!(
        name,
        "AccessDeniedException"
            | "ConflictException"
            | "InternalServerException"
            | "ModelErrorException"
            | "ModelStreamErrorException"
            | "ModelTimeoutException"
            | "ResourceNotFoundException"
            | "ServiceQuotaExceededException"
            | "ServiceUnavailableException"
            | "ValidationException"
    );
    (modeled || crate::errors::classify_smithy_error_name(name).is_some()).then_some(name)
}

/// Map an HTTP status and modeled header to a credential-safe error.
///
/// The chat adapter also considers RestJson body names when the header is
/// absent. 401/403 retain their typed authentication outcome.
pub fn map_bedrock_status(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> ProviderError {
    if matches!(status.as_u16(), 401 | 403) {
        return ProviderError::AuthFailed(ProviderErrorSummary::authentication_rejected());
    }
    let error_name = headers
        .get("x-amzn-errortype")
        .and_then(|value| value.to_str().ok())
        .and_then(bedrock_error_name);
    bedrock_service_fault(status, bedrock_retry_hint(headers), error_name, false)
}

fn bedrock_retry_hint(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    retry::parse_smithy_retry_after(headers, now)
}

fn bedrock_service_fault(
    status: reqwest::StatusCode,
    retry_after_ms: Option<u64>,
    error_name: Option<&str>,
    overflow: bool,
) -> ProviderError {
    let code = status.as_u16();
    let detail = match (overflow, error_name) {
        (true, _) => {
            ProviderErrorSummary::attested_static("Bedrock validation: context window exceeded")
        }
        (false, Some(name)) => {
            ProviderErrorSummary::sanitized(format!("Bedrock {name} (HTTP {code})"))
        }
        (false, None) => ProviderErrorSummary::sanitized(format!("Bedrock HTTP {code}")),
    };
    ProviderError::ServiceFault {
        status: code,
        error_name: error_name.map(str::to_owned),
        retry_after_ms,
        detail,
    }
}

// ---------------------------------------------------------------------------
/// Native Converse `toolConfig.toolChoice` (pi `BedrockOptions.toolChoice`):
/// the Google-style named-tool mode exists on this wire.
#[derive(Clone, Debug, PartialEq)]
pub enum BedrockToolChoice {
    Auto,
    Any,
    None_,
    Named(String),
}

/// Claude thinking display controls (pi `BedrockThinkingDisplay`):
/// `summarized` keeps readable thinking text, `omitted` redacts it while the
/// signature still travels back for multi-turn continuity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BedrockThinkingDisplay {
    #[default]
    Summarized,
    Omitted,
}

impl BedrockThinkingDisplay {
    fn wire_str(self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Omitted => "omitted",
        }
    }
}

/// Typed native options for the bedrock-converse-stream wire (task 20.42,
/// annex row 51): the level-based reasoning entry with custom budget
/// overrides, the interleaved/display thinking controls, and the verbatim
/// `requestMetadata` passthrough. `region`/`profile`/`bearerToken` stay
/// resolver-owned inputs (annex row 111, task 20.20 chain) rather than
/// options on this struct.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BedrockOptions {
    pub tool_choice: Option<BedrockToolChoice>,
    /// Native reasoning level; budget-based Claude models map it through
    /// the budget table (custom `thinking_budgets` override, `xhigh`/`max`
    /// clamp to `high`), adaptive models map it to `output_config.effort`.
    pub reasoning: Option<crate::model_info::ThinkingLevel>,
    /// Custom per-level token budgets; cover token-based levels through
    /// high (pi `ThinkingBudgets`).
    pub thinking_budgets: std::collections::BTreeMap<crate::model_info::ThinkingLevel, u64>,
    /// Interleaved-thinking beta for budget-based Claude models; defaults
    /// to enabled.
    pub interleaved_thinking: Option<bool>,
    pub thinking_display: Option<BedrockThinkingDisplay>,
    /// Key-value pairs attached to the inference request for cost
    /// allocation tagging. Entries reach the service without local limits
    /// checks. Use [`Self::with_request_metadata`] to send an explicit empty map.
    pub request_metadata: std::collections::BTreeMap<String, String>,
    has_request_metadata: bool,
    simple: bool,
}

impl BedrockOptions {
    /// Attach request metadata, including an explicit empty object.
    pub fn with_request_metadata(
        mut self,
        metadata: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.request_metadata = metadata;
        self.has_request_metadata = true;
        self
    }

    /// The neutral simple entry (task 20.42): only the neutral tool choice
    /// maps; the request thinking intent keeps driving the reasoning
    /// projection (compiled budgets for budget models, the level for
    /// adaptive ones).
    pub fn from_simple(simple: &crate::api::contract::SimpleOptions) -> Self {
        Self {
            tool_choice: simple.tool_choice.map(|choice| match choice {
                crate::api::contract::SimpleToolChoice::Auto => BedrockToolChoice::Auto,
                crate::api::contract::SimpleToolChoice::None => BedrockToolChoice::None_,
            }),
            reasoning: None,
            thinking_budgets: Default::default(),
            interleaved_thinking: None,
            thinking_display: None,
            request_metadata: Default::default(),
            has_request_metadata: false,
            simple: true,
        }
    }

    pub fn is_simple(&self) -> bool {
        self.simple
    }
}

impl crate::model_info::WireCompat {
    /// The bedrock-converse-stream compat flags, when this record carries
    /// them (task 20.42).
    pub fn as_bedrock_converse_stream(
        &self,
    ) -> Option<&crate::model_info::BedrockConverseStreamCompat> {
        match self {
            crate::model_info::WireCompat::BedrockConverseStream(compat) => Some(compat),
            _ => None,
        }
    }
}

/// One complete, wire-valid Chat model record or a typed failure.
fn validate_complete_bedrock_record(
    model: &ModelInfo,
) -> Result<(), crate::provider::ProviderError> {
    if model.wire_api != crate::model_info::WireApi::BedrockConverseStream
        || model.id.trim().is_empty()
        || model.validate().is_err()
    {
        return Err(crate::provider::ProviderError::Config(
            crate::provider::ProviderErrorSummary::attested_static(
                "bedrock-converse-stream adapters require a valid complete Chat model record",
            ),
        ));
    }
    Ok(())
}

/// The public bedrock-converse-stream direct adapter registered through
/// [`crate::Models::register_chat_api`] (task 20.42). Each dispatch clones
/// its immutable provider configuration; native options never mutate a
/// registered provider.
///
/// Both native and simple calls through [`crate::Models`] use the provider's
/// acquisition retry policy. Each retry reuses the call's resolved credentials.
pub struct BedrockConverseStreamChatApi {
    api_id: crate::types::ApiId,
    provider: Arc<BedrockRouteContext>,
    model: ModelInfo,
}

impl std::fmt::Debug for BedrockConverseStreamChatApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BedrockConverseStreamChatApi")
            .field("api_id", &self.api_id)
            .finish_non_exhaustive()
    }
}

impl BedrockConverseStreamChatApi {
    /// Bind a complete Chat record. Wrong-wire or invalid records fail
    /// before authentication or network activity.
    pub fn new(
        provider: Arc<BedrockRouteContext>,
        model: ModelInfo,
    ) -> Result<Self, crate::provider::ProviderError> {
        validate_complete_bedrock_record(&model)?;
        Ok(Self {
            api_id: crate::types::ApiId::new("bedrock-converse-stream"),
            provider,
            model,
        })
    }

    fn configured(&self, model: ModelInfo, options: BedrockOptions) -> BedrockWireAdapter {
        let mut provider = (*self.provider).clone();
        provider.models = vec![model];
        BedrockWireAdapter::with_options(provider, options)
    }
}

impl crate::api::contract::ChatApi<BedrockOptions> for BedrockConverseStreamChatApi {
    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        _options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), crate::provider::ProviderError> {
        validate_complete_bedrock_record(model)
    }

    fn api_id(&self) -> &crate::types::ApiId {
        &self.api_id
    }

    fn provider_id(&self) -> &str {
        "bedrock"
    }

    fn complete_record(&self) -> ModelInfo {
        self.model.clone()
    }

    fn simple_options(&self) -> BedrockOptions {
        BedrockOptions::from_simple(&crate::api::contract::SimpleOptions::default())
    }

    fn simple_options_for(&self, options: &crate::api::contract::SimpleOptions) -> BedrockOptions {
        BedrockOptions::from_simple(options)
    }

    fn resolve_acquisition_policy_for_call<'a>(
        &'a self,
        auth: &'a crate::auth::ResolvedAuth,
    ) -> crate::credential::BoxAuthFuture<'a, Result<crate::retry::AcquisitionPolicy, ProviderError>>
    {
        self.provider.resolve_acquisition_policy_for_call(auth)
    }

    fn session_resources(&self) -> Option<&dyn crate::codex_resources::SessionResourceOwner> {
        None
    }

    fn validate_native_request(
        &self,
        model: &ModelInfo,
        _request: &Request,
        _options: &BedrockOptions,
    ) -> Result<(), crate::provider::ProviderError> {
        validate_complete_bedrock_record(model)
    }

    fn stream_prepared(
        &self,
        request: Request,
        options: BedrockOptions,
        auth: crate::auth::ResolvedAuth,
    ) -> EventStream {
        self.stream_model_resource_prepared(self.model.clone(), request, options, auth, None)
    }

    fn stream_resource_prepared(
        &self,
        request: Request,
        options: BedrockOptions,
        auth: crate::auth::ResolvedAuth,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        self.stream_model_resource_prepared(self.model.clone(), request, options, auth, resources)
    }

    fn stream_model_resource_prepared(
        &self,
        model: ModelInfo,
        mut request: Request,
        options: BedrockOptions,
        auth: crate::auth::ResolvedAuth,
        _resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        if let Err(error) = self.validate_native_request(&model, &request, &options) {
            return Box::pin(stream::once(async move { Err(error) }));
        }
        if !options.is_simple() {
            // Native reasoning owns the wire projection; the neutral fields
            // are unused on this path (the simple entry compiles its
            // budgets before dispatch).
            request.thinking = Default::default();
        }
        let provider = self.configured(model, options);
        let provider = Arc::new(provider);
        crate::models::drive_resolved_call(provider, request, auth)
    }
}
