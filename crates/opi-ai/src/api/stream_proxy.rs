//! Pi 1.6.1 model-stream proxy client.
//!
//! Register [`PiStreamProxy`] as a [`crate::Models`] route with a Bearer
//! resolver. The proxy receives the selected Pi model and normalized transcript
//! in a JSON POST to `/api/stream`, and replies with stripped SSE events.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::shared::endpoint::join_endpoint;
use crate::api::shared::pi_transcript::{reasoning_wire, to_pi_wire_message};
use crate::api::shared::text_decode::StreamTextDecoder;
use crate::http::HttpClient;
use crate::provider::{
    CacheRetention, EventStream, ProviderError, ProviderErrorSummary, Request, TransportPreference,
    validate_extra_headers,
};
use crate::types::ApiId;
use crate::{
    AuthScheme, ModelCapabilities, ModelInfo, Provider, ResolvedAuth, SamplingParams, WireApi,
};

mod events;

use events::ProxyEvents;

/// The twelve serializable options accepted by Pi's `streamProxy`.
///
/// Unset members are omitted. Model and session credentials are resolved
/// separately from these options. Values explicitly supplied on a Rust
/// [`Request`] take precedence over these route defaults.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PiStreamProxyOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<SamplingParams>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Pi thinking level, for example `"low"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Pi retention tier, for example `"short"` or `"none"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// Upstream request headers, serialized inside the options object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, Value>>,
    /// Pi's transport preference for the upstream provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<BTreeMap<String, u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<u64>,
}

impl PiStreamProxyOptions {
    fn for_request(&self, request: &Request) -> Result<Self, ProviderError> {
        let mut options = self.clone();
        options.temperature = request.temperature.or(options.temperature);
        options.max_tokens = request.max_tokens.or(options.max_tokens);
        if let Some(request_sampling) = &request.sampling_params {
            options
                .sampling_params
                .get_or_insert_with(Default::default)
                .extend(request_sampling.clone());
        }
        if request.thinking.enabled {
            let level = reasoning_wire(request.thinking.level);
            options.reasoning = Some(level.to_owned());
            if let Some(budget) = request.thinking.budget_tokens {
                options
                    .thinking_budgets
                    .get_or_insert_with(Default::default)
                    .insert(level.to_owned(), budget);
            }
        }
        if let Some(retention) = match request.cache_retention {
            CacheRetention::None => None,
            CacheRetention::Disabled => Some("none"),
            CacheRetention::Short => Some("short"),
            CacheRetention::Long => Some("long"),
        } {
            options.cache_retention = Some(retention.to_owned());
        }
        if let Some(session_id) = &request.session_id {
            options.session_id = Some(session_id.clone());
        }
        if let Some(metadata) = &request.metadata {
            options.metadata = Some(
                metadata
                    .as_object()
                    .ok_or_else(|| config_error("Pi stream proxy metadata must be an object"))?
                    .clone(),
            );
        }
        if let Some(transport) = match request.transport {
            TransportPreference::Auto => None,
            TransportPreference::Sse => Some("sse"),
            TransportPreference::Websocket => Some("websocket"),
            TransportPreference::WebsocketCached => Some("websocket-cached"),
        } {
            options.transport = Some(transport.to_owned());
        }
        if !request.extra_headers.is_empty() {
            options
                .headers
                .get_or_insert_with(Default::default)
                .extend(request.extra_headers.clone());
        }
        if let Some(headers) = &options.headers {
            validate_extra_headers(
                &headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Vec<_>>(),
            )?;
        }
        Ok(options)
    }
}

