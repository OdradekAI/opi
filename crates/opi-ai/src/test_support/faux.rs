//! In-process Faux provider for SDK and Agent tests.
//!
//! Script assistant messages or asynchronous factories, then install the
//! provider in a local [`Models`] collection. Calls report a synthetic 200
//! response and stream content without credentials or a network transport.
//! The same handle shares its queue, cache and deferred state across clones.
//!
//! ```
//! use opi_ai::{Models, test_support::faux::{FauxProvider, faux_assistant_message, faux_text}};
//! let mut models = Models::new();
//! let faux = FauxProvider::default();
//! faux.set_responses([faux_assistant_message([faux_text("hello")]).into()]);
//! faux.register(&mut models)?;
//! assert!(models.get_model("faux", "faux-1").is_some());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod cache;
mod deferred;
mod events;
mod usage;

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use futures_util::stream;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::api::contract::{ChatApi, ChatApiHandle};
use crate::auth::{AuthProvenanceSource, AuthScheme, ResolvedAuth, StaticAuthResolver};
use crate::message::{AssistantContent, AssistantMessage, ToolCall};
use crate::model_info::{ModelCapabilities, ModelPricing};
use crate::provider::{EventStream, ProviderError, ProviderErrorSummary, Request};
use crate::registry::RegistrationError;
use crate::schema::js::{JsonRendering, render_json};
use crate::stream::Pricing;
use crate::types::deferred::DeferredHandle;
use crate::{ApiId, ApiKind, ChatModelRecord, ModelInfo, Models, WireApi};

use self::cache::{CacheWrite, PromptCache, PromptCacheOwner};
use self::deferred::DeferredJobs;
use self::events::{Pacing, stream_response};

const PROVIDER: &str = "faux";
const MODEL_ID: &str = "faux-1";

/// Metadata for one Faux chat model. Defaults match the standard Faux model.
#[derive(Debug, Clone)]
pub struct FauxModelDefinition {
    pub id: String,
    pub name: Option<String>,
    pub reasoning: bool,
    pub supports_images: bool,
    pub input_limits: Option<Value>,
    pub pricing: Pricing,
    pub context_window: u64,
    pub max_tokens: u64,
}

impl FauxModelDefinition {
    /// Construct a definition whose display name defaults to its ID.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: None,
            reasoning: false,
            supports_images: true,
            input_limits: None,
            pricing: Pricing::default(),
            context_window: 128_000,
            max_tokens: 16_384,
        }
    }

    fn into_model(self) -> ModelInfo {
        let name = self.name.unwrap_or_else(|| self.id.clone());
        // Use the existing canonical-transcript projection for this in-process
        // route. The assistant message records the custom API and no wire.
        let mut model = ModelInfo::new(
            self.id,
            name,
            WireApi::PiMessages,
            ModelCapabilities::new(self.context_window, self.max_tokens)
                .with_images(self.supports_images)
                .with_streaming(true)
                .with_thinking(self.reasoning),
        )
        .with_base_url("http://localhost:0");
        model.input_limits = self.input_limits;
        model.pricing = Some(ModelPricing {
            base: self.pricing,
            tiers: Vec::new(),
        });
        model
    }
}

/// Collection identity, token pacing and deferred polling configuration.
#[derive(Debug, Clone, Default)]
pub struct FauxOptions {
    /// Exact API ID. The default generates a distinct ID for each provider.
    pub api: Option<ApiId>,
    /// Provider ID, defaulting to `faux`.
    pub provider: Option<String>,
    /// Empty selects the standard `faux-1` model.
    pub models: Vec<FauxModelDefinition>,
    /// Number of explicit fetches that return the original handle.
    pub pending_fetches: u64,
    /// Polling advice returned on the handle, in milliseconds.
    pub poll_after_ms: Option<u64>,
    /// Positive finite rates pace chunks. Omitted, zero and invalid rates yield to the executor.
    pub tokens_per_second: Option<f64>,
    /// Minimum and maximum approximate tokens per chunk. Defaults are 3 and 5.
    /// Use equal values for deterministic chunk boundaries.
    pub token_size: (Option<usize>, Option<usize>),
}

/// Observed state of one provider at the time of the snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FauxState {
    pub call_count: usize,
    pub deferred_fetch_count: usize,
    pub cancelled_deferred: Vec<DeferredHandle>,
}

