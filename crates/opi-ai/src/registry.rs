//! Provider registry — resolves `provider:model` specs to provider + model info.
//!
//! Supports both built-in providers and custom providers registered at runtime
//! through [`ProviderRegistry::register_provider`]. Additional model metadata
//! can be layered onto existing providers via [`ProviderRegistry::register_model`].
//!
//! # Registration
//!
//! Custom providers implement the [`Provider`] trait
//! and are registered before agent startup. Provider breadth should arrive
//! through registration rather than core provider additions — the registry
//! is the single source of truth for provider and model resolution.
//!
//! Model overrides let you add fine-tuned or deployment-specific models to an
//! existing provider without implementing a new provider. Overrides take
//! precedence over the provider's own model list on name collision.
//!
//! # Capability Declaration
//!
//! Each model carries a [`ModelInfo`] struct that declares its capabilities:
//! context window size, max output tokens, image support, streaming support,
//! and thinking/reasoning support. These are queried via
//! [`ProviderRegistry::capabilities`] and used for request validation.
//!
//! Note: [`validate_request_capabilities`](crate::provider::validate_request_capabilities)
//! operates on a bare `&dyn Provider` reference and does not see the registry's
//! override layer. Callers that need override-aware capability checks should
//! use [`ProviderRegistry::capabilities`] instead.
//!
//! # Duplicate / Invalid Registration Behavior
//!
//! - **Providers**: registering a provider with the same id as an existing
//!   provider silently replaces it. An empty provider id returns
//!   [`RegistrationError::EmptyProviderId`].
//! - **Models**: registering a model override with the same `(provider_id,
//!   model_id)` pair as an existing override returns
//!   [`RegistrationError::DuplicateModel`]. Registering an override for a
//!   model that already exists in the provider's built-in list is allowed —
//!   the override shadows the built-in at resolve time. An empty model id
//!   returns [`RegistrationError::EmptyModelId`], and invalid metadata returns
//!   [`RegistrationError::InvalidModel`].
//!
//! # --list-models Integration
//!
//! [`ProviderRegistry::all_models`] returns all models across all providers
//! and the override layer in a deduplicated form (overrides replace built-ins
//! on collision). This method is designed for `--list-models` style
//! enumeration. Custom providers registered through extensions will appear
//! alongside built-in providers when the registry is used as the model source.
//!
//! # Streaming Contract
//!
//! Registered providers must implement [`Provider::stream_prepared`] returning an
//! [`EventStream`](crate::provider::EventStream). The registry does not
//! modify or wrap the stream — it passes the provider's stream through
//! directly on resolve. Extensions that provide custom providers must honor
//! the same streaming contract as built-in providers.
//!
//! # Unstable
//!
//! The registration API is part of the **unstable 0.x extension surface**.
//! Breaking changes may occur between minor versions without a major version
//! bump.

use std::collections::HashMap;
use std::sync::Arc;

use crate::model_info::ModelInfoError;
use crate::provider::{ModelInfo, Provider};

pub use crate::model_info::ModelCapabilities;

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Error type for registry operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    #[error("invalid model spec: {0}")]
    InvalidSpec(String),
    #[error("unknown provider: {0}")]
    UnknownProvider(String),
    #[error("unknown model '{model}' for provider '{provider}'")]
    UnknownModel { provider: String, model: String },
}

/// Error type for provider/model registration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RegistrationError {
    /// Provider id is empty.
    #[error("provider id cannot be empty")]
    EmptyProviderId,
    /// Model id is empty.
    #[error("model id cannot be empty for provider '{provider}'")]
    EmptyModelId { provider: String },
    /// Model with the same id already exists for this provider.
    #[error("model '{model}' already registered for provider '{provider}'")]
    DuplicateModel { provider: String, model: String },
    /// Model metadata failed validation.
    #[error("invalid model '{model}' for provider '{provider}': {source}")]
    InvalidModel {
        provider: String,
        model: String,
        #[source]
        source: ModelInfoError,
    },
    /// Chat API id is empty.
    #[error("chat api id cannot be empty")]
    EmptyApiId,
    /// An installation that must preserve existing routes found this deferred API in use.
    #[error("deferred API '{api}' is already registered for provider '{provider}'")]
    DeferredApiInUse { api: String, provider: String },
}

// ---------------------------------------------------------------------------
// ProviderRegistry
// ---------------------------------------------------------------------------