/// An HTTP proxy route for a single complete Pi Chat model.
///
/// Use the model's original provider and model ids to select this route. The
/// supplied Pi model object goes to the proxy as data, including its original
/// `baseUrl`, rates, and provider-specific extensions. Choose a model without
/// credential material and supply the proxy token through a Bearer resolver.
/// This route uses Pi transcript projection. Assistant messages retain the
/// upstream model's API identity for replay.
#[derive(Clone)]
pub struct PiStreamProxy {
    endpoint: reqwest::Url,
    provider: String,
    models: [ModelInfo; 1],
    api: ApiId,
    model: Arc<Value>,
    options: PiStreamProxyOptions,
    client: Arc<HttpClient>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelFields {
    id: String,
    name: String,
    api: String,
    provider: String,
    reasoning: bool,
    input: Vec<String>,
    context_window: u64,
    max_tokens: u64,
}

impl PiStreamProxy {
    /// Bind a proxy base URL to the original Pi Chat model JSON and an HTTP
    /// client. The model's API string is sent unchanged. Recognized APIs also
    /// identify the upstream [`WireApi`] on responses.
    pub fn new(
        proxy_url: &str,
        model: Value,
        options: PiStreamProxyOptions,
        client: Arc<HttpClient>,
    ) -> Result<Self, ProviderError> {
        let base = reqwest::Url::parse(proxy_url)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| config_error("expected an HTTP(S) Pi stream proxy base URL"))?;
        let endpoint = reqwest::Url::parse(&join_endpoint(base.as_str(), "/api/stream"))
            .map_err(|_| config_error("invalid Pi stream proxy endpoint"))?;
        let fields = ModelFields::deserialize(&model)
            .map_err(|_| config_error("expected a complete Pi Chat model"))?;
        if !model.get("baseUrl").is_some_and(Value::is_string)
            || !model.get("cost").is_some_and(Value::is_object)
            || model.get("type").is_some_and(|kind| kind != "chat")
            || fields.provider.contains(':')
            || fields.provider.trim().is_empty()
        {
            return Err(config_error("expected a complete Pi Chat model"));
        }
        let capabilities = ModelCapabilities::new(fields.context_window, fields.max_tokens)
            .with_streaming(true)
            .with_thinking(fields.reasoning)
            .with_images(fields.input.iter().any(|mode| mode == "image"));
        let info = ModelInfo::new(fields.id, fields.name, WireApi::PiMessages, capabilities);
        info.validate()
            .map_err(|_| config_error("invalid Pi stream proxy model metadata"))?;
        Ok(Self {
            endpoint,
            provider: fields.provider,
            models: [info],
            api: ApiId::new(fields.api),
            model: Arc::new(model),
            options,
            client,
        })
    }

    /// Canonical `provider:model` selector for this route.
    pub fn model_spec(&self) -> String {
        format!("{}:{}", self.provider, self.models[0].id)
    }

    async fn open(
        &self,
        request: &Request,
        auth: ResolvedAuth,
    ) -> Result<reqwest::Response, ProviderError> {
        if !matches!(auth.scheme, AuthScheme::Bearer) {
            return Err(config_error(
                "Pi stream proxy requires Bearer authentication",
            ));
        }
        let info = &self.models[0];
        if request.model != info.id && request.model != self.model_spec() {
            return Err(ProviderError::UnknownModel {
                provider_id: self.provider.clone(),
                model_id: request.model.clone(),
            });
        }
        let options = self.options.for_request(request)?;
        let messages: Vec<_> = request
            .context
            .messages()
            .iter()
            .map(to_pi_wire_message)
            .collect();
        let mut call = self
            .client
            .client()
            .post(self.endpoint.clone())
            .bearer_auth(auth.secret.expose_secret())
            .json(&serde_json::json!({
                "model": self.model.as_ref(),
                "context": {"messages": messages},
                "options": options,
            }));
        if let Some(timeout) = request.timeout {
            call = call.timeout(timeout);
        }
        let response = tokio::select! {
            biased;
            _ = request.cancel.cancelled() => return Err(ProviderError::Cancelled),
            response = call.send() => response.map_err(transport_error)?,
        };
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        Ok(response)
    }
}

impl Provider for PiStreamProxy {
    fn id(&self) -> &str {
        &self.provider
    }

    fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    fn default_wire_api(&self) -> WireApi {
        WireApi::PiMessages
    }

    fn skips_shared_request_preparation(&self, _model: &ModelInfo) -> bool {
        true
    }

