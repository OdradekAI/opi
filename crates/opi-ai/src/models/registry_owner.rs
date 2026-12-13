//! Registry and session-resource ownership for the [`Models`](crate::models::Models) facade.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use super::ProviderRegistry;
use super::auth_owner::BuiltinAuthCache;
use super::*;
use crate::codex_resources::SessionResourceOwner;

type ResourceOwner = Arc<dyn SessionResourceOwner>;

/// Registry and resource-lifetime owner behind the public [`Models`] facade.
///
/// Provider lookup, registration serialization and session-resource
/// namespaces change together, so they stay behind one private owner instead
/// of being scattered across the facade's auth and catalog state.
pub(crate) struct RegistryOwner {
    pub(crate) registry: ProviderRegistry,
    pub(crate) resource_owners: HashMap<String, ResourceOwner>,
    all_resource_owners: Arc<std::sync::Mutex<Vec<ResourceOwner>>>,
    pub(crate) registration_gate: Arc<std::sync::Mutex<()>>,
}

impl RegistryOwner {
    pub(crate) fn new(registry: ProviderRegistry) -> Self {
        let resource_owners: HashMap<_, _> = registry
            .providers()
            .iter()
            .filter_map(|provider| {
                provider
                    .session_resources()
                    .map(|owner| (provider.id().to_owned(), owner.new_namespace()))
            })
            .collect();
        let mut owners = Vec::new();
        for owner in resource_owners.values() {
            remember_owner(&mut owners, owner);
        }
        let all_resource_owners = Arc::new(std::sync::Mutex::new(owners));
        Self {
            registry,
            resource_owners,
            all_resource_owners,
            registration_gate: Arc::default(),
        }
    }

    pub(super) fn prune_resource_owners(&self) {
        prune_retired(
            &mut self.all_resource_owners.lock().unwrap(),
            &HashSet::new(),
        );
    }
}

fn remember_owner(owners: &mut Vec<ResourceOwner>, owner: &ResourceOwner) {
    if !owners.iter().any(|existing| Arc::ptr_eq(existing, owner)) {
        owners.push(owner.clone());
    }
}

fn owner_address(owner: &ResourceOwner) -> usize {
    Arc::as_ptr(owner).cast::<()>() as usize
}

fn prune_retired(owners: &mut Vec<ResourceOwner>, confirmed: &HashSet<usize>) {
    // A live route, typed alias or captured call keeps its own strong reference.
    // The ledger is the only reference to a detached revision awaiting cleanup.
    owners.retain(|owner| {
        Arc::strong_count(owner) > 1
            || (!confirmed.contains(&owner_address(owner)) && owner.has_cleanup_work())
    });
    if owners.capacity() > owners.len().max(8) * 2 {
        owners.shrink_to_fit();
    }
}

pub(super) struct ChatProviderRoute {
    pub(super) provider: Arc<dyn Provider>,
    pub(super) resource_owner: Option<Arc<dyn crate::codex_resources::SessionResourceOwner>>,
}

impl Models {
    pub(super) fn active_chat_api(
        &self,
        provider: &Arc<dyn Provider>,
    ) -> Option<&super::registration::ChatApiRegistration> {
        let apis = self.operation_owner.chat_apis.get(provider.id())?;
        let current = Arc::downgrade(provider);
        apis.values()
            .find(|entry| entry.catalog_route.ptr_eq(&current))
    }

