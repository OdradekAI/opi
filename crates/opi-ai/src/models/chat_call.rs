//! Ordinary chat-call orchestration for the [`Models`](crate::models::Models) facade.

use super::*;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use futures_util::Stream;
use futures_util::future::BoxFuture;

use super::auth_owner::resolve_route_auth;
use super::registration::ChatApiEntry;
use super::{
    Models, PreparedSelection, compile_prepared_request, drive_resolved_call_registered,
    models_error_cause, setup_config_error,
};
use crate::api::contract::CallOptions;
use crate::auth::{AuthProvenanceSource, AuthResolver, ResolvedAuth};
use crate::execution::TerminalDelivery;
use crate::message::AssistantMessage;
use crate::provider::{EventStream, Provider, ProviderError, Request};
use crate::stream::{AssistantStreamEvent, CallFailure, ChatStream, ProducerSnapshot};
use crate::types::{ApiId, ChatModelRecord};

// ChatCall — independently executing ordinary Models entry
// ---------------------------------------------------------------------------

/// The frozen binding captured at call creation (AIR-045).
pub(super) struct FrozenChatBinding {
    pub(super) record: ChatModelRecord,
    pub(super) route: FrozenRoute,
    pub(super) auth_plan: AuthPlan,
    pub(super) resource_owner: Option<Arc<dyn crate::codex_resources::SessionResourceOwner>>,
    pub(super) registration_gate: Arc<std::sync::Mutex<()>>,
}

pub(super) enum FrozenRoute {
    ChatApi {
        api_id: ApiId,
        entry: Option<ChatApiEntry>,
    },
    Provider(Result<Arc<dyn Provider>, ProviderError>),
}

pub(super) enum AuthPlan {
    Route {
        provider_id: String,
        resolver: Option<Arc<dyn AuthResolver>>,
        source: AuthProvenanceSource,
    },
    Injected(Box<ResolvedAuth>),
}

impl AuthPlan {
    pub(super) fn default_for(models: &Models, provider_id: &str) -> Self {
        let (resolver, source) = models.route_auth_parts(provider_id);
        Self::Route {
            provider_id: provider_id.to_owned(),
            resolver,
            source,
        }
    }
}

/// The consumer of one ordinary [`Models`] chat call or deferred fetch.
///
/// Construction freezes the owned input, registration and auth plan, then
/// schedules setup and source execution on the current Tokio runtime. No
/// consumer poll is needed for progress. Dropping this handle or its result
/// future does not cancel execution. Retain the request's cancellation token
/// or use [`abort`](Self::abort) for explicit cancellation.
///
/// Events, typed setup failures, buffering, panic and runtime-shutdown behavior
/// follow [`StartedChatStream`](crate::stream::StartedChatStream). Registration,
/// type and route failures still precede authentication. Scheduling does not
/// promise setup has already run when construction returns; the runtime must
/// keep running until completion. An unfinished call retains an unbounded event
/// queue until it is consumed, discarded by `result`, or dropped.
/// The first terminal is available to iteration and [`result`](Self::result)
/// while execution drains the source and settles request telemetry. Public
/// EOF for ordinary calls waits for that work. Deferred fetches finish public
/// iteration at the terminal. [`result_after_cleanup`](Self::result_after_cleanup)
/// joins cleanup in either case. Tail events cannot replace the first outcome.
pub struct ChatCall {
    execution: crate::stream::StartedChatStream,
}

fn chat_binding_telemetry_attributes(
    binding: &FrozenChatBinding,
    request: &Request,
) -> crate::telemetry::AiRequestAttributes {
    let api = match &binding.route {
        FrozenRoute::ChatApi { api_id, .. } => api_id.as_str().to_owned(),
        FrozenRoute::Provider(_) => binding
            .record
            .info()
            .api_id()
            .map_or(binding.record.wire_api().as_str(), ApiId::as_str)
            .to_owned(),
    };
    let mut attributes = crate::telemetry::AiRequestAttributes::new(
        binding.record.provider_id(),
        binding.record.model_id(),
        api,
    );
    if request.thinking.enabled
        && let Some(reasoning) = request.thinking.level.wire_name()
    {
        attributes = attributes.with_reasoning(reasoning);
    }
    if let Some(pricing) = binding.record.info().pricing.as_ref() {
        attributes = attributes.with_pricing(pricing.base);
    }
    attributes
}