    fn prepare_simple_request(&self, _model: &ModelInfo, _request: &mut Request) {}

    fn stream_prepared(&self, request: Request, auth: ResolvedAuth) -> EventStream {
        let proxy = self.clone();
        Box::pin(
            stream::once(async move {
                let events = ProxyEvents::new(
                    proxy.provider.clone(),
                    proxy.models[0].id.clone(),
                    proxy.api.clone(),
                );
                match proxy.open(&request, auth).await {
                    Ok(response) => read_events(ProxyReader {
                        response,
                        cancel: request.cancel,
                        decoder: StreamTextDecoder::new(),
                        chunk: String::new(),
                        offset: 0,
                        line: String::new(),
                        eof: false,
                        events,
                    }),
                    Err(error) => {
                        Box::pin(stream::iter([Err(events.failure(error))])) as EventStream
                    }
                }
            })
            .flatten(),
        )
    }
}

fn read_events(reader: ProxyReader) -> EventStream {
    Box::pin(stream::unfold(Some(reader), |reader| async {
        let mut reader = reader?;
        let item = reader
            .next_event()
            .await
            .map_err(|error| reader.events.failure(error).after_response());
        let keep_reading = item.as_ref().is_ok_and(|event| !event.is_terminal());
        // Drop the HTTP body on the first terminal or failure, before delivery.
        let next = keep_reading.then_some(reader);
        Some((item, next))
    }))
}

type ProxyItem = Result<crate::AssistantStreamEvent, ProviderError>;

struct ProxyReader {
    response: reqwest::Response,
    cancel: tokio_util::sync::CancellationToken,
    decoder: StreamTextDecoder,
    chunk: String,
    offset: usize,
    line: String,
    eof: bool,
    events: ProxyEvents,
}

impl ProxyReader {
    async fn next_event(&mut self) -> ProxyItem {
        const MISSING_TERMINAL: &str =
            "Connection closed by proxy server before the response completed";
        loop {
            if self.cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            if self.eof {
                return Err(stream_error(MISSING_TERMINAL));
            }
            let unread = &self.chunk[self.offset..];
            if let Some(end) = unread.find('\n') {
                self.line.push_str(&unread[..end]);
                self.offset += end + 1;
                if let Some(event) = self.finish_line()? {
                    return Ok(event);
                }
                continue;
            }
            self.line.push_str(unread);
            self.offset = 0;
            let chunk = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    return Err(ProviderError::Cancelled);
                }
                next = self.response.chunk() => next.map_err(transport_error)?,
            };
            match chunk {
                Some(bytes) => self.chunk = self.decoder.push(&bytes),
                None => {
                    self.eof = true;
                    self.line.push_str(&self.decoder.finish());
                    return self
                        .finish_line()?
                        .ok_or_else(|| stream_error(MISSING_TERMINAL));
                }
            }
        }
    }

    fn finish_line(&mut self) -> Result<Option<crate::AssistantStreamEvent>, ProviderError> {
        let line = std::mem::take(&mut self.line);
        let Some(json) = line
            .strip_prefix("data: ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        self.events.accept(json)
    }
}

fn config_error(message: &'static str) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::attested_static(message))
}

fn stream_error(message: &'static str) -> ProviderError {
    ProviderError::StreamError(ProviderErrorSummary::attested_static(message))
}

fn transport_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Network(ProviderErrorSummary::attested_static(
            "Pi stream proxy HTTP exchange failed",
        ))
    }
}

fn status_error(status: reqwest::StatusCode) -> ProviderError {
    let detail = ProviderErrorSummary::sanitized(format!(
        "Proxy error: {} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or_default()
    ));
    match status.as_u16() {
        401 | 403 => ProviderError::AuthFailed(detail),
        429 => ProviderError::RateLimited {
            retry_after_ms: None,
        },
        408 | 504 => ProviderError::Timeout,
        code => ProviderError::ServiceFault {
            status: code,
            error_name: None,
            retry_after_ms: None,
            detail,
        },
    }
}