/// The prepared request, selected model and state snapshot visible to a factory.
pub struct FauxCall {
    pub request: Request,
    pub model: ModelInfo,
    pub state: FauxState,
}

type Factory =
    Box<dyn FnOnce(FauxCall) -> BoxFuture<'static, Result<AssistantMessage, ProviderError>> + Send>;

/// One owned reply or programmable factory. Each queued step is consumed once.
pub struct FauxResponse(ResponseStep);

enum ResponseStep {
    Message(Box<AssistantMessage>),
    Factory(Factory),
}

impl From<AssistantMessage> for FauxResponse {
    fn from(message: AssistantMessage) -> Self {
        Self(ResponseStep::Message(Box::new(message)))
    }
}

impl FauxResponse {
    /// Script one response from the actual prepared input. The factory runs
    /// after the synthetic response hook or on the first ready deferred fetch.
    pub fn factory<F, Fut>(factory: F) -> Self
    where
        F: FnOnce(FauxCall) -> Fut + Send + 'static,
        Fut: Future<Output = Result<AssistantMessage, ProviderError>> + Send + 'static,
    {
        Self(ResponseStep::Factory(Box::new(move |call| {
            Box::pin(factory(call))
        })))
    }
}

/// Cloneable handle for one Faux provider and its scripted state.
#[derive(Clone)]
pub struct FauxProvider(Arc<Core>);

struct Core {
    api: ApiId,
    provider: String,
    models: Vec<ModelInfo>,
    pacing: Pacing,
    pending_fetches: u64,
    poll_after_ms: Option<u64>,
    script: Arc<Mutex<Script>>,
    prompt_cache: Arc<PromptCache>,
    cache_owner: Arc<PromptCacheOwner>,
    jobs: DeferredJobs,
}

#[derive(Default)]
struct Script {
    queued: VecDeque<FauxResponse>,
    state: FauxState,
}

impl Default for FauxProvider {
    fn default() -> Self {
        Self::new(FauxOptions::default())
    }
}

impl FauxProvider {
    pub fn new(options: FauxOptions) -> Self {
        let mut definitions = options.models;
        if definitions.is_empty() {
            let mut default = FauxModelDefinition::new(MODEL_ID);
            default.name = Some("Faux Model".to_owned());
            definitions.push(default);
        }
        let prompt_cache = Arc::new(PromptCache::default());
        let cache_owner = PromptCacheOwner::new(&prompt_cache);
        Self(Arc::new(Core {
            api: options.api.unwrap_or_else(|| ApiId::new(unique_id("faux"))),
            provider: options.provider.unwrap_or_else(|| PROVIDER.to_owned()),
            models: definitions
                .into_iter()
                .map(FauxModelDefinition::into_model)
                .collect(),
            pacing: Pacing::new(options.token_size, options.tokens_per_second),
            pending_fetches: options.pending_fetches,
            poll_after_ms: options.poll_after_ms,
            script: Arc::default(),
            prompt_cache,
            cache_owner,
            jobs: DeferredJobs::default(),
        }))
    }

    pub fn api_id(&self) -> &ApiId {
        &self.0.api
    }

    pub fn provider_id(&self) -> &str {
        &self.0.provider
    }

    /// Model metadata in declaration order.
    pub fn models(&self) -> &[ModelInfo] {
        &self.0.models
    }

    /// Complete route record for the first declared model.
    pub fn default_model(&self) -> ChatModelRecord {
        ChatModelRecord::new(self.provider_id(), self.0.models[0].clone())
    }

    /// Complete route record for one exact model ID.
    pub fn get_model(&self, id: &str) -> Option<ChatModelRecord> {
        self.0
            .models
            .iter()
            .find(|model| model.id == id)
            .map(|model| ChatModelRecord::new(self.provider_id(), model.clone()))
    }