impl ChatCall {
    pub(super) fn new(binding: FrozenChatBinding, request: Request, options: CallOptions) -> Self {
        // Capture caller intent before provider setup can normalize it. The
        // same span covers an unpolled call and early setup failures.
        let observer = crate::telemetry::SharedAiRequestObserver::start(
            request.telemetry_context.as_ref(),
            || chat_binding_telemetry_attributes(&binding, &request),
        );
        let progress = ProducerSnapshot::default();
        let driver = ChatCallDriver::new(
            binding,
            request,
            options,
            observer.clone(),
            progress.clone(),
        );
        Self {
            execution: crate::stream::StartedChatStream::spawn_with_delivery(
                driver,
                ChatCallDriver::result,
                progress,
                Some(observer),
                TerminalDelivery::ResultAtTerminal,
            ),
        }
    }

    pub(super) fn from_deferred(
        source: ChatStream,
        observer: crate::telemetry::SharedAiRequestObserver,
    ) -> Self {
        let progress = ProducerSnapshot::default();
        Self {
            execution: crate::stream::StartedChatStream::spawn_with_delivery(
                source.with_interrupted_progress(progress.clone()),
                ChatStream::result,
                progress,
                Some(observer),
                TerminalDelivery::EofAtTerminal,
            ),
        }
    }

    /// Take the already-started execution handle without resubmitting work.
    ///
    /// Partial consumption and the final outcome are preserved. This method
    /// does not require a current runtime; construction already scheduled work.
    pub fn start(self) -> crate::stream::StartedChatStream {
        self.execution
    }

    /// Discard queued events and await the first terminal outcome.
    ///
    /// Dropping this future does not cancel the request. No second request is
    /// made, including after partial or complete iteration.
    pub async fn result(self) -> Result<AssistantMessage, CallFailure> {
        self.execution.result().await
    }

    /// Discard queued events and await the outcome after this execution has
    /// released its source and settled request telemetry.
    pub async fn result_after_cleanup(self) -> Result<AssistantMessage, CallFailure> {
        self.execution.result_after_cleanup().await
    }

    /// Explicitly stop and join the execution task, preserving its observed
    /// partial or already-completed outcome. See
    /// [`StartedChatStream::abort`](crate::stream::StartedChatStream::abort)
    /// for provider-task cleanup limits and cancellation of this wait. When
    /// the request carries an explicit telemetry context, its observer
    /// is settled after Tokio confirms task
    /// cancellation, using the outcome returned by this method.
    pub async fn abort(&mut self) -> Result<AssistantMessage, CallFailure> {
        self.execution.abort().await
    }
}

impl Stream for ChatCall {
    type Item = Result<AssistantStreamEvent, CallFailure>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().execution).poll_next(cx)
    }
}

// The execution task owns setup and the canonical collector. Keeping this
// driver private prevents consumers from accidentally taking over execution.
struct ChatCallDriver {
    state: ChatCallState,
    observer: crate::telemetry::SharedAiRequestObserver,
}

struct ResourceApiStream {
    inner: EventStream,
    _resources: Option<crate::codex_resources::CallResourceLease>,
    _owner: Option<Arc<dyn crate::codex_resources::SessionResourceOwner>>,
}

impl Stream for ResourceApiStream {
    type Item = Result<AssistantStreamEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

enum ChatCallState {
    Starting(BoxFuture<'static, Result<ChatStream, CallFailure>>),
    Active(Box<ChatStream>),
    Failed(CallFailure),
}

impl ChatCallDriver {
    fn new(
        binding: FrozenChatBinding,
        request: Request,
        options: CallOptions,
        observer: crate::telemetry::SharedAiRequestObserver,
        progress: ProducerSnapshot,
    ) -> Self {
        Self {
            state: ChatCallState::Starting(Box::pin(materialize_chat_call(
                binding,
                request,
                options,
                observer.clone(),
                progress,
            ))),
            observer,
        }
    }

    /// Join the collector's terminal and source cleanup.
    pub async fn result(mut self) -> Result<AssistantMessage, CallFailure> {
        use futures_util::StreamExt as _;
        if matches!(self.state, ChatCallState::Starting(_)) {
            let _ = self.next().await;
        }
        match self.state {
            ChatCallState::Active(stream) => stream.result().await,
            ChatCallState::Failed(failure) => Err(failure),
            ChatCallState::Starting(_) => unreachable!("polled setup has resolved"),
        }
    }
}

impl Stream for ChatCallDriver {
    type Item = Result<AssistantStreamEvent, CallFailure>;