    /// A separately registered provider owns its own wire routing. When the
    /// active route was installed by a typed registration, bind the matching
    /// adapter revision and its resource namespace together.
    pub(super) fn chat_provider_route(
        &self,
        provider_id: &str,
        model: &ModelInfo,
    ) -> Result<ChatProviderRoute, ProviderError> {
        let provider = self
            .registry
            .registry
            .get_provider_arc(provider_id)
            .ok_or_else(|| setup_config_error(format!("unknown provider: {provider_id}")))?;
        let active = self.active_chat_api(&provider);
        let wire = model.wire_api;
        if let Some(api_id) = model.api_id() {
            let entry = active
                .and_then(|_| self.operation_owner.chat_apis[provider_id].get(api_id))
                .filter(|entry| entry.wire == wire)
                .ok_or_else(|| {
                    setup_config_error(format!(
                        "provider '{provider_id}' has no chat api '{}' for wire '{wire}'",
                        api_id.as_str(),
                    ))
                })?;
            return Ok(ChatProviderRoute {
                provider: entry.route.clone(),
                resource_owner: entry.resource_owner.clone(),
            });
        }
        if active.is_some_and(|entry| entry.wire != wire) {
            let entry = self.operation_owner.chat_apis[provider_id]
                .get(&crate::types::ApiId::new(wire.as_str()))
                .filter(|entry| entry.wire == wire)
                .ok_or_else(|| {
                    setup_config_error(format!(
                        "provider '{provider_id}' has no chat api for wire '{wire}'"
                    ))
                })?;
            return Ok(ChatProviderRoute {
                provider: entry.route.clone(),
                resource_owner: entry.resource_owner.clone(),
            });
        }
        Ok(ChatProviderRoute {
            provider,
            resource_owner: self.registry.resource_owners.get(provider_id).cloned(),
        })
    }

    /// Sync lookup of one owned catalog record (`provider`, bare model id).
    ///
    /// Returns a clone of the resolved record across the registry's override,
    /// dynamic-catalog and built-in layers. Typed custom records appear when
    /// explicitly published with [`Self::register_chat_api_route`].
    pub fn get_model(&self, provider: &str, id: &str) -> Option<ModelInfo> {
        let spec = format!("{provider}:{id}");
        self.registry
            .registry
            .resolve(&spec)
            .ok()
            .map(|(_, model)| model.clone())
    }

    pub(crate) fn replace_resource_owner(&mut self, provider: &str, owner: Option<ResourceOwner>) {
        self.registry.resource_owners.remove(provider);
        if let Some(owner) = owner {
            // Earlier revisions stay reachable by cleanup and owned calls.
            remember_owner(
                &mut self.registry.all_resource_owners.lock().unwrap(),
                &owner,
            );
            self.registry
                .resource_owners
                .insert(provider.to_owned(), owner);
        }
    }

    /// Access the underlying registry (for `--list-models`, overrides, etc.).
    pub fn registry(&self) -> &ProviderRegistry {
        &self.registry.registry
    }

    /// Return sorted registered provider ids.
    pub fn provider_ids(&self) -> Vec<&str> {
        let mut ids: BTreeSet<&str> = self.registry.registry.provider_ids().into_iter().collect();
        ids.extend(self.operation_owner.chat_apis.keys().map(String::as_str));
        ids.extend(
            self.operation_owner
                .image_apis
                .values()
                .map(|entry| entry.provider_id.as_str()),
        );
        ids.extend(
            self.operation_owner
                .classifier_apis
                .values()
                .map(|entry| entry.provider_id.as_str()),
        );
        ids.extend(
            self.operation_owner
                .deferred_apis
                .values()
                .map(|entry| entry.provider_id.as_str()),
        );
        ids.into_iter().collect()
    }

    /// Remove one live model-provider's registrations without touching shared
    /// stores or cancelling calls that already captured an adapter revision.
    /// Unknown IDs leave every binding unchanged, including auth-only flows.
    pub fn delete_provider(&mut self, provider: &str) -> bool {
        if !self.provider_ids().contains(&provider) {
            return false;
        }
        self.registry.registry.remove_provider(provider);
        self.clear_catalog_entry(provider);
        self.registry.resource_owners.remove(provider);
        self.auth_owner.auth.remove(provider);
        self.compat.remove(provider);
        self.auth_owner.probed.remove(provider);
        self.auth_owner.resolvers.remove(provider);
        self.auth_owner.sources.remove(provider);
        self.auth_owner.oauth_routes.remove(provider);
        self.auth_owner.oauth_flows.remove(provider);
        #[cfg(feature = "builtins")]
        self.auth_owner.builtin_default_oauth.remove(provider);
        self.auth_owner.builtin_auth_factories.remove(provider);
        self.auth_owner.builtin_auth_checks.remove(provider);
        self.auth_owner.builtin_default_auth.remove(provider);
        self.operation_owner.chat_apis.remove(provider);
        self.operation_owner
            .image_apis
            .retain(|_, entry| entry.provider_id != provider);
        self.operation_owner
            .classifier_apis
            .retain(|_, entry| entry.provider_id != provider);
        self.operation_owner
            .deferred_apis
            .retain(|_, entry| entry.provider_id != provider);
        self.registry.prune_resource_owners();
        true
    }