    /// Install chat and deferred routes for every declared model.
    ///
    /// Replaces the existing provider of the same ID in this collection.
    /// Remove the live registrations with [`Models::delete_provider`].
    /// Responses are taken in prepared-dispatch order. A request rejected
    /// during SDK setup consumes no scripted response. Deferred submissions
    /// reserve a response for the requested model.
    ///
    /// Returns an error before changing the collection if the provider ID is
    /// empty or a different provider already owns the deferred API ID.
    pub fn register(&self, models: &mut Models) -> Result<ChatApiHandle<()>, RegistrationError> {
        if self.provider_id().trim().is_empty() {
            return Err(RegistrationError::EmptyProviderId);
        }
        models.ensure_deferred_api_owner(self.api_id(), self.provider_id())?;
        let resolver = Arc::new(StaticAuthResolver::new(
            AuthScheme::ApiKey,
            "test-key".into(),
        ));
        models.delete_provider(self.provider_id());
        let handle = models.install_chat_api(
            Arc::new(self.clone()),
            resolver.clone(),
            AuthProvenanceSource::Static,
            self.0.models.clone(),
        )?;
        models.register_deferred_api_for_models(
            Arc::new(deferred::FauxDeferred {
                provider: self.clone(),
            }),
            resolver,
            AuthProvenanceSource::Static,
            self.0.models[1..]
                .iter()
                .map(|model| model.id.clone())
                .collect(),
        )?;
        Ok(handle)
    }

    /// Replace queued replies without changing running calls, usage cache or counters.
    pub fn set_responses(&self, responses: impl IntoIterator<Item = FauxResponse>) {
        let responses = responses.into_iter().collect();
        let previous = std::mem::replace(&mut self.0.script.lock().unwrap().queued, responses);
        drop(previous);
    }

    /// Append queued replies without changing the order of existing replies.
    pub fn append_responses(&self, responses: impl IntoIterator<Item = FauxResponse>) {
        let mut responses = responses.into_iter().collect();
        self.0.script.lock().unwrap().queued.append(&mut responses);
    }

    pub fn pending_response_count(&self) -> usize {
        self.0.script.lock().unwrap().queued.len()
    }

    pub fn state(&self) -> FauxState {
        self.0.script.lock().unwrap().state.clone()
    }

    fn call(&self, model: ModelInfo, mut request: Request, deferred: bool) -> EventStream {
        let core = self.0.clone();
        let step = {
            let mut script = core.script.lock().unwrap();
            script.state.call_count += 1;
            script.queued.pop_front()
        };
        let cache = if deferred && step.is_some() {
            None
        } else {
            core.prompt_cache.begin(&request)
        };
        let mut empty = core.assistant(&model.id);
        let pacing = core.pacing;
        let cancel = request.cancel.clone();
        crate::stream::lazy_event_stream(async move {
            let callbacks = std::mem::take(&mut request.callbacks);
            let notified = tokio::select! {
                biased;
                result = callbacks.notify_response_async(200, &[]) => result,
                _ = cancel.cancelled() => Err(ProviderError::Cancelled),
            };
            if let Err(error) = notified {
                return events::failed(error, empty);
            }
            let Some(step) = step else {
                let mut message = empty;
                message.usage = usage::estimate(cache.as_ref(), &request, &[]);
                return events::failed(faux_error("No more faux responses queued"), message);
            };
            if deferred {
                if cancel.is_cancelled() {
                    return events::failed(ProviderError::Cancelled, empty);
                }
                // A submission gives the job its own lifecycle. After the
                // commit, publish its handle even if the submission token
                // changes so the caller can still cancel the job explicitly.
                request.cancel = Default::default();
                let handle = core.submit(step, model, request);
                return stream_response(
                    deferred::pending(empty, handle),
                    pacing,
                    Default::default(),
                );
            }
            request.callbacks = callbacks;
            let message = tokio::select! {
                biased;
                result = resolve(step, model, request, &mut empty, &core.script, cache.as_ref()) => result,
                _ = cancel.cancelled() => Err(ProviderError::Cancelled),
            };
            match message {
                Ok(message) => stream_response(message, pacing, cancel),
                Err(error) => events::failed(error, empty),
            }
        })
    }
}

impl ChatApi<()> for FauxProvider {
    fn api_id(&self) -> &ApiId {
        self.api_id()
    }

    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn complete_record(&self) -> ModelInfo {
        self.0.models[0].clone()
    }

    fn simple_options(&self) {}

    fn session_resources(&self) -> Option<&dyn crate::codex_resources::SessionResourceOwner> {
        Some(self.0.cache_owner.as_ref())
    }

    fn skips_shared_request_preparation(&self, _model: &ModelInfo) -> bool {
        true
    }