    #[inline]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                ChatCallState::Active(stream) => return Pin::new(stream.as_mut()).poll_next(cx),
                ChatCallState::Failed(_) => return Poll::Ready(None),
                ChatCallState::Starting(future) => match ready!(future.as_mut().poll(cx)) {
                    Ok(stream) => this.state = ChatCallState::Active(Box::new(stream)),
                    Err(failure) => {
                        this.observer.on_delivery(Err(&failure));
                        this.observer.finish(Some(failure.message()));
                        this.state = ChatCallState::Failed(failure.clone());
                        return Poll::Ready(Some(Err(failure)));
                    }
                },
            }
        }
    }
}

/// Setup for one independently scheduled call: canonical identity from the frozen record,
/// pre-auth route/type checks, the shared compiler, the shared auth
/// resolution (or the injected auth), and one dispatch through the captured
/// adapter/provider into the shared [`ChatStream`] collector.
async fn materialize_chat_call(
    binding: FrozenChatBinding,
    mut request: Request,
    options: CallOptions,
    observer: crate::telemetry::SharedAiRequestObserver,
    progress: ProducerSnapshot,
) -> Result<ChatStream, CallFailure> {
    let setup_failure = |cause| CallFailure::from_setup(&binding.record, cause);
    let setup_config_failure = |message| setup_failure(setup_config_error(message));
    if request.cancel.is_cancelled() {
        return Err(setup_failure(ProviderError::Cancelled));
    }
    if let FrozenRoute::ChatApi { api_id, .. } = &binding.route
        && let Some(expected) = binding.record.info().api_id()
        && expected != api_id
    {
        return Err(setup_config_failure(format!(
            "native options for chat api '{}' do not match the record's api '{}'",
            api_id.as_str(),
            expected.as_str(),
        )));
    }
    if let (FrozenRoute::Provider(Ok(provider)), CallOptions::Simple(options)) =
        (&binding.route, &options)
    {
        super::normalize_simple_request(
            provider.as_ref(),
            binding.record.info(),
            &mut request,
            options,
        )
        .map_err(setup_failure)?;
    }

    // Freeze call-owned state after the provider's mutable request hook.
    request.model = binding.record.spec();
    request.callbacks = request.callbacks.for_call();
    if matches!(binding.auth_plan, AuthPlan::Route { .. }) {
        request
            .callbacks
            .mark_resolver_backed_chat(binding.record.provider_id());
    }
    let resources = {
        let _registration = binding.registration_gate.lock().unwrap();
        binding
            .resource_owner
            .as_ref()
            .and_then(|owner| owner.register_call(&request))
    };
    request.cancel = resources
        .as_ref()
        .map_or_else(|| request.cancel.child_token(), |lease| lease.token());
    if request.cancel.is_cancelled() {
        return Err(setup_failure(ProviderError::Cancelled));
    }

    let (event_stream, projection) = match binding.route {
        FrozenRoute::ChatApi { api_id, entry } => {
            let Some(entry) = entry else {
                return Err(setup_config_failure(format!(
                    "chat api '{}' is not registered for provider '{}'",
                    api_id.as_str(),
                    binding.record.provider_id()
                )));
            };
            let CallOptions::Native { type_id, value } = options else {
                unreachable!("simple entries dispatch through provider routes")
            };
            if type_id != entry.options_type {
                return Err(setup_config_failure(format!(
                    "native options type does not match the registered chat api '{}'",
                    api_id.as_str()
                )));
            }
            if binding.record.info().api_id().is_some() && entry.wire != binding.record.wire_api() {
                return Err(setup_config_failure(format!(
                    "chat api '{}' does not support the record's wire '{}'",
                    api_id.as_str(),
                    binding.record.wire_api(),
                )));
            }
            crate::provider::validate_request_structure_for_model(
                binding.record.provider_id(),
                Some(binding.record.info()),
                &request,
            )
            .map_err(setup_failure)?;
            entry
                .dispatch
                .validate_native_erased(binding.record.info(), &request, value.as_ref())
                .map_err(setup_failure)?;
            let projection = crate::transcript::compile_request_projection(
                &request,
                binding.record.provider_id(),
                Some(binding.record.info()),
                binding.record.wire_api(),
            )
            .map_err(setup_failure)?
            .facts;
            let auth =
                resolve_binding_auth(&binding.auth_plan, binding.record.info(), &mut request)
                    .await
                    .map_err(|cause| setup_failure(cause).with_projection(&projection))?;
            let retained_resources = resources.clone();
            let stream = entry.dispatch.stream_prepared_erased(
                binding.record.info().clone(),
                request,
                value,
                auth,
                resources,
            );
            (
                Box::pin(ResourceApiStream {
                    inner: stream,
                    _resources: retained_resources,
                    _owner: binding.resource_owner,
                }) as EventStream,
                projection,
            )
        }
        FrozenRoute::Provider(provider) => {
            let provider = provider.map_err(setup_failure)?;
            let CallOptions::Simple(simple_options) = options else {
                unreachable!("native entries dispatch through chat APIs")
            };
            compile_prepared_request(provider.as_ref(), binding.record.info(), &mut request)
                .map_err(setup_failure)?;
            let projection = crate::transcript::compile_request_projection(
                &request,
                binding.record.provider_id(),
                Some(binding.record.info()),
                binding.record.wire_api(),
            )
            .map_err(setup_failure)?
            .facts;
            let mut auth =
                resolve_binding_auth(&binding.auth_plan, binding.record.info(), &mut request)
                    .await
                    .map_err(|cause| setup_failure(cause).with_projection(&projection))?;
            let mut selected_model = binding.record.info().clone();
            let provider = provider
                .prepare_model_call(&mut selected_model, &mut auth)
                .map_err(|cause| setup_failure(cause).with_projection(&projection))?
                .unwrap_or(provider);
            // Auth may select a different model or a different provider. Keep
            // the preparation check on that route when its inputs changed.
            let unmodified = provider.id() == binding.record.provider_id()
                && selected_model == *binding.record.info();
            (
                drive_resolved_call_registered(
                    provider,
                    request,
                    auth,
                    resources,
                    binding.resource_owner,
                    Some(PreparedSelection {
                        model: selected_model,
                        options: simple_options,
                        projection: unmodified.then(|| projection.clone()),
                    }),
                )
                .await,
                projection,
            )
        }
    };
    Ok(ChatStream::with_shared_telemetry(event_stream, observer)
        .with_call_projection(projection)
        .with_interrupted_progress(progress)
        .with_requested_record(&binding.record))
}