    /// Remove all live model-provider registrations. Auth-only flows, shared
    /// stores and captured calls retain their existing ownership.
    pub fn clear_providers(&mut self) {
        let ids: Vec<_> = self.provider_ids().into_iter().map(str::to_owned).collect();
        for id in ids {
            self.delete_provider(&id);
        }
    }

    /// Last-known chat records for the selected active provider, or all active
    /// providers. This performs no authentication or source work.
    pub fn get_models(&self, provider: Option<&str>) -> Vec<ModelInfo> {
        self.registry
            .registry
            .all_models()
            .into_iter()
            .filter(|(owner, _)| {
                provider.is_none_or(|wanted| wanted == *owner)
                    && self.registry.registry.get_provider(owner).is_some()
            })
            .map(|(_, model)| model.clone())
            .collect()
    }

    /// Read one last-known record of exactly the requested operation.
    pub fn get_model_of_type(
        &self,
        operation: crate::catalog::CatalogOperation,
        provider: &str,
        id: &str,
    ) -> Option<crate::catalog::CatalogRecord> {
        self.get_models_of_type(operation, Some(provider))
            .into_iter()
            .find(|record| record.id() == id)
    }

    /// Read last-known operation-qualified records without source work. A
    /// present empty dynamic catalog is authoritative and suppresses fallback.
    pub fn get_models_of_type(
        &self,
        operation: crate::catalog::CatalogOperation,
        provider: Option<&str>,
    ) -> Vec<crate::catalog::CatalogRecord> {
        use crate::catalog::{CatalogOperation, CatalogRecord};
        if operation == CatalogOperation::Chat {
            return self
                .get_models(provider)
                .into_iter()
                .map(CatalogRecord::from)
                .collect();
        }
        let mut records = Vec::new();
        for owner in self
            .provider_ids()
            .into_iter()
            .filter(|owner| provider.is_none_or(|wanted| wanted == *owner))
        {
            if let Some(entry) = self.catalog_owner.dynamic_catalogs.get(owner) {
                records.extend(
                    entry
                        .models
                        .iter()
                        .filter(|record| {
                            record.operation() == operation
                                && self.catalog_record_registered(owner, record)
                        })
                        .cloned(),
                );
            } else {
                match operation {
                    CatalogOperation::Image => {
                        for ((id, api), registration) in &self.operation_owner.image_apis {
                            if id == owner {
                                records.extend(
                                    registration
                                        .records
                                        .iter()
                                        .filter(|record| {
                                            record.provider_id == owner && &record.api == api
                                        })
                                        .cloned()
                                        .map(CatalogRecord::Image),
                                );
                            }
                        }
                    }
                    CatalogOperation::Classifier => {
                        for ((id, api), registration) in &self.operation_owner.classifier_apis {
                            if id == owner {
                                records.extend(
                                    registration
                                        .records
                                        .iter()
                                        .filter(|record| {
                                            record.provider_id == owner && &record.api == api
                                        })
                                        .cloned()
                                        .map(CatalogRecord::Classifier),
                                );
                            }
                        }
                    }
                    CatalogOperation::Chat => unreachable!(),
                }
            }
        }
        records
    }

    /// Read all three operation kinds; equal bare IDs in different operations
    /// remain separate records.
    pub fn get_all_models(&self, provider: Option<&str>) -> Vec<crate::catalog::CatalogRecord> {
        use crate::catalog::CatalogOperation;
        [
            CatalogOperation::Chat,
            CatalogOperation::Image,
            CatalogOperation::Classifier,
        ]
        .into_iter()
        .flat_map(|operation| self.get_models_of_type(operation, provider))
        .collect()
    }

    /// Check configuration for the requested operation without resolving
    /// generation credentials or refreshing builtin sources.
    pub async fn get_available_of_type(
        &self,
        operation: crate::catalog::CatalogOperation,
        provider: Option<&str>,
    ) -> Result<Vec<crate::catalog::CatalogRecord>, ModelsError> {
        self.available_of_type(operation, provider, &mut BuiltinAuthCache::new())
            .await
    }