    fn prepare_simple_request(&self, _model: &ModelInfo, _request: &mut Request) {}

    fn validate_native_request(
        &self,
        _model: &ModelInfo,
        _request: &Request,
        (): &(),
    ) -> Result<(), ProviderError> {
        // Models runs the shared structural validation before this hook.
        Ok(())
    }

    fn stream_model_resource_prepared(
        &self,
        model: ModelInfo,
        request: Request,
        (): (),
        _auth: ResolvedAuth,
        _resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        self.call(model, request, false)
    }

    fn stream_prepared(&self, request: Request, (): (), _auth: ResolvedAuth) -> EventStream {
        let id = request
            .model
            .strip_prefix(self.provider_id())
            .and_then(|rest| rest.strip_prefix(':'))
            .unwrap_or(&request.model);
        match self.0.models.iter().find(|model| model.id == id) {
            Some(model) => self.call(model.clone(), request, false),
            None => Box::pin(stream::once(async {
                Err(faux_error("unknown Faux model"))
            })),
        }
    }
}

impl Core {
    fn assistant(&self, model_id: &str) -> AssistantMessage {
        let mut message = super::assistant_template(
            ApiKind::Custom(self.api.clone()),
            self.provider.clone(),
            model_id.to_owned(),
        );
        message.usage = usage::counts(0, 0, 0, 0);
        message
    }
}

async fn resolve(
    response: FauxResponse,
    model: ModelInfo,
    request: Request,
    identity: &mut AssistantMessage,
    script: &Mutex<Script>,
    cache: Option<&CacheWrite>,
) -> Result<AssistantMessage, ProviderError> {
    let message = match response.0 {
        ResponseStep::Message(message) => *message,
        ResponseStep::Factory(factory) => {
            let state = script.lock().unwrap().state.clone();
            factory(FauxCall {
                request: request.clone(),
                model,
                state,
            })
            .await?
        }
    };
    let usage = usage::estimate(cache, &request, &message.content);
    Ok(finalize(message, identity, usage))
}

fn finalize(
    mut message: AssistantMessage,
    identity: &mut AssistantMessage,
    usage: crate::stream::Usage,
) -> AssistantMessage {
    // A failed or cancelled factory still needs the original empty identity.
    message.api = identity.api.clone();
    message.provider = std::mem::take(&mut identity.provider);
    message.model = std::mem::take(&mut identity.model);
    message.wire = None;
    message.usage = usage;
    message
}

fn faux_error(detail: &'static str) -> ProviderError {
    ProviderError::StreamError(ProviderErrorSummary::attested_static(detail))
}

fn unique_id(prefix: &str) -> String {
    format!("{prefix}:{}", Uuid::new_v4())
}

/// Build a scripted text block.
pub fn faux_text(text: impl Into<String>) -> AssistantContent {
    AssistantContent::Text {
        text: text.into(),
        signature: None,
    }
}

/// Build a scripted thinking block.
pub fn faux_thinking(thinking: impl Into<String>) -> AssistantContent {
    AssistantContent::Thinking {
        thinking: thinking.into(),
        signature: None,
    }
}

/// Build a scripted tool call with object arguments and an optional exact ID.
pub fn faux_tool_call(
    name: impl Into<String>,
    arguments: Map<String, Value>,
    id: Option<String>,
) -> AssistantContent {
    AssistantContent::ToolCall {
        tool_call: ToolCall {
            id: id.unwrap_or_else(|| unique_id("tool")),
            name: name.into(),
            arguments: render_json(&Value::Object(arguments), JsonRendering::SchemaLiteral),
            namespace: None,
            arguments_error: None,
            signature: None,
        },
    }
}

/// Build a reply with stop reason `Stop`, a current timestamp and zero usage.
/// The provider supplies its selected identity and estimated usage on delivery.
pub fn faux_assistant_message(
    content: impl IntoIterator<Item = AssistantContent>,
) -> AssistantMessage {
    let mut message = super::assistant_template(
        ApiKind::Custom(ApiId::new(PROVIDER)),
        PROVIDER.to_owned(),
        MODEL_ID.to_owned(),
    );
    message.content = content.into_iter().collect();
    message.usage = usage::counts(0, 0, 0, 0);
    message
}