async fn resolve_binding_auth(
    plan: &AuthPlan,
    model: &ModelInfo,
    request: &mut Request,
) -> Result<ResolvedAuth, ProviderError> {
    match plan {
        AuthPlan::Injected(auth) => Ok((**auth).clone()),
        AuthPlan::Route {
            provider_id,
            resolver: None,
            ..
        } => Err(setup_config_error(format!(
            "provider '{provider_id}' has no dispatchable route"
        ))),
        AuthPlan::Route {
            resolver: Some(resolver),
            source,
            ..
        } => resolve_route_auth(resolver, source.clone(), model, request)
            .await
            .map_err(models_error_cause),
    }
}

impl Models {
    fn provider_binding(&self, record: &ChatModelRecord) -> FrozenChatBinding {
        let route = self.chat_provider_route(record.provider_id(), record.info());
        FrozenChatBinding {
            record: record.clone(),
            registration_gate: self.registry.registration_gate.clone(),
            resource_owner: route
                .as_ref()
                .ok()
                .and_then(|route| route.resource_owner.clone()),
            route: FrozenRoute::Provider(route.map(|route| route.provider)),
            auth_plan: AuthPlan::default_for(self, record.provider_id()),
        }
    }

    /// Native entry: start one chat call with the adapter's typed options.
    ///
    /// Construction captures the owned input, the caller's complete record,
    /// and the adapter registered for the record's provider and the options'
    /// exact [`ApiId`], then
    /// schedules setup and execution independently of consumption. Type/provider/
    /// registration problems surface as one typed [`CallFailure`] before auth.
    /// A record with an explicit API ID must match the options' ID and the
    /// registered adapter's wire.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime. See [`ChatCall`] for lifecycle and buffering.
    pub fn stream<O: Send + 'static>(
        &self,
        record: ChatModelRecord,
        mut request: Request,
        options: NativeOptions<O>,
    ) -> ChatCall {
        self.apply_chat_identity(&mut request);
        let auth_plan = AuthPlan::default_for(self, record.provider_id());
        let binding = self.chat_api_binding(&record, &options, auth_plan);
        ChatCall::new(binding, request, options.into_call_options())
    }

    /// Schedule a native call and return a waiter for its single final outcome.
    /// Execution begins independently of polling or retaining that waiter.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime, just like [`stream`](Self::stream).
    pub fn complete<O: Send + 'static>(
        &self,
        record: ChatModelRecord,
        request: Request,
        options: NativeOptions<O>,
    ) -> impl Future<Output = Result<AssistantMessage, CallFailure>> + Send + 'static + use<O> {
        self.stream(record, request, options).result()
    }

    /// Neutral entry: start one chat call with common options only.
    ///
    /// Dispatches through the record's provider route. An explicit
    /// [`ApiId`] selects the matching typed adapter before authentication.
    /// The adapter maps common options through its `simple_options` mapping.
    /// `Some` fields in `options` override the corresponding request fields
    /// before the shared compiler runs. The request span captures the
    /// caller's requested reasoning level. Provider normalization runs in
    /// scheduled setup after the initial cancellation and option checks.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime, just like [`stream`](Self::stream).
    pub fn stream_simple(
        &self,
        record: ChatModelRecord,
        mut request: Request,
        options: SimpleOptions,
    ) -> ChatCall {
        self.apply_chat_identity(&mut request);
        options.apply(&mut request);
        let binding = self.provider_binding(&record);
        ChatCall::new(binding, request, CallOptions::Simple(options))
    }

    /// Schedule a neutral call and return a waiter for its single final outcome.
    /// Execution begins independently of polling or retaining that waiter.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime, just like [`stream_simple`](Self::stream_simple).
    pub fn complete_simple(
        &self,
        record: ChatModelRecord,
        request: Request,
        options: SimpleOptions,
    ) -> impl Future<Output = Result<AssistantMessage, CallFailure>> + Send + 'static + use<> {
        self.stream_simple(record, request, options).result()
    }

    /// Direct entry: one chat call on a registered adapter with injected,
    /// already-resolved authentication.
    ///
    /// The driver never consults its own resolvers for this call; the injected
    /// [`ResolvedAuth`] is frozen at construction exactly like the rest of the
    /// binding. Execution is scheduled independently of consumption.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime, just like [`stream`](Self::stream).
    pub fn stream_direct<O: Send + 'static>(
        &self,
        record: ChatModelRecord,
        mut request: Request,
        options: NativeOptions<O>,
        auth: ResolvedAuth,
    ) -> ChatCall {
        self.apply_chat_identity(&mut request);
        let binding = self.chat_api_binding(&record, &options, AuthPlan::Injected(Box::new(auth)));
        ChatCall::new(binding, request, options.into_call_options())
    }

    /// Freeze the owned call and injected authentication, schedule execution,
    /// and return a waiter for the single final outcome. Dropping this waiter
    /// does not cancel execution.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime, just like [`stream_direct`](Self::stream_direct).
    pub fn complete_direct<O: Send + 'static>(
        &self,
        record: ChatModelRecord,
        request: Request,
        options: NativeOptions<O>,
        auth: ResolvedAuth,
    ) -> impl Future<Output = Result<AssistantMessage, CallFailure>> + Send + 'static + use<O> {
        self.stream_direct(record, request, options, auth).result()
    }

    fn chat_api_binding<O: Send + 'static>(
        &self,
        record: &ChatModelRecord,
        options: &NativeOptions<O>,
        auth_plan: AuthPlan,
    ) -> FrozenChatBinding {
        let registration = self
            .operation_owner
            .chat_apis
            .get(record.provider_id())
            .and_then(|apis| apis.get(options.api_id()));
        let resource_owner = registration.and_then(|entry| entry.resource_owner.clone());
        let entry = registration.map(|registration| ChatApiEntry {
            options_type: registration.options_type,
            dispatch: Arc::clone(&registration.dispatch),
            wire: registration.wire,
        });
        FrozenChatBinding {
            record: record.clone(),
            registration_gate: self.registry.registration_gate.clone(),
            resource_owner,
            route: FrozenRoute::ChatApi {
                api_id: options.api_id().clone(),
                entry,
            },
            auth_plan,
        }
    }
}