    async fn available_of_type(
        &self,
        operation: crate::catalog::CatalogOperation,
        provider: Option<&str>,
        cache: &mut BuiltinAuthCache,
    ) -> Result<Vec<crate::catalog::CatalogRecord>, ModelsError> {
        use crate::catalog::{CatalogOperation, CatalogRecord};
        match operation {
            CatalogOperation::Chat => Ok(self
                .available_chat(provider, cache)
                .await?
                .into_iter()
                .map(|(_, model)| CatalogRecord::from(model))
                .collect()),
            CatalogOperation::Classifier => Ok(self
                .available_classifiers(provider, cache)
                .await?
                .into_iter()
                .map(CatalogRecord::Classifier)
                .collect()),
            CatalogOperation::Image => {
                let mut records = Vec::new();
                for ((owner, api), registration) in &self.operation_owner.image_apis {
                    if provider.is_some_and(|wanted| wanted != owner) {
                        continue;
                    }
                    let available = if let Some(check) = registration
                        .builtin_auth
                        .then(|| self.auth_owner.builtin_auth_checks.get(owner))
                        .flatten()
                    {
                        AuthOwner::check_builtin_cached(cache, owner, check)
                            .await?
                            .is_some_and(|status| !status.responses_only)
                    } else {
                        match registration.resolver.check_configuration() {
                            Some(check) => {
                                check.await.map_err(|error| ModelsError::AuthResolution {
                                    provider: owner.clone(),
                                    error: Box::new(error),
                                })?
                            }
                            None => true,
                        }
                    };
                    if available {
                        records.extend(self.get_models_of_type(CatalogOperation::Image, Some(owner)).into_iter().filter(|record| matches!(record, CatalogRecord::Image(model) if &model.api == api)));
                    }
                }
                Ok(records)
            }
        }
    }

    /// Check all operation-specific registration configurations. Each
    /// builtin provider uses one credential snapshot across operations.
    pub async fn get_all_available(
        &self,
        provider: Option<&str>,
    ) -> Result<Vec<crate::catalog::CatalogRecord>, ModelsError> {
        use crate::catalog::CatalogOperation;
        let mut records = Vec::new();
        let mut cache = BuiltinAuthCache::new();
        for operation in [
            CatalogOperation::Chat,
            CatalogOperation::Image,
            CatalogOperation::Classifier,
        ] {
            records.extend(
                self.available_of_type(operation, provider, &mut cache)
                    .await?,
            );
        }
        Ok(records)
    }

    /// Resolve a `provider:model` spec into provider reference + model info.
    pub fn resolve(&self, spec: &str) -> Result<(&dyn Provider, &ModelInfo), RegistryError> {
        self.registry.registry.resolve(spec)
    }