/// Registry of available providers, keyed by provider id.
///
/// Supports dynamic registration of custom providers and model overrides.
/// See the [module-level documentation](self) for registration semantics.
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn Provider>>,
    /// Supplementary model overrides keyed by `(provider_id, model_id)`.
    model_overrides: HashMap<(String, String), ModelInfo>,
    /// Per-provider dynamic catalogs populated by `Provider::refresh_models`.
    /// When present, the dynamic catalog replaces the provider's built-in
    /// model list for resolution and enumeration.
    dynamic_catalogs: HashMap<String, Vec<ModelInfo>>,
    // A session may install one acknowledged startup snapshot after the
    // registry is shared. Both generations remain valid for borrowed reads.
    startup_catalogs: std::sync::OnceLock<HashMap<String, Vec<ModelInfo>>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
            model_overrides: HashMap::new(),
            dynamic_catalogs: HashMap::new(),
            startup_catalogs: std::sync::OnceLock::new(),
        }
    }

    /// Register a custom provider. Replaces any existing provider with the same
    /// id and clears that provider's prior dynamic catalog snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`RegistrationError::EmptyProviderId`] if the provider id is
    /// empty.
    pub fn register_provider(
        &mut self,
        provider: Box<dyn Provider>,
    ) -> Result<(), RegistrationError> {
        self.register_provider_arc(Arc::from(provider))
    }

    pub(crate) fn register_provider_arc(
        &mut self,
        provider: Arc<dyn Provider>,
    ) -> Result<(), RegistrationError> {
        if provider.id().trim().is_empty() {
            return Err(RegistrationError::EmptyProviderId);
        }
        let id = provider.id().to_owned();
        self.providers.retain(|p| p.id() != id);
        self.dynamic_catalogs.remove(&id);
        if let Some(catalogs) = self.startup_catalogs.get_mut() {
            catalogs.remove(&id);
        }
        self.providers.push(provider);
        Ok(())
    }

    /// Register a model override for an existing or future provider.
    ///
    /// The model is stored in the registry's override layer and will be
    /// returned by [`resolve`](Self::resolve) when a matching spec is looked
    /// up. Override models take precedence over the provider's own model list.
    /// Registering an override for a model that already exists in the
    /// provider's own list is allowed — the override shadows the built-in.
    ///
    /// # Errors
    ///
    /// - [`RegistrationError::EmptyModelId`] if the model id is empty.
    /// - [`RegistrationError::InvalidModel`] if the model metadata is invalid.
    /// - [`RegistrationError::DuplicateModel`] if the same `(provider_id,
    ///   model_id)` pair already exists in the override layer.
    pub fn register_model(
        &mut self,
        provider_id: &str,
        model: ModelInfo,
    ) -> Result<(), RegistrationError> {
        if model.id.is_empty() {
            return Err(RegistrationError::EmptyModelId {
                provider: provider_id.to_owned(),
            });
        }
        let key = (provider_id.to_owned(), model.id.clone());

        // Check override layer for duplicates. Registering an override for a
        // model that already exists in the provider's own list is allowed —
        // the override takes precedence at resolve time.
        if self.model_overrides.contains_key(&key) {
            return Err(RegistrationError::DuplicateModel {
                provider: provider_id.to_owned(),
                model: model.id,
            });
        }

        model
            .validate()
            .map_err(|source| RegistrationError::InvalidModel {
                provider: provider_id.to_owned(),
                model: model.id.clone(),
                source,
            })?;
        self.model_overrides.insert(key, model);
        Ok(())
    }

    /// Return sorted list of registered provider ids.
    pub fn provider_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.providers.iter().map(|p| p.id()).collect();
        ids.sort();
        ids
    }

    /// Resolve a `provider:model` spec into provider reference + model info.
    ///
    /// Layering (first match wins):
    /// 1. Model overrides (registered via [`register_model`](Self::register_model)).
    /// 2. Dynamic catalog (populated by [`Provider::refresh_models`]).
    /// 3. The acknowledged session startup snapshot, or the provider's own models.
    pub fn resolve(&self, spec: &str) -> Result<(&dyn Provider, &ModelInfo), RegistryError> {
        let (provider_id, model_id) = parse_model_spec(spec)?;
        let provider = self
            .providers
            .iter()
            .find(|p| p.id() == provider_id)
            .ok_or_else(|| RegistryError::UnknownProvider(provider_id.to_owned()))?;

        // Check override layer first.
        let key = (provider_id.to_owned(), model_id.to_owned());
        if let Some(model) = self.model_overrides.get(&key) {
            return Ok((provider.as_ref(), model));
        }

        let model = self
            .catalog_models(provider.as_ref(), self.startup_catalogs.get())
            .iter()
            .find(|m| m.id == model_id)
            .ok_or_else(|| RegistryError::UnknownModel {
                provider: provider_id.to_owned(),
                model: model_id.to_owned(),
            })?;
        Ok((provider.as_ref(), model))
    }

    /// Query capabilities for a `provider:model` spec.
    pub fn capabilities(&self, spec: &str) -> Result<ModelCapabilities, RegistryError> {
        let (_, model) = self.resolve(spec)?;
        Ok(model.capabilities)
    }

    /// Get a provider by id.
    pub fn get_provider(&self, id: &str) -> Option<&dyn Provider> {
        self.providers
            .iter()
            .find(|p| p.id() == id)
            .map(|p| p.as_ref())
    }

    /// Get a shared (`Arc`) handle to a provider by id.
    ///
    /// Prepared calls need an owned provider handle that outlives the
    /// collection borrow; this clones the shared handle stored by the registry.
    pub fn get_provider_arc(&self, id: &str) -> Option<Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.id() == id).cloned()
    }

    pub(crate) fn remove_provider(&mut self, id: &str) {
        self.providers.retain(|provider| provider.id() != id);
        self.model_overrides
            .retain(|(provider, _), _| provider != id);
        self.dynamic_catalogs.remove(id);
        if let Some(catalogs) = self.startup_catalogs.get_mut() {
            catalogs.remove(id);
        }
    }

    /// All registered providers in registration order (task 20.17):
    /// session resource cleanup fans out across every provider's optional
    /// [`session_resources`](crate::provider::Provider::session_resources)
    /// surface.
    pub(crate) fn providers(&self) -> &[Arc<dyn Provider>] {
        &self.providers
    }

    /// Return all models across all providers and the override layer.
    ///
    /// Each entry is `(provider_id, &ModelInfo)`. Layering (first wins):
    /// 1. Model overrides shadow dynamic catalogs and built-in models.
    /// 2. Dynamic catalogs (from `refresh_models`) replace built-in models.
    /// 3. The acknowledged session startup snapshot, or the provider's own models.
    ///
    /// Useful for `--list-models` style enumeration.
    pub fn all_models(&self) -> Vec<(&str, &ModelInfo)> {
        let mut result = Vec::new();

        // Collect overridden model keys so we can skip shadowed entries.
        let overridden: Vec<(&String, &String)> = self
            .model_overrides
            .keys()
            .map(|(pid, mid)| (pid, mid))
            .collect();

        let startup = self.startup_catalogs.get();
        for provider in &self.providers {
            let pid = provider.id();

            for model in self.catalog_models(provider.as_ref(), startup) {
                if overridden.contains(&(&pid.to_owned(), &model.id)) {
                    continue; // override will be added below
                }
                result.push((pid, model));
            }
        }

        // Override models (supplement or shadow). HashMap iteration is
        // intentionally normalized so list-models/pickers stay deterministic
        // once overrides are present.
        let mut overrides = self.model_overrides.iter().collect::<Vec<_>>();
        overrides.sort_by(|((provider_a, model_a), _), ((provider_b, model_b), _)| {
            provider_a
                .cmp(provider_b)
                .then_with(|| model_a.cmp(model_b))
        });
        for ((provider_id, _model_id), model) in overrides {
            result.push((provider_id.as_str(), model));
        }

        result
    }

    fn catalog_models<'a>(
        &'a self,
        provider: &'a dyn Provider,
        startup: Option<&'a HashMap<String, Vec<ModelInfo>>>,
    ) -> &'a [ModelInfo] {
        self.dynamic_catalogs
            .get(provider.id())
            .or_else(|| startup.and_then(|catalogs| catalogs.get(provider.id())))
            .map_or_else(|| provider.models(), Vec::as_slice)
    }

    pub(crate) fn publish_startup_catalogs(
        &self,
        catalogs: HashMap<String, Vec<ModelInfo>>,
    ) -> bool {
        self.startup_catalogs.set(catalogs).is_ok()
    }

    /// Per-provider dynamic catalogs at the time of the call, cloned from the
    /// registry's current publication. Refresh merges over this snapshot so
    /// failed providers retain their prior data.
    pub fn dynamic_catalogs(&self) -> HashMap<String, Vec<ModelInfo>> {
        self.dynamic_catalogs.clone()
    }

    /// Replace the dynamic catalog for a single provider.
    pub fn set_dynamic_catalog(&mut self, provider_id: &str, models: Vec<ModelInfo>) {
        self.dynamic_catalogs.insert(provider_id.to_owned(), models);
    }

    pub(crate) fn remove_dynamic_catalog(&mut self, provider_id: &str) {
        self.dynamic_catalogs.remove(provider_id);
    }

    /// Atomically replace all dynamic catalogs.
    ///
    /// Clears existing catalogs and installs `catalogs` as the new set.
    /// Used by [`crate::Models::refresh`] to apply acknowledged snapshots.
    pub fn replace_all_dynamic_catalogs(&mut self, catalogs: HashMap<String, Vec<ModelInfo>>) {
        self.dynamic_catalogs = catalogs;
    }

    /// Clear all dynamic catalogs (rollback on refresh error).
    pub fn clear_dynamic_catalogs(&mut self) {
        self.dynamic_catalogs.clear();
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse one canonical `provider:model` spec.
///
/// Both identity components are trimmed and must remain non-empty. Keeping
/// this parser public lets Agent and product callers share the registry's exact
/// identity semantics rather than carrying divergent split helpers.
pub fn parse_model_spec(spec: &str) -> Result<(&str, &str), RegistryError> {
    let Some((provider, model)) = spec.split_once(':') else {
        return Err(RegistryError::InvalidSpec(format!(
            "spec must be 'provider:model', got: {spec:?}"
        )));
    };
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || model.is_empty() {
        return Err(RegistryError::InvalidSpec(format!(
            "spec must be 'provider:model', got: {spec:?}"
        )));
    }
    Ok((provider, model))
}
