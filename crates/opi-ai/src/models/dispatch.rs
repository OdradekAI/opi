//! Cross-owner request preparation for the [`Models`](crate::models::Models) facade.

use super::auth_owner::resolve_route_auth;
use super::*;

enum AcquisitionSelection {
    Provider,
    Exact(crate::retry::AcquisitionPolicy),
    RetryLimits {
        max_retries: u32,
        max_retry_delay_ms: Option<u64>,
    },
}

impl Models {
    /// Resolve one canonical `provider:model` route, validate the request,
    /// resolve authentication once, and freeze an opaque
    /// [`PreparedProviderCall`] (advanced entry) with the provider's
    /// resolved default acquisition policy.
    pub async fn prepare_call(
        &self,
        spec: &str,
        request: Request,
    ) -> Result<PreparedProviderCall, ModelsError> {
        self.prepare_call_inner(spec, request, AcquisitionSelection::Provider, None)
            .await
    }

    /// Resolve one canonical `provider:model` route, validate the request,
    /// resolve authentication once, and freeze an opaque
    /// [`PreparedProviderCall`] (advanced entry) with an explicit per-call
    /// acquisition policy.
    ///
    /// Sequential attempts from the prepared call reuse the same frozen route,
    /// request, and authentication without repeating preparation. Route lookup,
    /// capability/wire validation, and auth preparation each precede
    /// model-request dispatch in that order; a failure at any step returns a
    /// typed error without selecting another provider, model, wire, credential
    /// policy, or local implementation. Ordinary entries reuse this exact
    /// compiler and auth resolution through [`ChatCall`].
    /// Pi Messages preserves its source passthrough options. On other wires,
    /// an omitted output limit resolves to the selected registry model's output
    /// capacity before authentication. An enabled thinking budget must fit
    /// below that default limit. When fitting a ceiling into context, reserve
    /// the greater of 4,096 tokens and 15% of estimated input. If that leaves
    /// fewer than 32,768 tokens, reserve 4,096 and cap the available room at
    /// 32,768 tokens. Available room is at least one token.
    /// Thinking that no longer fits is reduced to leave 1,024 answer tokens
    /// where possible. Numeric Claude combines the answer ceiling and thinking
    /// budget before applying the model and remaining-context ceilings. The
    /// caller's request is not mutated.
    pub async fn prepare_call_with_policy(
        &self,
        spec: &str,
        request: Request,
        policy: crate::retry::AcquisitionPolicy,
    ) -> Result<PreparedProviderCall, ModelsError> {
        self.prepare_call_inner(spec, request, AcquisitionSelection::Exact(policy), None)
            .await
    }

    /// Prepare a neutral chat call for an explicit attempt scheduler.
    ///
    /// Resolves the registered route and applies the same option overrides
    /// and model-aware normalization as [Self::stream_simple] before
    /// authentication. Each attempt uses the frozen request and callbacks.
    /// The caller schedules retries admitted by the acquisition policy.
    pub async fn prepare_simple_call_with_policy(
        &self,
        spec: &str,
        request: Request,
        options: SimpleOptions,
        policy: crate::retry::AcquisitionPolicy,
    ) -> Result<PreparedProviderCall, ModelsError> {
        self.prepare_call_inner(
            spec,
            request,
            AcquisitionSelection::Exact(policy),
            Some(options),
        )
        .await
    }

    /// Prepare a neutral call with caller retry limits. Bedrock retains its
    /// resolved Smithy strategy and uses the smaller of the caller and provider
    /// limits. Other protocols use the caller's limit and the helper retry
    /// strategy. Each limit counts extra sends per payload variant.
    ///
    /// `max_retry_delay_ms` overrides the helper's bound on server retry hints.
    /// Smithy applies its own hint, backoff and capacity rules.
    pub async fn prepare_simple_call_with_retry_limits(
        &self,
        spec: &str,
        request: Request,
        options: SimpleOptions,
        max_retries: u32,
        max_retry_delay_ms: Option<u64>,
    ) -> Result<PreparedProviderCall, ModelsError> {
        self.prepare_call_inner(
            spec,
            request,
            AcquisitionSelection::RetryLimits {
                max_retries,
                max_retry_delay_ms,
            },
            Some(options),
        )
        .await
    }