    /// Validate that `spec` resolves to a provider/model route backed by a live
    /// authentication resolver, without performing authentication I/O.
    pub fn validate_dispatchable_route(&self, spec: &str) -> Result<(), ModelsError> {
        let (provider, _) = self.registry.registry.resolve(spec)?;
        let provider_id = provider.id();
        if !self.auth_owner.resolvers.contains_key(provider_id) {
            return Err(ModelsError::RouteNotDispatchable {
                provider: provider_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Query capabilities for a `provider:model` spec.
    pub fn capabilities(&self, spec: &str) -> Result<ModelCapabilities, RegistryError> {
        self.registry.registry.capabilities(spec)
    }

    /// Clear remembered strict-tool limits, Anthropic Messages threads and
    /// registered Faux prompts. Release the session-scoped connection
    /// resources owned by this `Models` instance.
    ///
    /// - `Some(nonempty id)` forgets that exact session's limit, thread and prompt
    ///   and cancels its owned connection work.
    /// - `None` forgets all limits, threads and prompts and cancels all owned
    ///   connection work, including sessionless generations.
    /// - `Some("")` fails as
    ///   [`CleanupError::EmptySessionId`](crate::codex_resources::CleanupError::EmptySessionId)
    ///   with zero effects.
    ///
    /// Anthropic and Bedrock share the limits across instances in this process.
    /// Cleanup forgets existing limit records. A surviving request can write
    /// its session's record when it receives a later qualifying rejection.
    /// Anthropic instances share their remembered thread state. Faux prompts
    /// are shared by registrations of the same provider handle. The report
    /// counts confirmed connection effects.
    /// A replaced registration remains eligible while an existing route,
    /// captured call, or unconfirmed cleanup holds its namespace.
    /// Confirmed whole-collection cleanup releases detached namespaces.
    /// The returned barrier waits for the cancelled calls' local owned
    /// exits and the bounded connection closes; one owner's failure never
    /// aborts the remaining release — unconfirmed effects are aggregated
    /// into the returned report. Caller parent tokens, external cancel
    /// owners, credentials and catalogs are never touched.
    pub fn cleanup_session_resources(
        &self,
        session: Option<&str>,
    ) -> impl Future<
        Output = Result<
            crate::codex_resources::CleanupReport,
            crate::codex_resources::CleanupError,
        >,
    >
    + Send
    + 'static
    + use<> {
        let session = session.map(str::to_owned);
        let resource_owners = self.registry.all_resource_owners.clone();
        let registration_gate = self.registry.registration_gate.clone();
        async move {
            if session.as_deref() == Some("") {
                return Err(crate::codex_resources::CleanupError::EmptySessionId);
            }
            // Every owner's cutoff is established on this Future's first poll,
            // before awaiting any one owner's releases.
            let handles: Vec<_> = {
                // This lock also gates every Models first-poll registration.
                // All namespace cutoffs therefore precede any later generation,
                // even when calls are first-polled concurrently on other threads.
                let _registration = registration_gate.lock().unwrap();
                #[cfg(any(feature = "provider-anthropic", feature = "provider-bedrock"))]
                crate::api::strict_tool_limits::cleanup(session.as_deref());
                #[cfg(feature = "provider-anthropic")]
                crate::api::anthropic::threads::cleanup(session.as_deref());
                let mut owners = resource_owners.lock().unwrap();
                prune_retired(&mut owners, &HashSet::new());
                owners
                    .iter()
                    .map(|owner| {
                        let detached = session.is_none() && Arc::strong_count(owner) == 1;
                        (
                            owner.cleanup_session_resources(session.as_deref()),
                            detached.then(|| Arc::downgrade(owner)),
                        )
                    })
                    .collect()
            };
            let mut report = crate::codex_resources::CleanupReport::default();
            let mut confirmed: Vec<Weak<dyn SessionResourceOwner>> = Vec::new();
            for (handle, detached) in handles {
                match handle.resolve().await {
                    Ok(effects) => {
                        if effects.unconfirmed_effects.is_empty() {
                            confirmed.extend(detached);
                        }
                        report.merge(effects);
                    }
                    Err(crate::codex_resources::CleanupError::Incomplete { report: effects }) => {
                        report.merge(effects)
                    }
                    Err(crate::codex_resources::CleanupError::EmptySessionId) => {
                        report
                            .unconfirmed_effects
                            .push("a resource owner rejected the cleanup selector".into());
                    }
                }
            }
            // Keep weak identities through pruning so a revision installed
            // during the wait cannot reuse an acknowledged address.
            let acknowledged = confirmed
                .iter()
                .map(|id| id.as_ptr().cast::<()>() as usize)
                .collect();
            prune_retired(&mut resource_owners.lock().unwrap(), &acknowledged);
            if report.unconfirmed_effects.is_empty() {
                Ok(report)
            } else {
                Err(crate::codex_resources::CleanupError::Incomplete { report })
            }
        }
    }
}

#[cfg(test)]
mod resource_ownership_tests {
    use super::*;
    use crate::test_support::faux::FauxProvider;

    #[tokio::test]
    async fn repeated_faux_registrations_keep_only_live_namespaces() {
        let mut models = Models::new();
        let shared = FauxProvider::default();
        for _ in 0..10_000 {
            shared.register(&mut models).unwrap();
        }
        assert_eq!(models.registry.all_resource_owners.lock().unwrap().len(), 1);
        drop(shared);
        for _ in 0..10_000 {
            FauxProvider::default().register(&mut models).unwrap();
        }
        assert_eq!(models.registry.all_resource_owners.lock().unwrap().len(), 1);
        models.clear_providers();
        models.cleanup_session_resources(None).await.unwrap();
        assert!(
            models
                .registry
                .all_resource_owners
                .lock()
                .unwrap()
                .is_empty()
        );
    }
}