    async fn prepare_call_inner(
        &self,
        spec: &str,
        mut request: Request,
        policy: AcquisitionSelection,
        simple_options: Option<SimpleOptions>,
    ) -> Result<PreparedProviderCall, ModelsError> {
        let (provider_ref, model) = self.registry.registry.resolve(spec)?;
        let provider_id = provider_ref.id().to_owned();
        let route = self.chat_provider_route(&provider_id, model)?;
        let provider = route.provider;
        let resource_owner = route.resource_owner;
        self.apply_chat_identity(&mut request);
        let model_id = model.id.clone();
        let wire_api = model.wire_api;
        if request.cancel.is_cancelled() {
            return Err(ModelsError::CallCancelled);
        }
        let canonical_request_model = format!("{provider_id}:{model_id}");
        if request.model != canonical_request_model {
            return Err(ModelsError::RequestRouteMismatch {
                request_model: request.model,
                route_provider: provider_id,
                route_model: model_id,
            });
        }
        if let Some(options) = &simple_options {
            options.apply(&mut request);
            normalize_simple_request(provider.as_ref(), model, &mut request, options)?;
            request.model = canonical_request_model;
        }
        request.callbacks = request.callbacks.for_call();
        request.callbacks.mark_resolver_backed_chat(&provider_id);
        let resources = {
            let _registration = self.registry.registration_gate.lock().unwrap();
            resource_owner
                .as_ref()
                .and_then(|owner| owner.register_call(&request))
        };
        request.cancel = resources
            .as_ref()
            .map_or_else(|| request.cancel.child_token(), |lease| lease.token());
        if request.cancel.is_cancelled() {
            return Err(ModelsError::CallCancelled);
        }
        compile_prepared_request(provider.as_ref(), model, &mut request)?;
        let resolver = self
            .auth_owner
            .resolvers
            .get(&provider_id)
            .ok_or_else(|| ModelsError::RouteNotDispatchable {
                provider: provider_id.clone(),
            })?
            .clone();
        let source = self
            .auth_owner
            .sources
            .get(&provider_id)
            .cloned()
            .unwrap_or(AuthProvenanceSource::Static);
        let projection = crate::transcript::compile_request_projection(
            &request,
            &provider_id,
            Some(model),
            model.wire_api,
        )?
        .facts;

        let mut auth = resolve_route_auth(&resolver, source, model, &mut request)
            .await
            .map_err(|error| {
                let call_cancelled = matches!(error, ModelsError::CallCancelled);
                let cause = models_error_cause(error).with_projection(&projection);
                ModelsError::Provider(if call_cancelled {
                    cause.with_call_cancellation()
                } else {
                    cause
                })
            })?;
        let resolved_policy = || async {
            resolve_call_acquisition_policy(provider.as_ref(), &auth, &request.cancel, &projection)
                .await
                .map_err(ModelsError::Provider)
        };
        let policy = match policy {
            AcquisitionSelection::Exact(policy) => policy,
            AcquisitionSelection::Provider => resolved_policy().await?,
            AcquisitionSelection::RetryLimits {
                max_retries,
                max_retry_delay_ms,
            } => {
                let mut policy = if wire_api == crate::model_info::WireApi::BedrockConverseStream {
                    resolved_policy().await?
                } else {
                    crate::retry::AcquisitionPolicy::with_max_retries(max_retries)
                };
                if let crate::retry::RetrySourcePolicy::Smithy(smithy) = &mut policy.source {
                    smithy.max_attempts = smithy.max_attempts.min(max_retries.saturating_add(1));
                    policy.max_retries = smithy.max_attempts.saturating_sub(1);
                } else {
                    policy.max_retries = max_retries;
                }
                if let Some(delay) = max_retry_delay_ms {
                    policy.max_retry_delay_ms = delay;
                }
                policy
            }
        };
        let mut selected_model = model.clone();
        let provider = provider
            .prepare_model_call(&mut selected_model, &mut auth)
            .map_err(|error| ModelsError::Provider(error.with_projection(&projection)))?
            .unwrap_or(provider);
        let route = PreparedRoute {
            projection,
            provider_id,
            model_id,
            wire_api,
        };
        Ok(PreparedProviderCall::new(
            PreparedDispatch {
                operation: PreparedOperation::Chat(provider),
                selected_model: Some(Box::new(selected_model)),
                simple_options: simple_options.unwrap_or_default(),
            },
            request,
            auth,
            route,
            policy,
            resources,
            resource_owner,
        ))
    }
}
