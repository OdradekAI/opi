//! Centralized provider/model/auth construction.
//!
//! This module is the single place in `opi-coding-agent` that turns CLI config,
//! env vars, and package/extension provider inputs into [`opi_ai::Provider`]
//! values, [`opi_ai::ProviderRegistry`] / [`opi_ai::Models`]
//! lookups, and redacted auth descriptors. Every run-mode startup path
//! (`--list-models`, non-interactive, JSON, RPC, interactive) and the
//! [`crate::harness::CodingHarness`] model registry are built here.
//!
//! # Routing through the provider collection/auth seam
//!
//! The factory produces [`opi_ai::Models`] (the Workstream 10.1
//! seam) so provider+model lookup, OpenAI-compatible compatibility metadata,
//! and the auth contract live on one type:
//!
//! - [`build_collection_for_listing`] registers config-sourced providers and
//!   redacted auth descriptors for lookup/probing. Listing never dispatches.
//! - [`build_harness_collection`] registers the dispatchable route set (active
//!   plus eagerly-built extra routes) with per-route auth resolvers, plus the
//!   lookup-only extension providers/model overrides, into one
//!   [`Models`] through checked route registration. Credentials are
//!   resolved lazily for each prepared call, not validated during construction.
//!
//! # Centralization contract
//!
//! `tests/provider_factory.rs::provider_policy_is_centralized` asserts that
//! construction-policy symbols (`ProviderRegistry::new`, `parse_model_spec`,
//! the per-provider builders, credential helpers, ...) appear only in this
//! file across `crates/opi-coding-agent/src/`.
//!
//! # Unstable
//!
//! Part of the unstable 0.x extension substrate; breaking changes may occur
//! between minor versions.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use opi_ai::auth::aws::cache::{AwsSourceCache, RandomDpopJti, SystemSourceClock};
use opi_ai::auth::aws::source_http::ReqwestSourceTransport;

use crate::config::{
    BedrockProviderConfig, CustomProviderConfig, OpenAiCompatibleProviderConfig, OpiConfig,
    build_http_client, custom_provider_headers,
};
use crate::credential_store::{
    ANTHROPIC_AUTH_TOKEN_ENV, ApiKeySource, AuthSource, CredentialMetadataStore,
    CredentialProbeFailure, CredentialResolver, StoredCredentialKind,
};
use crate::diagnostic_bridge::diagnostic_for_model_registry_error;
use crate::github_copilot::{
    CopilotAuth, ModelAvailability as CopilotChatAvailability, PROVIDER_ID as COPILOT,
    TOKEN_ENV as COPILOT_ENV,
};
use crate::oauth::OAuthProviderRegistry;
use crate::openai_codex::PROVIDER_ID as CODEX;
use crate::pi_profile::{Adoption, PiAccount};
use crate::radius_profile::RadiusStartup;
use crate::remote_catalog;
pub use crate::remote_catalog::{PublicCatalogEndpoint, StartupPublicCatalog};
use opi_agent::diagnostic::{Diagnostic, SOURCE_PROVIDER, Severity};
use opi_ai::api::shared::headers::ProviderHeaders;
use opi_ai::catalog::{Catalog, CatalogOperation};
use opi_ai::provider::{EventStream, ModelInfo, Provider, ProviderError, Request};
use opi_ai::registry::ModelCapabilities;
use opi_ai::{
    AuthDescriptor, AuthInvalidPolicy, CompatMetadata, Models, ProviderRegistry, WireApi,
};

mod classifiers;
mod configured_auth;
mod openrouter_images;
pub(crate) use classifiers::register_product_classifiers;
pub(crate) use openrouter_images::{OpenRouterImages, PROVIDER as OPENROUTER};
use secrecy::ExposeSecret;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Error from runtime provider construction (the active provider for a run).
#[derive(Debug, thiserror::Error)]
pub enum ProviderBuildError {
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    Config(String),
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

/// Error from lightweight provider builders used by `--list-models`.
///
/// `MissingCredentials` — the provider has no API key / credentials configured;
/// skip silently and try the next provider.
///
/// `Config` — the config file contains a broken setting (e.g. invalid proxy
/// URL); report the error and exit.
#[derive(Debug, thiserror::Error)]
pub enum ListModelsError {
    #[error("missing credentials")]
    MissingCredentials,
    #[error("{0}")]
    Config(String),
}

/// The provider, credential store, and OAuth registry produced at production
/// startup. Callers that need the store and registry for `/login`, `/logout`,
/// or `CredentialNeeded` same-turn retry (i.e. the interactive TUI) use those
/// fields directly; every caller retains the full bundle while the provider
/// can be called so the native-store guard remains live.
pub struct ProviderBundle {
    /// The active runtime provider.
    pub provider: Box<dyn Provider>,
    /// The per-call auth resolver for the active provider's dispatch route. The
    /// harness registers this alongside `provider` so
    /// `Models::prepare_call` resolves auth once per turn.
    pub auth_resolver: Arc<dyn opi_ai::AuthResolver>,
    /// Additional dispatchable routes constructed eagerly at startup. Every
    /// provider that can dispatch is built here with a lazy auth
    /// resolver; credential IO happens inside the resolver at `prepare_call`,
    /// not at construction, so a missing credential is not a build failure.
    /// The active provider is NOT in this list (it is `provider`/
    /// `auth_resolver` above). Main.rs registers the active route plus these
    /// extra routes into one dispatch collection so cross-provider model
    /// switches resolve without reconstructing the Agent.
    pub extra_routes: Vec<ProviderAuthPair>,
    /// The OS-keychain-backed credential store (for `/login`/`/logout`).
    pub store: Arc<crate::credential_store::KeychainCredentialStore>,
    /// The credential resolver built over the same store.
    pub resolver: crate::credential_store::CredentialResolver,
    /// The built-in OAuth provider registry.
    pub registry: OAuthProviderRegistry,
    /// Redacted provider diagnostics discovered during credential resolution.
    pub diagnostics: Vec<Diagnostic>,
}

struct ProviderBuildOutcome {
    provider: Box<dyn Provider>,
    auth_resolver: Arc<dyn opi_ai::AuthResolver>,
    diagnostics: Vec<Diagnostic>,
}

impl ProviderBuildOutcome {
    fn without_diagnostics(
        provider: Box<dyn Provider>,
        auth_resolver: Arc<dyn opi_ai::AuthResolver>,
    ) -> Self {
        Self {
            provider,
            auth_resolver,
            diagnostics: Vec::new(),
        }
    }
}

/// A constructed runtime provider paired with its per-call auth resolver.
///
/// Authentication belongs to the collection route rather than the provider
/// object, so every runtime construction returns both halves.
pub type ProviderAuthPair = (Box<dyn Provider>, Arc<dyn opi_ai::AuthResolver>);

/// Assemble the single harness [`Models`] serving dispatch and
/// model lookup/picker/listing. Every supplied route is registered
/// with its per-call `AuthResolver` so `Models::prepare_call`
/// resolves auth once per turn for whichever provider:model the Agent selects,
/// including a cross-provider switch. Lookup-only extension providers and
/// extension model overrides are registered onto the same collection so model
/// listing/picker/resolution sees the whole set.
///
/// Centralized here so `Models` construction lives only in the
/// provider factory; the harness calls this rather than building the collection
/// inline. `routes` must contain at least the active route; extra dispatchable
/// routes (built eagerly with lazy credential IO by [`build_provider_bundle`])
/// let a cross-provider model switch resolve through the same collection
/// without reconstructing the Agent.
/// The supplied credential store is the existing owner of those routes;
/// attaching it makes the collection's mutation barrier observe their source
/// rotations and credential writes. Store-free mock assemblies pass `None`.
///
/// `overrides` is the full extension override set. Overrides targeting
/// `active_provider_id` are skipped here because the caller already
/// materialized them onto the active provider itself (see
/// [`materialize_active_overrides`]); the active provider's effective catalog
/// must already include them.
pub fn build_harness_collection(
    routes: Vec<ProviderAuthPair>,
    extension_providers: Vec<Box<dyn Provider>>,
    overrides: Vec<(String, ModelInfo)>,
    active_provider_id: &str,
    credential_store: Option<Arc<dyn opi_ai::CredentialStore>>,
) -> Arc<Models> {
    Arc::new(build_harness_collection_with_catalog(
        routes,
        extension_providers,
        overrides,
        active_provider_id,
        credential_store,
        None,
    ))
}

pub(crate) fn build_harness_collection_with_catalog(
    routes: Vec<ProviderAuthPair>,
    extension_providers: Vec<Box<dyn Provider>>,
    overrides: Vec<(String, ModelInfo)>,
    active_provider_id: &str,
    credential_store: Option<Arc<dyn opi_ai::CredentialStore>>,
    user_dir: Option<&std::path::Path>,
) -> Models {
    let mut registry = ProviderRegistry::new();
    for provider in extension_providers {
        registry
            .register_provider(provider)
            .expect("registering an extension provider must succeed at startup");
    }
    for (provider_id, model) in overrides {
        if provider_id == active_provider_id {
            // The active provider's overrides were already materialized onto the
            // provider itself; the registry override layer only holds non-active
            // providers so their models stay resolvable for listing/picker.
            continue;
        }
        registry
            .register_model(&provider_id, model)
            .expect("registering an extension model override must succeed at startup");
    }
    let mut collection = Models::from_registry(registry);
    if let Some(store) = credential_store {
        collection.set_credential_store(store);
    }
    for (provider, auth_resolver) in routes {
        if provider.id() == COPILOT
            && let Some(user_dir) = user_dir
            && let Err(error) =
                register_copilot_classifiers(&mut collection, &auth_resolver, user_dir)
        {
            tracing::warn!(%error, "could not register Copilot classifier routes");
        }
        let deferred_api = provider.deferred_api();
        let deferred_resolver = std::sync::Arc::clone(&auth_resolver);
        collection
            .register_route(
                provider,
                auth_resolver,
                opi_ai::AuthProvenanceSource::Static,
                CompatMetadata::default(),
            )
            .expect("registering a dispatch route must succeed at startup");
        if let Some(deferred_api) = deferred_api {
            collection
                .register_deferred_api(
                    deferred_api,
                    deferred_resolver,
                    opi_ai::AuthProvenanceSource::Static,
                )
                .expect("registering a provider-owned deferred route must succeed at startup");
        }
    }
    collection
}

fn register_copilot_classifiers(
    models: &mut Models,
    auth: &Arc<dyn opi_ai::AuthResolver>,
    user_dir: &std::path::Path,
) -> Result<(), ProviderBuildError> {
    let client = build_proxied_client(None)?;
    let catalogs = remote_catalog::read(user_dir).unwrap_or_default();
    let cached = remote_catalog::visible_records(&catalogs, COPILOT).unwrap_or_default();
    opi_ai::providers::collection::register_copilot_classifiers(
        models,
        &client,
        auth.clone(),
        cached,
    )
    .map_err(|error| ProviderBuildError::Config(error.to_string()))
}

/// Materialize the active provider's extension model overrides onto its
/// effective catalog.
///
/// The caller runs this while the active provider is still mutable (before it
/// becomes a dispatch route) so the active provider's effective catalog
/// includes extension additions/overrides; the registry override layer only
/// holds non-active providers. A provider that rejects the replacement (e.g. an
/// [`opi_ai::providers::mapped::ApiMappedProvider`] whose override wire has no concrete route)
/// leaves its catalog unchanged and surfaces a diagnostic.
pub fn materialize_active_overrides(
    provider: &mut dyn Provider,
    overrides: &[(String, ModelInfo)],
) -> Vec<Diagnostic> {
    let active_provider_id = provider.id().to_owned();
    let active_overrides: Vec<ModelInfo> = overrides
        .iter()
        .filter(|(provider_id, _)| provider_id == &active_provider_id)
        .map(|(_, model)| model.clone())
        .collect();
    if active_overrides.is_empty() {
        return Vec::new();
    }
    let mut effective = provider.models().to_vec();
    for model in active_overrides {
        if let Some(existing) = effective
            .iter_mut()
            .find(|existing| existing.id == model.id)
        {
            *existing = model;
        } else {
            effective.push(model);
        }
    }
    if let Err(error) = provider.replace_model_catalog(effective) {
        vec![diagnostic_for_model_registry_error(format!(
            "active provider model override materialization failed: {error}"
        ))]
    } else {
        Vec::new()
    }
}

const CODE_PROVIDER_CREDENTIAL_BACKEND_UNAVAILABLE: &str =
    "provider_credential_backend_unavailable";

const CODE_PROVIDER_ROUTE_SKIPPED: &str = "provider_route_skipped";

/// Startup diagnostic for an eagerly-built extra route dropped because its
/// non-secret CONFIG is invalid (bad proxy URL, malformed profile).
///
/// Config-class failures can embed config-derived text (a proxy URL may itself
/// carry credentials), so only the provider id and a stable reason cross into
/// the diagnostic; the dynamic error text never does.
fn skipped_route_diagnostic(provider_id: &str) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        CODE_PROVIDER_ROUTE_SKIPPED,
        SOURCE_PROVIDER,
        format!("extra dispatch route skipped for {provider_id}: invalid non-secret configuration"),
    )
    .details(serde_json::json!({
        "provider": provider_id,
        "reason": "invalid_non_secret_configuration",
    }))
}

/// Whether the user explicitly configured this provider's non-secret
/// settings. Unconfigured optional providers such as Vertex without a project
/// fail construction by design and stay
/// silently absent; only a provider the user actually configured earns a
/// skip diagnostic when its construction fails. Credential IO is lazy by
/// contract, so credential-class construction failures never earn a
/// diagnostic either.
fn route_explicitly_configured(config: &OpiConfig, provider_id: &str) -> bool {
    let providers = &config.providers;
    match provider_id {
        "anthropic" => {
            providers.anthropic.base_url.is_some() || providers.anthropic.proxy.is_some()
        }
        "openai" => providers.openai.base_url.is_some() || providers.openai.proxy.is_some(),
        "openrouter" => {
            providers.openrouter.base_url.is_some()
                || providers.openrouter.referer.is_some()
                || providers.openrouter.proxy.is_some()
        }
        "mistral" => providers.mistral.base_url.is_some() || providers.mistral.proxy.is_some(),
        "openai-responses" => {
            providers.openai_responses.base_url.is_some()
                || providers.openai_responses.proxy.is_some()
        }
        "google" => providers.google.base_url.is_some() || providers.google.proxy.is_some(),
        "amazon-bedrock" => {
            providers.amazon_bedrock.region.is_some()
                || providers.amazon_bedrock.profile.is_some()
                || providers.amazon_bedrock.base_url.is_some()
                || providers.amazon_bedrock.proxy.is_some()
        }
        "azure" => {
            providers.azure.endpoint.is_some()
                || providers.azure.api_version.is_some()
                || providers.azure.proxy.is_some()
        }
        "google-vertex" => {
            providers.google_vertex.project.is_some()
                || providers.google_vertex.location.is_some()
                || providers.google_vertex.base_url.is_some()
                || providers.google_vertex.proxy.is_some()
        }
        // Custom and openai-compatible providers exist only because the user
        // declared their sections; they are always explicitly configured.
        _ => true,
    }
}

/// Record one dropped extra route: only an explicitly configured provider
/// whose construction failed on its non-secret CONFIG earns a diagnostic.
fn note_skipped_route(
    config: &OpiConfig,
    provider_id: &str,
    error: &ProviderBuildError,
    skipped: &mut Vec<Diagnostic>,
) {
    if matches!(error, ProviderBuildError::Config(_))
        && route_explicitly_configured(config, provider_id)
    {
        skipped.push(skipped_route_diagnostic(provider_id));
    }
}

fn backend_fallback_diagnostic(provider_id: &str, env_var: &str) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        CODE_PROVIDER_CREDENTIAL_BACKEND_UNAVAILABLE,
        SOURCE_PROVIDER,
        format!("credential backend unavailable for {provider_id}; using environment fallback"),
    )
    .details(serde_json::json!({
        "provider": provider_id,
        "env_var": env_var,
        "credential_source": "environment_fallback",
    }))
}

// ---------------------------------------------------------------------------
// HTTP client + credential helpers
// ---------------------------------------------------------------------------

/// Build an HTTP client, adapting proxy/config errors into [`ProviderBuildError`].
pub(crate) fn build_proxied_client(
    proxy_config: Option<&crate::config::ProviderProxyConfig>,
) -> Result<Arc<opi_ai::http::HttpClient>, ProviderBuildError> {
    build_http_client(proxy_config).map_err(|e| {
        ProviderBuildError::Config(format!(
            "failed to build HTTP client with proxy config: {e}"
        ))
    })
}

fn resolve_env_name(configured: &str, default: &str) -> String {
    if configured.is_empty() {
        default.into()
    } else {
        configured.into()
    }
}

/// AWS shared credentials file path.
fn aws_credentials_path() -> Option<PathBuf> {
    std::env::var("AWS_SHARED_CREDENTIALS_FILE")
        .ok()
        .map(PathBuf::from)
        .or_else(|| aws_home_dir().map(|h| h.join(".aws").join("credentials")))
}

/// AWS shared config file path.
fn aws_config_path() -> Option<PathBuf> {
    std::env::var("AWS_CONFIG_FILE")
        .ok()
        .map(PathBuf::from)
        .or_else(|| aws_home_dir().map(|h| h.join(".aws").join("config")))
}

/// Standard SSO token-cache directory (`~/.aws/sso/cache`).
fn aws_sso_cache_dir() -> Option<PathBuf> {
    aws_home_dir().map(|h| h.join(".aws").join("sso").join("cache"))
}

/// Standard login cache directory. The corpus pins the file naming
/// (SHA-256 of the trimmed session) but not the directory; `~/.aws/login`
/// is the documented opi default behind the injectable chain input.
fn aws_login_cache_dir() -> Option<PathBuf> {
    aws_home_dir().map(|h| h.join(".aws").join("login"))
}

/// Home directory for AWS shared-credential path resolution.
fn aws_home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)
}

fn profile_api_key_env_default(provider_id: &str) -> String {
    format!(
        "{}_API_KEY",
        provider_id.replace('-', "_").to_ascii_uppercase()
    )
}

struct CredentialAuthResolver {
    resolver: CredentialResolver,
    provider_id: String,
    env_name: String,
    scheme: opi_ai::AuthScheme,
}

impl CredentialAuthResolver {
    async fn key(&self) -> Result<Option<crate::credential_store::ResolvedApiKey>, ProviderError> {
        self.resolver
            .resolve_api_key(&self.provider_id, &self.env_name)
            .await
            .map_err(|error| {
                ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
                    format!("credential store error: {error}"),
                ))
            })
    }
}

impl opi_ai::AuthResolver for CredentialAuthResolver {
    fn resolve<'a>(
        &'a self,
    ) -> opi_ai::BoxAuthFuture<'a, Result<opi_ai::ResolvedAuth, ProviderError>> {
        Box::pin(async move {
            let resolved = self
                .key()
                .await?
                .ok_or_else(|| ProviderError::CredentialNeeded {
                    provider_id: self.provider_id.clone(),
                })?;
            Ok(opi_ai::ResolvedAuth {
                env: Default::default(),
                scheme: self.scheme.clone(),
                provenance: resolved.provenance(),
                secret: resolved.value,
                base_url: None,
                account_id: None,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Model-spec resolution
// ---------------------------------------------------------------------------

/// Parse a `provider:model` spec into its `(provider, model)` halves.
///
/// This is the canonical spec resolver for the crate; both the run-mode
/// startup paths and the harness use it.
pub fn parse_model_spec(spec: &str) -> Result<(&str, &str), String> {
    opi_ai::registry::parse_model_spec(spec).map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// ListingMetadataProvider — listing/lookup-only metadata for `--list-models`
// ---------------------------------------------------------------------------

/// Metadata-only provider that contributes a provider's `id()`/`models()` to a
/// [`ProviderRegistry`] for **listing/lookup only**.
///
/// This is NOT a dispatch proxy: it never appears in the harness dispatch
/// collection (which registers the active provider as a real dispatchable route
/// via [`build_harness_collection`]). It exists solely so the `--list-models`
/// command can enumerate a provider's model catalog without constructing a
/// dispatchable adapter or resolving credentials.
struct ListingMetadataProvider {
    id: String,
    models: Vec<ModelInfo>,
    copilot_availability: Option<CopilotChatAvailability>,
}

impl ListingMetadataProvider {
    fn new(id: impl Into<String>, models: Vec<ModelInfo>) -> Self {
        Self {
            id: id.into(),
            models,
            copilot_availability: None,
        }
    }
}

impl Provider for ListingMetadataProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    fn model_allowed_after_auth(&self, model: &ModelInfo, _responses_only: bool) -> bool {
        self.copilot_availability
            .as_ref()
            .is_none_or(|availability| availability.allows(&model.id))
    }

    fn stream_prepared(&self, _request: Request, _auth: opi_ai::auth::ResolvedAuth) -> EventStream {
        let id = self.id.clone();
        Box::pin(futures_util::stream::once(async move {
            Err(ProviderError::StreamError(
                opi_ai::provider::ProviderErrorSummary::from_untrusted(format!(
                    "metadata-only provider '{id}' in the listing collection cannot dispatch"
                )),
            ))
        }))
    }
}

// ---------------------------------------------------------------------------
// Built-in provider ids
// ---------------------------------------------------------------------------

/// The fixed set of built-in provider ids, in registration order.
pub(crate) const BUILT_IN_PROVIDER_IDS: &[&str] = &[
    "anthropic",
    "openai",
    "openrouter",
    "mistral",
    "openai-responses",
    "google",
    "amazon-bedrock",
    "azure",
    "google-vertex",
    "github-copilot",
    "openai-codex",
];

/// Public accessor for the built-in provider id list (the binary target is a
/// separate crate and cannot see the `pub(crate)` const directly).
pub fn built_in_provider_ids() -> &'static [&'static str] {
    BUILT_IN_PROVIDER_IDS
}

// ---------------------------------------------------------------------------
// Metadata-only per-provider builders for --list-models
// ---------------------------------------------------------------------------

/// `build_proxied_client` adapted for the list-models error type.
fn build_proxied_client_for_listing(
    proxy_config: Option<&crate::config::ProviderProxyConfig>,
) -> Result<Arc<opi_ai::http::HttpClient>, ListModelsError> {
    build_http_client(proxy_config).map_err(|e| {
        ListModelsError::Config(format!(
            "failed to build HTTP client with proxy config: {e}"
        ))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AvailabilityState {
    Present,
    Absent,
    BackendUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderAvailability {
    pub(crate) state: AvailabilityState,
    pub(crate) label: String,
    listing_available: bool,
}

impl ProviderAvailability {
    fn present(label: impl Into<String>) -> Self {
        Self {
            state: AvailabilityState::Present,
            label: label.into(),
            listing_available: true,
        }
    }

    fn absent(label: impl Into<String>, listing_available: bool) -> Self {
        Self {
            state: AvailabilityState::Absent,
            label: label.into(),
            listing_available,
        }
    }

    fn backend_unavailable(provider_id: &str, reason: &str, listing_available: bool) -> Self {
        Self {
            state: AvailabilityState::BackendUnavailable,
            label: format!("keychain opi:{provider_id} (backend unavailable: {reason})"),
            listing_available,
        }
    }

    fn fail_closed_probe(
        provider_id: &str,
        probe: &crate::credential_store::CredentialMetadataProbe,
        listing_available: bool,
    ) -> Option<Self> {
        if !matches!(
            probe.failure,
            Some(
                crate::credential_store::CredentialProbeFailure::Operational
                    | crate::credential_store::CredentialProbeFailure::CorruptMarker
            )
        ) {
            return None;
        }
        let reason = match &probe.source {
            opi_ai::CredentialSource::BackendUnavailable { reason } => reason.as_str(),
            _ => "credential metadata probe failed",
        };
        Some(Self {
            state: AvailabilityState::BackendUnavailable,
            label: format!("keychain opi:{provider_id} (probe failed: {reason})"),
            listing_available,
        })
    }

    fn wrong_kind(
        provider_id: &str,
        actual: crate::credential_store::StoredCredentialKind,
        expected: crate::credential_store::StoredCredentialKind,
        listing_available: bool,
    ) -> Self {
        let kind_label = |kind| match kind {
            crate::credential_store::StoredCredentialKind::ApiKey => "api_key",
            crate::credential_store::StoredCredentialKind::OAuthToken => "oauth_token",
        };
        Self::absent(
            format!(
                "keychain opi:{provider_id} contains {}; expected {}",
                kind_label(actual),
                kind_label(expected)
            ),
            listing_available,
        )
    }

    fn api_key_backed(
        provider_id: &str,
        env_name: &str,
        env_var: &dyn Fn(&str) -> Option<String>,
        store_probe: &std::collections::HashMap<
            String,
            crate::credential_store::CredentialMetadataProbe,
        >,
    ) -> Self {
        let store_label = format!("keychain opi:{provider_id}");
        if let Some(failure) = store_probe
            .get(provider_id)
            .and_then(|probe| Self::fail_closed_probe(provider_id, probe, false))
        {
            // An operational keychain failure (e.g. an inaccessible macOS
            // keychain in CI) must not hide a provider that has an env API key;
            // only fail closed when there is no env credential to fall back to.
            if env_value_present(env_var, env_name) {
                return Self::present(format!("env {env_name}"));
            }
            return failure;
        }
        let backend_unavailable = match store_probe.get(provider_id) {
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Present { .. },
                kind: Some(crate::credential_store::StoredCredentialKind::OAuthToken),
                ..
            }) if provider_id != "openrouter" => {
                return Self::wrong_kind(
                    provider_id,
                    crate::credential_store::StoredCredentialKind::OAuthToken,
                    crate::credential_store::StoredCredentialKind::ApiKey,
                    false,
                );
            }
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Present { .. },
                ..
            }) => return Self::present(store_label),
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::BackendUnavailable { reason },
                ..
            }) => Some(reason.as_str()),
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Absent,
                ..
            })
            | None => None,
        };
        if env_value_present(env_var, env_name) {
            return Self::present(format!("env {env_name}"));
        }
        if let Some(reason) = backend_unavailable {
            Self::backend_unavailable(provider_id, reason, false)
        } else {
            Self::absent(format!("env {env_name}"), false)
        }
    }

    fn oauth_store_backed(
        provider_id: &str,
        store_probe: &std::collections::HashMap<
            String,
            crate::credential_store::CredentialMetadataProbe,
        >,
        listing_available_without_credential: bool,
    ) -> Self {
        if let Some(failure) = store_probe.get(provider_id).and_then(|probe| {
            Self::fail_closed_probe(provider_id, probe, listing_available_without_credential)
        }) {
            return failure;
        }
        match store_probe.get(provider_id) {
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Present { .. },
                kind: Some(crate::credential_store::StoredCredentialKind::ApiKey),
                ..
            }) => Self::wrong_kind(
                provider_id,
                crate::credential_store::StoredCredentialKind::ApiKey,
                crate::credential_store::StoredCredentialKind::OAuthToken,
                listing_available_without_credential,
            ),
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Present { .. },
                kind: Some(crate::credential_store::StoredCredentialKind::OAuthToken) | None,
                ..
            }) => Self::present(format!("keychain opi:{provider_id}")),
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::BackendUnavailable { reason },
                ..
            }) => {
                Self::backend_unavailable(provider_id, reason, listing_available_without_credential)
            }
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Absent,
                ..
            })
            | None => Self::absent(
                format!("keychain opi:{provider_id}"),
                listing_available_without_credential,
            ),
        }
    }

    fn anthropic(
        api_key_env: &str,
        env_var: &dyn Fn(&str) -> Option<String>,
        store_probe: &std::collections::HashMap<
            String,
            crate::credential_store::CredentialMetadataProbe,
        >,
    ) -> Self {
        let probe = store_probe.get("anthropic");
        if let Some(failure) =
            probe.and_then(|probe| Self::fail_closed_probe("anthropic", probe, false))
        {
            return failure;
        }
        if matches!(
            probe,
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Present { .. },
                kind: Some(crate::credential_store::StoredCredentialKind::OAuthToken),
                ..
            })
        ) {
            return Self::present("keychain opi:anthropic");
        }
        let stored_api_key = matches!(
            probe,
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::Present { .. },
                kind: Some(crate::credential_store::StoredCredentialKind::ApiKey) | None,
                ..
            })
        );
        if env_value_present(env_var, ANTHROPIC_AUTH_TOKEN_ENV) {
            return Self::present(if stored_api_key {
                "keychain opi:anthropic"
            } else {
                "env ANTHROPIC_AUTH_TOKEN"
            });
        }
        if env_value_present(env_var, "ANTHROPIC_OAUTH_TOKEN") {
            return Self::present("env ANTHROPIC_OAUTH_TOKEN");
        }
        if stored_api_key {
            return Self::present("keychain opi:anthropic");
        }
        if env_value_present(env_var, api_key_env) {
            return Self::present(format!("env {api_key_env}"));
        }
        match probe {
            Some(crate::credential_store::CredentialMetadataProbe {
                source: opi_ai::CredentialSource::BackendUnavailable { reason },
                ..
            }) => Self::backend_unavailable("anthropic", reason, false),
            _ => Self::absent(
                format!("env ANTHROPIC_OAUTH_TOKEN or env {api_key_env}"),
                false,
            ),
        }
    }

    fn from_legacy_source(
        source: opi_ai::CredentialSource,
    ) -> crate::credential_store::CredentialMetadataProbe {
        crate::credential_store::CredentialMetadataProbe::from(source)
    }

    fn source_is_keychain(&self) -> bool {
        self.state == AvailabilityState::Present && self.label.starts_with("keychain ")
    }

    pub(crate) fn listing_available(&self) -> bool {
        self.listing_available
    }
}

fn metadata_probes_from_sources(
    store_probe: &std::collections::HashMap<String, opi_ai::CredentialSource>,
) -> std::collections::HashMap<String, crate::credential_store::CredentialMetadataProbe> {
    store_probe
        .iter()
        .map(|(provider_id, source)| {
            (
                provider_id.clone(),
                ProviderAvailability::from_legacy_source(source.clone()),
            )
        })
        .collect()
}

impl ProviderAvailability {
    fn env_only(env_name: &str, env_var: &dyn Fn(&str) -> Option<String>) -> Self {
        if env_value_present(env_var, env_name) {
            Self::present(format!("env {env_name}"))
        } else {
            Self::absent(format!("env {env_name}"), false)
        }
    }
}

/// Calculate secret-free provider availability using the same source
/// precedence as live provider construction.
pub(crate) fn provider_availability(
    config: &OpiConfig,
    provider_id: &str,
    env_var: &dyn Fn(&str) -> Option<String>,
    store_probe: &std::collections::HashMap<
        String,
        crate::credential_store::CredentialMetadataProbe,
    >,
) -> Option<ProviderAvailability> {
    if provider_id == "amazon-bedrock" {
        let presence = bedrock_auth_presence(config, env_var);
        let (state, label) = match presence {
            BedrockAuthPresence::ConfigPair { secret_env } => (
                AvailabilityState::Present,
                format!("config access_key_id + env {secret_env}"),
            ),
            BedrockAuthPresence::DefaultEnvPair => (
                AvailabilityState::Present,
                "env AWS_ACCESS_KEY_ID + env AWS_SECRET_ACCESS_KEY".to_owned(),
            ),
            BedrockAuthPresence::EnvBearer => (
                AvailabilityState::Present,
                "env AWS_BEARER_TOKEN_BEDROCK".to_owned(),
            ),
            BedrockAuthPresence::ConfigProfile { profile } => {
                (AvailabilityState::Present, format!("profile {profile}"))
            }
            BedrockAuthPresence::EnvProfile { profile } => (
                AvailabilityState::Present,
                format!("env AWS_PROFILE {profile}"),
            ),
            BedrockAuthPresence::MissingConfigPair { secret_env } => (
                AvailabilityState::Absent,
                secret_env.map_or_else(
                    || "config access_key_id + configured secret env".to_owned(),
                    |secret_env| format!("config access_key_id + env {secret_env}"),
                ),
            ),
            BedrockAuthPresence::MissingDefaultEnvPair => (
                AvailabilityState::Absent,
                "env AWS_ACCESS_KEY_ID + env AWS_SECRET_ACCESS_KEY".to_owned(),
            ),
        };
        return Some(ProviderAvailability {
            state,
            label,
            listing_available: state == AvailabilityState::Present,
        });
    }

    if matches!(provider_id, "github-copilot" | "openai-codex") {
        if provider_id == COPILOT
            && store_probe.get(provider_id).is_none_or(|probe| {
                matches!(probe.source, opi_ai::CredentialSource::Absent)
                    || probe.failure == Some(CredentialProbeFailure::BackendUnavailable)
            })
            && env_value_present(env_var, COPILOT_ENV)
        {
            return Some(ProviderAvailability::present(format!("env {COPILOT_ENV}")));
        }
        return Some(ProviderAvailability::oauth_store_backed(
            provider_id,
            store_probe,
            true,
        ));
    }

    if provider_id == "anthropic" {
        return Some(ProviderAvailability::anthropic(
            &config.providers.anthropic.api_key_env,
            env_var,
            store_probe,
        ));
    }

    if let Some(profile) = config.providers.custom.get(provider_id) {
        return Some(ProviderAvailability::api_key_backed(
            provider_id,
            &profile.api_key_env,
            env_var,
            store_probe,
        ));
    }

    if let Some(profile) = config.providers.openai_compatible.get(provider_id) {
        let default_env = profile_api_key_env_default(&profile.id);
        let env_name = resolve_env_name(&profile.api_key_env, &default_env);
        return Some(ProviderAvailability::env_only(&env_name, env_var));
    }

    if provider_id == "google-vertex" {
        return Some(vertex_availability(
            &config.providers.google_vertex,
            env_var,
            store_probe,
        ));
    }

    let env_name = api_key_env_name(config, provider_id)?;
    Some(ProviderAvailability::api_key_backed(
        provider_id,
        &env_name,
        env_var,
        store_probe,
    ))
}

/// Secret-free Bedrock credential-presence result shared by listing and doctor.
///
/// This mirrors the explicit inputs accepted by runtime credential resolution:
/// a complete configured pair, a selected profile, or ambient bearer or
/// signing credentials. It intentionally does not read shared AWS profile
/// files or retain any credential value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BedrockAuthPresence {
    ConfigPair { secret_env: String },
    DefaultEnvPair,
    EnvBearer,
    ConfigProfile { profile: String },
    EnvProfile { profile: String },
    MissingConfigPair { secret_env: Option<String> },
    MissingDefaultEnvPair,
}

pub(crate) fn bedrock_auth_presence(
    config: &OpiConfig,
    env_var: &dyn Fn(&str) -> Option<String>,
) -> BedrockAuthPresence {
    let bedrock = &config.providers.amazon_bedrock;
    let configured_attempted = bedrock.access_key_id.is_some()
        || bedrock.secret_access_key_env.is_some()
        || bedrock.session_token_env.is_some();
    let config_access_present = bedrock
        .access_key_id
        .as_ref()
        .map(ExposeSecret::expose_secret)
        .is_some_and(|value| !value.trim().is_empty());
    let configured_secret_env = bedrock
        .secret_access_key_env
        .as_deref()
        .filter(|name| !name.trim().is_empty());

    if configured_attempted {
        if config_access_present
            && let Some(secret_env) =
                configured_secret_env.filter(|name| env_value_present(env_var, name))
        {
            return BedrockAuthPresence::ConfigPair {
                secret_env: secret_env.to_owned(),
            };
        }
        return BedrockAuthPresence::MissingConfigPair {
            secret_env: configured_secret_env.map(str::to_owned),
        };
    }

    if let Some(profile) = bedrock
        .profile
        .as_deref()
        .filter(|profile| !profile.trim().is_empty())
    {
        return BedrockAuthPresence::ConfigProfile {
            profile: profile.to_owned(),
        };
    }
    if let Some(profile) = env_var("AWS_PROFILE").filter(|profile| !profile.trim().is_empty()) {
        return BedrockAuthPresence::EnvProfile { profile };
    }
    if env_value_present(env_var, "AWS_BEARER_TOKEN_BEDROCK") {
        return BedrockAuthPresence::EnvBearer;
    }
    if complete_bedrock_credential_pair(
        env_var("AWS_ACCESS_KEY_ID").as_deref(),
        env_var("AWS_SECRET_ACCESS_KEY").as_deref(),
    ) {
        return BedrockAuthPresence::DefaultEnvPair;
    }
    BedrockAuthPresence::MissingDefaultEnvPair
}

fn select_bedrock_profile<'a>(
    configured: Option<&'a str>,
    environment: Option<&'a str>,
) -> Option<&'a str> {
    configured
        .filter(|profile| !profile.trim().is_empty())
        .or(environment.filter(|profile| !profile.trim().is_empty()))
}

fn env_value_present(env_var: &dyn Fn(&str) -> Option<String>, name: &str) -> bool {
    env_var(name).is_some_and(|value| !value.trim().is_empty())
}

fn vertex_availability(
    config: &crate::config::VertexProviderConfig,
    env_var: &dyn Fn(&str) -> Option<String>,
    store_probe: &std::collections::HashMap<
        String,
        crate::credential_store::CredentialMetadataProbe,
    >,
) -> ProviderAvailability {
    use opi_ai::auth::adc::native::well_known_adc_file;

    let token_env = resolve_env_name(&config.access_token_env, "VERTEX_ACCESS_TOKEN");
    let env_name = if env_value_present(env_var, "GOOGLE_CLOUD_API_KEY") {
        "GOOGLE_CLOUD_API_KEY"
    } else {
        &token_env
    };
    let availability =
        ProviderAvailability::api_key_backed("google-vertex", env_name, env_var, store_probe);
    let scope_configured = vertex_bearer_scope_configured(config);
    if availability.state == AvailabilityState::Present
        && !scope_configured
        && vertex_project_location(config).is_ok()
        && env_name != "GOOGLE_CLOUD_API_KEY"
        && !availability.source_is_keychain()
    {
        return ProviderAvailability::absent("Vertex Bearer requires project and location", false);
    }
    if availability.state == AvailabilityState::Present
        || !scope_configured
        || store_probe.get("google-vertex").is_some_and(|probe| {
            matches!(probe.source, opi_ai::CredentialSource::Present { .. })
                || ProviderAvailability::fail_closed_probe("google-vertex", probe, false).is_some()
        })
    {
        return availability;
    }
    let adc_path = match env_var("GOOGLE_APPLICATION_CREDENTIALS") {
        Some(path) => Some(std::path::PathBuf::from(path)),
        None => well_known_adc_file(env_var("APPDATA").as_deref(), env_var("HOME").as_deref()),
    };
    if adc_path.is_some_and(|path| path.is_file()) {
        return ProviderAvailability::present("Application Default Credentials");
    }
    availability
}

fn anthropic_product_catalog() -> Result<Vec<ModelInfo>, String> {
    let catalog = Catalog::builtin().map_err(|error| error.to_string())?;
    let published = catalog
        .models("anthropic", CatalogOperation::Chat)
        .ok_or_else(|| "built-in catalog has no Anthropic models".to_owned())?;
    let mut models = published
        .map(|entry| {
            let mut model = entry
                .to_chat_model_info()
                .map_err(|error| error.to_string())?;
            // The product-wide Anthropic base applies to every catalog entry.
            model.base_url = None;
            Ok(model)
        })
        .collect::<Result<Vec<_>, String>>()?;
    for alias in opi_ai::providers::anthropic::model_catalog() {
        if !models.iter().any(|model| model.id == alias.id) {
            models.push(alias);
        }
    }
    Ok(models)
}

fn build_list_models_metadata(
    config: &OpiConfig,
    provider_id: &str,
) -> Result<ListingMetadataProvider, ListModelsError> {
    let (proxy, models) = match provider_id {
        "anthropic" => (
            config.providers.anthropic.proxy.as_ref(),
            anthropic_product_catalog().map_err(ListModelsError::Config)?,
        ),
        "openai" => (
            config.providers.openai.proxy.as_ref(),
            opi_ai::providers::openai_responses::model_catalog(),
        ),
        "openrouter" => (
            config.providers.openrouter.proxy.as_ref(),
            remote_catalog::openrouter_chat_models(),
        ),
        "mistral" => (
            config.providers.mistral.proxy.as_ref(),
            opi_ai::providers::mistral::model_catalog(),
        ),
        "openai-responses" => (
            config.providers.openai_responses.proxy.as_ref(),
            opi_ai::providers::openai_responses::model_catalog(),
        ),
        "github-copilot" => (None, crate::github_copilot::github_copilot_catalog()),
        "openai-codex" => (None, crate::openai_codex::openai_codex_catalog()),
        "google" => (
            config.providers.google.proxy.as_ref(),
            opi_ai::providers::gemini::model_catalog(),
        ),
        "amazon-bedrock" => (
            config.providers.amazon_bedrock.proxy.as_ref(),
            opi_ai::providers::bedrock::model_catalog(),
        ),
        "azure" => (
            config.providers.azure.proxy.as_ref(),
            opi_ai::providers::azure_openai::model_catalog(),
        ),
        "google-vertex" => {
            let vertex = &config.providers.google_vertex;
            vertex_project_location(vertex)
                .map_err(|message| ListModelsError::Config(message.into()))?;
            (
                vertex.proxy.as_ref(),
                opi_ai::providers::vertex::model_catalog(),
            )
        }
        other => {
            return Err(ListModelsError::Config(format!(
                "unknown provider in built-in list: {other}"
            )));
        }
    };
    let _ = build_proxied_client_for_listing(proxy)?;
    Ok(ListingMetadataProvider::new(provider_id, models))
}

// ---------------------------------------------------------------------------
// openai_compatible profile builders
// ---------------------------------------------------------------------------

fn openai_compatible_model_catalog(
    profile: &OpenAiCompatibleProviderConfig,
) -> Result<Vec<ModelInfo>, String> {
    if profile.id.trim().is_empty() {
        return Err("openai-compatible profile id cannot be empty".into());
    }
    if profile.base_url.trim().is_empty() {
        return Err(format!(
            "openai-compatible profile '{}' requires base_url",
            profile.id
        ));
    }
    if profile.models.is_empty() {
        return Err(format!(
            "openai-compatible profile '{}' requires at least one model",
            profile.id
        ));
    }

    let mut models = Vec::with_capacity(profile.models.len());
    for model in &profile.models {
        if model.id.trim().is_empty() {
            return Err(format!(
                "openai-compatible profile '{}' has a model with an empty id",
                profile.id
            ));
        }
        models.push(
            ModelInfo::new(
                &model.id,
                if model.display_name.is_empty() {
                    model.id.clone()
                } else {
                    model.display_name.clone()
                },
                WireApi::OpenAiCompletions,
                ModelCapabilities::new(model.context_window, model.max_output_tokens)
                    .with_images(model.supports_images)
                    .with_streaming(model.supports_streaming)
                    .with_thinking(model.supports_thinking),
            )
            .with_compat(opi_ai::WireCompat::OpenAiCompletions({
                let mut compat = opi_ai::model_info::OpenAiCompletionsCompat {
                    instruction_role: profile.instruction_role.clone(),
                    store: profile.store.clone(),
                    max_tokens_field: profile.max_tokens_field.clone(),
                    tool_result_name_field: profile.tool_result_name_field,
                    usage_in_stream: profile.usage_in_stream,
                    strict_tool_schema: profile.strict_tool_schema,
                    cache_key: profile.cache_key.clone(),
                    send_session_affinity_headers: None,
                    require_assistant_after_tool_result: profile
                        .require_assistant_after_tool_result,
                    chat_completions_path: profile
                        .chat_completions_path
                        .clone()
                        .unwrap_or_else(|| "/v1/chat/completions".into()),
                    ..Default::default()
                };
                if let Some(value) = &model.instruction_role {
                    compat.instruction_role = Some(value.clone());
                }
                if let Some(value) = &model.max_tokens_field {
                    compat.max_tokens_field = Some(value.clone());
                }
                compat
            }))
            .map_err(|error| error.to_string())?,
        );
    }
    Ok(models)
}

fn build_openai_compatible_profile(
    profile: &OpenAiCompatibleProviderConfig,
    client: Arc<opi_ai::http::HttpClient>,
) -> Result<opi_ai::providers::mapped::ApiMappedProvider, String> {
    let models = openai_compatible_model_catalog(profile)?;
    let headers =
        opi_ai::api::shared::headers::ProviderHeaders::try_new(profile.extra_headers.clone())
            .map_err(|e| e.to_string())?;
    let route = opi_ai::providers::openai::OpenAiChatProvider::for_route(
        Some(profile.base_url.clone()),
        profile.id.clone(),
        headers,
        models.clone(),
        client,
    );
    let mut routes: std::collections::BTreeMap<WireApi, Box<dyn Provider>> =
        std::collections::BTreeMap::new();
    routes.insert(WireApi::OpenAiCompletions, Box::new(route));
    opi_ai::providers::mapped::ApiMappedProvider::try_new(profile.id.clone(), models, routes)
        .map_err(|error| error.to_string())
}

fn build_custom_provider(
    profile: &CustomProviderConfig,
    headers: ProviderHeaders,
) -> Result<opi_ai::providers::mapped::ApiMappedProvider, ProviderBuildError> {
    let client = build_proxied_client(profile.proxy.as_ref())?;
    let mut routes: std::collections::BTreeMap<WireApi, Box<dyn Provider>> =
        std::collections::BTreeMap::new();
    for wire in profile
        .models
        .iter()
        .map(|model| model.wire_api)
        .collect::<std::collections::BTreeSet<_>>()
    {
        let models: Vec<ModelInfo> = profile
            .models
            .iter()
            .filter(|model| model.wire_api == wire)
            .cloned()
            .collect();
        let route: Box<dyn Provider> = match wire {
            WireApi::AnthropicMessages => {
                Box::new(opi_ai::providers::anthropic::AnthropicProvider::for_route(
                    profile.id.clone(),
                    models,
                    profile.base_url.clone(),
                    headers.clone(),
                    Arc::clone(&client),
                    false,
                ))
            }
            WireApi::OpenAiCompletions => {
                Box::new(opi_ai::providers::openai::OpenAiChatProvider::for_route(
                    profile.base_url.clone(),
                    profile.id.clone(),
                    headers.clone(),
                    models,
                    Arc::clone(&client),
                ))
            }
            WireApi::OpenAiResponses => Box::new(
                opi_ai::providers::openai_responses::OpenAiResponsesProvider::for_route(
                    profile.base_url.clone(),
                    profile.id.clone(),
                    headers.clone(),
                    models,
                    Arc::clone(&client),
                ),
            ),
            _ => unreachable!("custom config validation restricts the route set"),
        };
        routes.insert(wire, route);
    }
    opi_ai::providers::mapped::ApiMappedProvider::try_new(
        profile.id.clone(),
        profile.models.clone(),
        routes,
    )
    .map_err(|error| ProviderBuildError::Config(error.to_string()))
}

// ---------------------------------------------------------------------------
// Runtime provider construction (the active provider for a run)
// ---------------------------------------------------------------------------

/// Build the active runtime provider for the model spec in `config.defaults.model`.
pub fn build_provider(config: &OpiConfig) -> Result<Box<dyn Provider>, ProviderBuildError> {
    let spec = &config.defaults.model;
    let (provider_id, _) = parse_model_spec(spec).map_err(|_| {
        ProviderBuildError::Config(format!(
            "invalid model spec: {spec:?} (expected provider:model)"
        ))
    })?;

    build_runtime_adapter(config, provider_id)
}

/// Build the active provider, resolving its API key via `resolver`
/// (keychain-first with env fallback). This composes
/// [`crate::credential_store::CredentialResolver`] with provider
/// construction. Bedrock and other non-API-key providers ignore the resolver
/// and use their existing credential chain.
pub async fn build_provider_with_resolver(
    config: &OpiConfig,
    resolver: &crate::credential_store::CredentialResolver,
) -> Result<Box<dyn Provider>, ProviderBuildError> {
    // This compatibility entry returns just the adapter. The bundle entry
    // retains the runtime resolver that supplies live configured options.
    if let Ok((provider_id, _)) = parse_model_spec(&config.defaults.model)
        && config.providers.custom.contains_key(provider_id)
    {
        return build_runtime_adapter(config, provider_id);
    }
    build_provider_with_resolver_outcome(config, resolver)
        .await
        .map(|outcome| outcome.provider)
}

async fn build_provider_with_resolver_outcome(
    config: &OpiConfig,
    resolver: &crate::credential_store::CredentialResolver,
) -> Result<ProviderBuildOutcome, ProviderBuildError> {
    let spec = &config.defaults.model;
    let (provider_id, _) = parse_model_spec(spec).map_err(|_| {
        ProviderBuildError::Config(format!(
            "invalid model spec: {spec:?} (expected provider:model)"
        ))
    })?;
    let mut diagnostics = Vec::new();
    // Credential IO is lazy. The route's auth resolver performs
    // the real keychain/env read at prepare_call, so construction does not fail
    // when a credential is missing. A diagnostic-only probe (mirroring the
    // anthropic live-auth path) surfaces a warning when the keychain backend is
    // unavailable and the env fallback is used; it never gates construction.
    if provider_id != "amazon-bedrock"
        && let Some(env_name) = api_key_env_name(config, provider_id)
        && let Ok(Some(resolved)) = resolver.resolve_api_key(provider_id, &env_name).await
        && let ApiKeySource::Env {
            env_var,
            backend_unavailable: true,
        } = &resolved.source
    {
        diagnostics.push(backend_fallback_diagnostic(provider_id, env_var));
    }
    let (provider, auth_resolver) = build_runtime_route(config, provider_id, resolver)?;
    Ok(ProviderBuildOutcome {
        provider,
        auth_resolver,
        diagnostics,
    })
}

// ---------------------------------------------------------------------------
// OAuth provider construction
// ---------------------------------------------------------------------------

/// Build Anthropic with per-stream stored credentials, raw Bearer, subscription
/// token, and API-key selection.
/// Construction never requires an immediately available credential.
async fn build_anthropic_live_auth(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
) -> Result<ProviderBuildOutcome, ProviderBuildError> {
    let (provider, auth_resolver) = build_anthropic_route(config, resolver, registry)?;
    let mut diagnostics = Vec::new();
    let higher_priority_oauth = resolver.has_oauth_credential("anthropic").await?
        || resolver.env_value("ANTHROPIC_OAUTH_TOKEN").is_some()
        || resolver.env_value(ANTHROPIC_AUTH_TOKEN_ENV).is_some();
    if !higher_priority_oauth {
        match resolver
            .resolve_api_key("anthropic", &config.providers.anthropic.api_key_env)
            .await
        {
            Ok(Some(resolved)) => {
                if let ApiKeySource::Env {
                    env_var,
                    backend_unavailable: true,
                } = resolved.source
                {
                    diagnostics.push(backend_fallback_diagnostic("anthropic", &env_var));
                }
            }
            Ok(None)
            | Err(opi_ai::CredentialStoreError::UnexpectedCredentialKind {
                actual: "oauth_token",
                ..
            }) => {}
            Err(error) => {
                return Err(ProviderBuildError::Provider(ProviderError::Config(
                    opi_ai::provider::ProviderErrorSummary::from_untrusted(format!(
                        "credential store error: {error}"
                    )),
                )));
            }
        }
    }
    Ok(ProviderBuildOutcome {
        provider,
        auth_resolver,
        diagnostics,
    })
}

/// Construct Anthropic's adapter and layered lazy resolver without performing
/// credential I/O. This is used for inactive dispatch routes so a missing
/// credential does not prevent registration or force eager fallback.
fn build_anthropic_route(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    let oauth = registry.lookup("anthropic").ok_or_else(|| {
        ProviderBuildError::Config("no anthropic OAuth provider registered".into())
    })?;
    let client = build_proxied_client(config.providers.anthropic.proxy.as_ref())?;
    let auth_resolver: Arc<dyn opi_ai::AuthResolver> = Arc::new(AuthSource::Layered {
        resolver: Arc::new(resolver.clone()),
        provider_id: "anthropic".into(),
        oauth,
        oauth_env_var: "ANTHROPIC_OAUTH_TOKEN".into(),
        api_key_env_var: config.providers.anthropic.api_key_env.clone(),
    });
    let provider = opi_ai::providers::anthropic::AnthropicProvider::for_route(
        "anthropic".into(),
        anthropic_product_catalog().map_err(ProviderBuildError::Config)?,
        config.providers.anthropic.base_url.clone(),
        opi_ai::api::shared::headers::ProviderHeaders::default(),
        client,
        true,
    )
    .with_auth_invalid_policy(AuthInvalidPolicy::CredentialManaged);
    Ok((Box::new(provider), auth_resolver))
}

/// Build GitHub Copilot's static catalog over three concrete wire routes.
///
/// The three routes resolve the saved OAuth account or literal env bearer on
/// each call. The current OAuth account can supply its own enterprise URL.
fn build_copilot(
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    let oauth = registry.lookup(COPILOT).ok_or_else(|| {
        ProviderBuildError::Config("no github-copilot OAuth provider registered".into())
    })?;
    build_copilot_with_client(resolver, oauth, build_proxied_client(None)?)
}

fn build_copilot_with_client(
    resolver: &CredentialResolver,
    oauth: Arc<dyn opi_ai::OAuthProvider>,
    client: Arc<opi_ai::http::HttpClient>,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    let auth: Arc<dyn opi_ai::AuthResolver> = Arc::new(CopilotAuth {
        resolver: resolver.clone(),
        oauth,
    });
    let headers = opi_ai::api::shared::headers::ProviderHeaders::try_new(
        crate::github_copilot::github_copilot_static_headers(),
    )
    .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
    let catalog = crate::github_copilot::github_copilot_catalog();
    let mut routes: std::collections::BTreeMap<WireApi, Box<dyn Provider>> =
        std::collections::BTreeMap::new();

    for wire in [
        WireApi::AnthropicMessages,
        WireApi::OpenAiCompletions,
        WireApi::OpenAiResponses,
    ] {
        let models = catalog
            .iter()
            .filter(|model| model.wire_api == wire)
            .cloned()
            .collect();
        let default_base_url =
            Some(crate::github_copilot::GITHUB_COPILOT_DEFAULT_BASE_URL.to_owned());
        let route: Box<dyn Provider> = match wire {
            WireApi::AnthropicMessages => Box::new(
                opi_ai::providers::anthropic::AnthropicProvider::for_route(
                    "github-copilot".into(),
                    models,
                    default_base_url,
                    headers.clone(),
                    Arc::clone(&client),
                    false,
                )
                .with_auth_invalid_policy(AuthInvalidPolicy::CredentialManaged)
                .with_copilot_headers(),
            ),
            WireApi::OpenAiCompletions => Box::new(
                opi_ai::providers::openai::OpenAiChatProvider::for_route(
                    default_base_url,
                    "github-copilot".into(),
                    headers.clone(),
                    models,
                    Arc::clone(&client),
                )
                .with_auth_invalid_policy(AuthInvalidPolicy::CredentialManaged)
                .with_copilot_initiator(),
            ),
            WireApi::OpenAiResponses => Box::new(
                opi_ai::providers::openai_responses::OpenAiResponsesProvider::for_route(
                    default_base_url,
                    "github-copilot".into(),
                    headers.clone(),
                    models,
                    Arc::clone(&client),
                )
                .with_auth_invalid_policy(AuthInvalidPolicy::CredentialManaged)
                .with_copilot_headers(),
            ),
            _ => unreachable!("GitHub Copilot catalog uses three reviewed wires"),
        };
        routes.insert(wire, route);
    }

    let provider =
        opi_ai::providers::mapped::ApiMappedProvider::try_new("github-copilot", catalog, routes)
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
    Ok((Box::new(provider), auth))
}

/// Resolve one transport for Codex OAuth, WebSocket and SSE.
fn codex_proxy(config: &OpiConfig) -> Result<opi_ai::http::ProxyConfig, ProviderBuildError> {
    use opi_ai::http::proxy_from_env;

    let mut proxy = proxy_from_env();
    // Pi fills HTTPS_PROXY for the secure upstream independently of HTTP_PROXY.
    if std::env::var_os("HTTPS_PROXY").is_none()
        && std::env::var_os("https_proxy").is_none()
        && let Some(saved) = config
            .pi_copilot
            .as_ref()
            .and_then(|profile| profile.http_proxy())
    {
        let valid = reqwest::Url::parse(&saved)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some());
        if !valid {
            return Err(ProviderBuildError::Config(
                "invalid saved Pi HTTP proxy URL".into(),
            ));
        }
        proxy.url = Some(saved);
    }
    Ok(proxy)
}

fn codex_client(config: &OpiConfig) -> Result<Arc<opi_ai::http::HttpClient>, ProviderBuildError> {
    opi_ai::http::HttpClientBuilder::new()
        .proxy(codex_proxy(config)?)
        .build()
        .map(Arc::new)
        .map_err(|error| ProviderBuildError::Config(error.to_string()))
}

/// Build the dedicated Codex Responses provider over lazy stored OAuth.
async fn build_codex_oauth(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
    client: Option<&Arc<opi_ai::http::HttpClient>>,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    let oauth = registry.lookup(CODEX).ok_or_else(|| {
        ProviderBuildError::Config("no openai-codex OAuth provider registered".into())
    })?;
    let client = match client {
        Some(client) => client.clone(),
        None => codex_client(config)?,
    };
    let auth: Arc<dyn opi_ai::AuthResolver> = Arc::new(AuthSource::Store {
        resolver: Arc::new(resolver.clone()),
        provider_id: CODEX.into(),
        oauth,
    });
    let provider = opi_ai::providers::openai_codex::OpenAiCodexResponsesProvider::new(
        None,
        crate::openai_codex::openai_codex_catalog(),
        client,
    );
    Ok((Box::new(provider), auth))
}

/// Build the active provider, routing Anthropic/Copilot/Codex to providers that
/// resolve their approved credential sources from each stream, and falling
/// through to the API-key resolver path for everything else. This is the
/// production routing entry point; [`build_provider_production`] constructs
/// the resolver + registry and delegates here.
///
/// Routing:
/// - `github-copilot:` / `openai-codex:` model specs are OAuth-only -> their
///   OAuth builder.
/// - `anthropic:` -> stored OAuth, raw Bearer when no credential is stored,
///   and the layered subscription-token and API-key sources.
/// - everything else -> the API-key path.
pub async fn build_provider_with_oauth(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
) -> Result<Box<dyn Provider>, ProviderBuildError> {
    build_provider_with_oauth_outcome(config, resolver, registry, None)
        .await
        .map(|outcome| outcome.provider)
}

async fn build_provider_with_oauth_outcome(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
    codex_transport: Option<&Arc<opi_ai::http::HttpClient>>,
) -> Result<ProviderBuildOutcome, ProviderBuildError> {
    let spec = &config.defaults.model;
    let (provider_id, _) = parse_model_spec(spec).map_err(|_| {
        ProviderBuildError::Config(format!(
            "invalid model spec: {spec:?} (expected provider:model)"
        ))
    })?;
    match provider_id {
        "github-copilot" => build_copilot(resolver, registry)
            .map(|(p, a)| ProviderBuildOutcome::without_diagnostics(p, a)),
        CODEX => build_codex_oauth(config, resolver, registry, codex_transport)
            .await
            .map(|(p, a)| ProviderBuildOutcome::without_diagnostics(p, a)),
        "anthropic" => build_anthropic_live_auth(config, resolver, registry).await,
        _ => build_provider_with_resolver_outcome(config, resolver).await,
    }
}

/// Build the [`ProviderBundle`] (active route + extra dispatchable routes +
/// store + resolver + OAuth registry) for production startup. Callers that need
/// the store and registry for `/login`, `/logout`, or `CredentialNeeded` retry
/// use those fields directly; all callers retain the bundle while the provider
/// can be called.
pub async fn build_provider_bundle(
    config: &OpiConfig,
    user_config_dir: std::path::PathBuf,
    backend_factory: crate::credential_store::KeyringBackendFactory,
) -> Result<ProviderBundle, ProviderBuildError> {
    build_provider_bundle_inner(
        config,
        user_config_dir,
        backend_factory,
        CatalogStartup::OnDemand,
        false,
    )
    .await
    .map(|startup| startup.bundle)
}

/// Network policy for catalog work at one product entry point.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CatalogStartup {
    Offline,
    OnDemand,
    Session,
}

struct SessionProviderStartup {
    bundle: ProviderBundle,
    migrated_model: Option<String>,
    public_catalog: Option<StartupPublicCatalog>,
}

/// Resolve a migrated startup model and assemble the product's session routes.
#[doc(hidden)]
pub async fn build_product_session(
    config: &mut OpiConfig,
    user_config_dir: std::path::PathBuf,
    backend_factory: crate::credential_store::KeyringBackendFactory,
    catalog_startup: CatalogStartup,
) -> Result<(ProviderBundle, Option<StartupPublicCatalog>), ProviderBuildError> {
    let startup = build_provider_bundle_inner(
        config,
        user_config_dir,
        backend_factory,
        catalog_startup,
        true,
    )
    .await?;
    if let Some(model) = startup.migrated_model {
        config.defaults.model = model;
    }
    Ok((startup.bundle, startup.public_catalog))
}

async fn build_provider_bundle_inner(
    config: &OpiConfig,
    user_config_dir: std::path::PathBuf,
    backend_factory: crate::credential_store::KeyringBackendFactory,
    catalog_startup: CatalogStartup,
    select_pi_startup: bool,
) -> Result<SessionProviderStartup, ProviderBuildError> {
    let catalog_startup = if std::env::var_os("PI_OFFLINE").is_some() {
        CatalogStartup::Offline
    } else {
        catalog_startup
    };
    let radius = RadiusStartup::from_config(config, &user_config_dir)?;
    let store = product_credential_store(&user_config_dir, backend_factory, radius.as_ref()).await;
    let mut catalog_diagnostics = Vec::new();
    adopt_pi_accounts(config, &store, &mut catalog_diagnostics).await;
    let catalogs = cached_remote_catalogs(&user_config_dir, &mut catalog_diagnostics);
    let resolver = crate::credential_store::CredentialResolver::production(store.clone());
    let codex_model = if select_pi_startup {
        select_codex_startup_model(config, &user_config_dir, &store).await
    } else {
        None
    };
    let copilot_model = if select_pi_startup && codex_model.is_none() {
        select_copilot_startup_model(config, &user_config_dir, &store, &resolver, &catalogs).await
    } else {
        None
    };
    let openrouter = cached_openrouter(
        config,
        &resolver,
        &user_config_dir,
        &mut catalog_diagnostics,
    )
    .await;
    let openrouter_model = if select_pi_startup && codex_model.is_none() && copilot_model.is_none()
    {
        select_openrouter_startup_model(config, &user_config_dir, &resolver, openrouter.as_ref())
            .await
    } else {
        None
    };
    let mut registry = crate::oauth::OAuthProviderRegistry::registry_with_builtins();
    let codex_transport = codex_client(config);
    let codex_transport = codex_transport.as_ref().ok();
    if let Some(client) = codex_transport {
        registry
            .set_codex_transport(client)
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
    }
    let requested_radius = config.defaults.model.strip_prefix("radius:");
    let mut radius_route = None;
    let mut radius_diagnostics = Vec::new();
    if let Some(radius) = radius {
        let prepared = prepare_radius(
            &radius,
            &user_config_dir,
            &store,
            requested_radius,
            catalog_startup,
        )
        .await?;
        radius_diagnostics = prepared.diagnostics;
        let flow = radius.gateway.oauth_flow();
        let auth = opi_ai::providers::collection::radius_chat_auth(
            Arc::new(opi_ai::auth::AmbientAuthContext),
            store.clone(),
            flow.clone(),
        );
        registry.register(flow).expect("Radius OAuth id is unique");
        radius_route = Some((
            Box::new(radius.gateway.chat_provider(prepared.models)) as Box<dyn Provider>,
            auth,
        ));
    }
    let outcome = if requested_radius.is_some()
        && let Some((provider, auth)) = radius_route.take()
    {
        ProviderBuildOutcome::without_diagnostics(provider, auth)
    } else if codex_model.is_some() {
        let (provider, auth) =
            build_codex_oauth(config, &resolver, &registry, codex_transport).await?;
        ProviderBuildOutcome::without_diagnostics(provider, auth)
    } else if copilot_model.is_some() {
        let (provider, auth) = build_copilot(&resolver, &registry)?;
        ProviderBuildOutcome::without_diagnostics(provider, auth)
    } else if openrouter_model.is_some() {
        let (provider, auth) = build_runtime_route(config, OPENROUTER, &resolver)?;
        ProviderBuildOutcome::without_diagnostics(provider, auth)
    } else {
        build_provider_with_oauth_outcome(config, &resolver, &registry, codex_transport).await?
    };
    let active_provider_id = outcome.provider.id().to_owned();
    let (mut extra_routes, skipped_route_diagnostics) = build_extra_dispatch_routes(
        config,
        &resolver,
        &registry,
        &active_provider_id,
        codex_transport,
    )
    .await;
    extra_routes.extend(radius_route);
    let ProviderBuildOutcome {
        provider,
        auth_resolver,
        mut diagnostics,
    } = outcome;
    diagnostics.extend(skipped_route_diagnostics);
    diagnostics.extend(radius_diagnostics);
    diagnostics.extend(catalog_diagnostics);
    let mut openrouter = openrouter;
    let mut openrouter_catalog = None;
    let mut public_baselines = std::collections::HashMap::new();
    let online_startup = catalog_startup == CatalogStartup::Session;
    let mut restore = |(mut route, auth): ProviderAuthPair| {
        if route.id() == OPENROUTER {
            let (route, auth, catalog) = remote_catalog::OpenRouterSessionCatalog::bind(
                config.providers.openrouter.base_url.as_deref(),
                route,
                auth,
                openrouter.take(),
            );
            openrouter_catalog = Some(catalog);
            return (route, auth);
        }
        if online_startup && remote_catalog::PROVIDERS.contains(&route.id()) {
            public_baselines.insert(route.id().to_owned(), route.models().to_vec());
        }
        if let Some(models) = remote_catalog::overlay_chat(route.id(), route.models(), &catalogs)
            && route.replace_model_catalog(models).is_err()
        {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                "remote_model_catalog",
                SOURCE_PROVIDER,
                format!("Could not apply cached model catalog for {}", route.id()),
            ));
        }
        (route, auth)
    };
    let (provider, auth_resolver) = restore((provider, auth_resolver));
    let extra_routes = extra_routes.into_iter().map(restore).collect();
    let startup_public_catalog = (online_startup
        && (!public_baselines.is_empty() || openrouter_catalog.is_some()))
    .then(|| StartupPublicCatalog {
        config: config.clone(),
        user_dir: user_config_dir,
        store: store.clone(),
        baselines: public_baselines,
        openrouter: openrouter_catalog,
    });
    Ok(SessionProviderStartup {
        bundle: ProviderBundle {
            provider,
            auth_resolver,
            extra_routes,
            store,
            resolver,
            registry,
            diagnostics,
        },
        migrated_model: codex_model.or(copilot_model).or(openrouter_model),
        public_catalog: startup_public_catalog,
    })
}

async fn select_copilot_startup_model(
    config: &OpiConfig,
    user_config_dir: &std::path::Path,
    store: &crate::credential_store::KeychainCredentialStore,
    resolver: &CredentialResolver,
    catalogs: &remote_catalog::Catalogs,
) -> Option<String> {
    if config.startup_model_explicit
        || config.defaults.model != crate::config::DEFAULT_STARTUP_MODEL
    {
        return None;
    }
    let saved = match Adoption::read(user_config_dir, PiAccount::Copilot) {
        Ok(Some(Adoption::Imported { model })) => model,
        _ => {
            resolver.env_value(COPILOT_ENV)?;
            let anthropic_probe = std::collections::HashMap::from([(
                "anthropic".to_owned(),
                store.probe_metadata("anthropic").await,
            )]);
            let anthropic = ProviderAvailability::anthropic(
                &config.providers.anthropic.api_key_env,
                &|name| resolver.env_value(name),
                &anthropic_probe,
            );
            if anthropic.state == AvailabilityState::Present {
                return None;
            }
            config
                .pi_copilot
                .as_ref()
                .and_then(|profile| profile.saved_model(PiAccount::Copilot))
        }
    };
    let available = CopilotChatAvailability::read(store).await.ok()?;
    let builtin = crate::github_copilot::github_copilot_catalog();
    let models = remote_catalog::overlay_chat(COPILOT, &builtin, catalogs);
    crate::github_copilot::inherited_startup_model(
        saved.as_deref(),
        &available,
        models.as_deref().unwrap_or(&builtin),
    )
}

async fn select_codex_startup_model(
    config: &OpiConfig,
    user_config_dir: &std::path::Path,
    store: &crate::credential_store::KeychainCredentialStore,
) -> Option<String> {
    if config.startup_model_explicit
        || config.defaults.model != crate::config::DEFAULT_STARTUP_MODEL
    {
        return None;
    }
    let Ok(Some(Adoption::Imported { model: Some(model) })) =
        Adoption::read(user_config_dir, PiAccount::Codex)
    else {
        return None;
    };
    if store.probe_metadata(CODEX).await.kind != Some(StoredCredentialKind::OAuthToken) {
        return None;
    }
    crate::openai_codex::openai_codex_catalog()
        .iter()
        .any(|entry| entry.id == model)
        .then(|| format!("{CODEX}:{model}"))
}

async fn adopt_pi_accounts(
    config: &OpiConfig,
    store: &crate::credential_store::KeychainCredentialStore,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(profile) = config.pi_copilot.as_ref() else {
        return;
    };
    for (account, code, label) in [
        (
            PiAccount::Copilot,
            "copilot_pi_account_import",
            "GitHub Copilot",
        ),
        (PiAccount::Codex, "codex_pi_account_import", "OpenAI Codex"),
        (
            PiAccount::OpenRouter,
            "openrouter_pi_account_import",
            "OpenRouter",
        ),
    ] {
        if store.adopt_pi_account(profile, account).await.is_err() {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                code,
                SOURCE_PROVIDER,
                format!("Could not import the saved Pi {label} account. Check the Pi profile and keychain access."),
            ));
        }
    }
}

async fn product_credential_store(
    config_dir: &std::path::Path,
    backend_factory: crate::credential_store::KeyringBackendFactory,
    radius: Option<&RadiusStartup>,
) -> Arc<crate::credential_store::KeychainCredentialStore> {
    let store = crate::credential_store::keychain_store_from_factory(
        config_dir.to_owned(),
        backend_factory,
    )
    .await;
    Arc::new(if let Some(radius) = radius {
        store.with_radius_entry(radius.entry.clone())
    } else {
        store
    })
}

struct PreparedRadius {
    models: Vec<ModelInfo>,
    listed: bool,
    diagnostics: Vec<Diagnostic>,
}

async fn prepare_radius(
    radius: &RadiusStartup,
    config_dir: &std::path::Path,
    store: &Arc<crate::credential_store::KeychainCredentialStore>,
    requested: Option<&str>,
    catalog_startup: CatalogStartup,
) -> Result<PreparedRadius, ProviderBuildError> {
    use opi_ai::{CredentialStore, ModelsRefreshOptions};

    let catalog_error =
        || ProviderBuildError::Config("could not open the opi Radius model directory".into());
    tokio::fs::create_dir_all(&radius.state_dir)
        .await
        .map_err(|_| catalog_error())?;
    let catalog_path = radius.state_dir.join("models-store.json");
    let models_store = tokio::task::spawn_blocking(move || opi_ai::ModelsStore::open(catalog_path))
        .await
        .map_err(|_| catalog_error())?
        .map_err(|_| catalog_error())?;
    let catalog_missing = !models_store.snapshot().catalogs.contains_key("radius");
    let mut models = Models::new();
    models.set_models_store(models_store);
    models.set_credential_store(store.clone());
    opi_ai::providers::collection::register_builtin_radius(
        &mut models,
        Arc::new(opi_ai::auth::AmbientAuthContext),
        radius.gateway.clone(),
    )
    .map_err(|_| ProviderBuildError::Config("could not register the Radius model route".into()))?;
    let imported = radius
        .import(config_dir, &mut models, store, catalog_missing)
        .await?;
    let options = ModelsRefreshOptions {
        allow_network: false,
        ..Default::default()
    };
    models
        .refresh(options.clone())
        .await
        .map_err(|_| catalog_error())?;
    let available = store.probe("radius").await.is_present()
        || std::env::var("RADIUS_API_KEY").is_ok_and(|secret| !secret.is_empty());
    let mut diagnostics = Vec::new();
    if !imported {
        diagnostics.push(Diagnostic::new(
            Severity::Warning,
            "radius_pi_account_pending",
            SOURCE_PROVIDER,
            "Radius could not adopt the saved Pi account. Check keychain access and the saved account's gateway.",
        ));
    }
    // A one-shot invocation can use its cached selection. Long-lived sessions
    // refresh the active Radius catalog once before freezing the route set.
    if available
        && catalog_startup != CatalogStartup::Offline
        && requested.is_some_and(|id| {
            catalog_startup == CatalogStartup::Session || models.get_model("radius", id).is_none()
        })
    {
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut refresh = std::pin::pin!(models.refresh_with(
            ModelsRefreshOptions {
                allow_network: true,
                ..options
            },
            &cancel,
        ));
        let response =
            match tokio::time::timeout(std::time::Duration::from_secs(5), refresh.as_mut()).await {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    refresh.await
                }
            };
        if !response.is_ok_and(|report| {
            report.status() == opi_ai::RefreshStatus::Published
                && report
                    .entries()
                    .iter()
                    .all(|entry| !entry.outcome.is_failure())
        }) {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                "radius_catalog_refresh_failed",
                SOURCE_PROVIDER,
                "Radius could not refresh its model directory. Check the network and the saved account.",
            ));
        }
    }
    Ok(PreparedRadius {
        models: models.get_models(Some("radius")),
        listed: available || !imported,
        diagnostics,
    })
}

/// Build every other dispatchable route (every provider that can dispatch
/// except the active one) with lazy credential IO. Each route is
/// constructed eagerly (concrete adapter + lazy auth resolver); credential IO
/// happens inside the resolver at `prepare_call`, so a missing credential is
/// not a construction failure and the route is still registered. A provider
/// the user explicitly configured whose construction fails on its non-secret
/// CONFIG (bad proxy, malformed profile) is skipped with a redacted startup
/// diagnostic, so a later unknown-model failure can point back at the dropped
/// route; unconfigured optional providers and credential-class failures stay
/// silently absent.
///
/// Returns the constructed routes plus one diagnostic per skipped route.
async fn build_extra_dispatch_routes(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    registry: &OAuthProviderRegistry,
    active_provider_id: &str,
    codex_transport: Option<&Arc<opi_ai::http::HttpClient>>,
) -> (Vec<ProviderAuthPair>, Vec<Diagnostic>) {
    let mut routes = Vec::new();
    let mut skipped = Vec::new();
    for provider_id in BUILT_IN_PROVIDER_IDS {
        if *provider_id == active_provider_id {
            continue;
        }
        let route = match *provider_id {
            "github-copilot" => build_copilot(resolver, registry),
            CODEX => build_codex_oauth(config, resolver, registry, codex_transport).await,
            "anthropic" => build_anthropic_route(config, resolver, registry),
            _ => build_runtime_route(config, provider_id, resolver),
        };
        match route {
            Ok(route) => routes.push(route),
            Err(error) => note_skipped_route(config, provider_id, &error, &mut skipped),
        }
    }
    for provider_id in config.providers.custom.keys() {
        if provider_id == active_provider_id {
            continue;
        }
        match build_runtime_route(config, provider_id, resolver) {
            Ok(route) => routes.push(route),
            Err(error) => note_skipped_route(config, provider_id, &error, &mut skipped),
        }
    }
    for provider_id in config.providers.openai_compatible.keys() {
        if provider_id == active_provider_id {
            continue;
        }
        match build_runtime_route(config, provider_id, resolver) {
            Ok(route) => routes.push(route),
            Err(error) => note_skipped_route(config, provider_id, &error, &mut skipped),
        }
    }
    (routes, skipped)
}

/// Build the active provider through the production credential resolver: a
/// [`crate::credential_store::KeychainCredentialStore`] over the platform
/// keychain with env fallback, plus the built-in OAuth provider registry. Routes
/// Anthropic/Copilot/Codex to their live-auth builders, which may defer a
/// missing-credential error until stream polling. This is a convenience wrapper
/// around [`build_provider_bundle`] that selects the target-native backend
/// factory.
pub async fn build_provider_production(
    config: &OpiConfig,
    user_config_dir: std::path::PathBuf,
) -> Result<ProviderBundle, ProviderBuildError> {
    build_provider_bundle(
        config,
        user_config_dir,
        crate::credential_store::native_keyring_backend_factory(),
    )
    .await
}

/// Resolve the API-key env var name for a built-in provider, or `None` for
/// providers that do not source a single API key (bedrock).
fn api_key_env_name(config: &OpiConfig, provider_id: &str) -> Option<String> {
    match provider_id {
        "anthropic" => Some(config.providers.anthropic.api_key_env.clone()),
        "openai" => Some(resolve_env_name(
            &config.providers.openai.api_key_env,
            "OPENAI_API_KEY",
        )),
        "openrouter" => Some(resolve_env_name(
            &config.providers.openrouter.api_key_env,
            "OPENROUTER_API_KEY",
        )),
        "mistral" => Some(resolve_env_name(
            &config.providers.mistral.api_key_env,
            "MISTRAL_API_KEY",
        )),
        "openai-responses" => Some(resolve_env_name(
            &config.providers.openai_responses.api_key_env,
            "OPENAI_API_KEY",
        )),
        "google" => Some(resolve_env_name(
            &config.providers.google.api_key_env,
            "GEMINI_API_KEY",
        )),
        "azure" => Some(resolve_env_name(
            &config.providers.azure.api_key_env,
            "AZURE_OPENAI_API_KEY",
        )),
        "google-vertex" => Some(resolve_env_name(
            &config.providers.google_vertex.access_token_env,
            "VERTEX_ACCESS_TOKEN",
        )),
        _ => config
            .providers
            .custom
            .get(provider_id)
            .map(|profile| profile.api_key_env.clone()),
    }
}

/// Resolve the api-key env-var name + auth scheme for a dispatchable provider
/// that sources a single credential. Returns `None` for Bedrock's typed AWS
/// SigV4 credential chain and for unknown ids.
fn route_credentials(
    config: &OpiConfig,
    provider_id: &str,
) -> Option<(String, opi_ai::AuthScheme)> {
    match provider_id {
        "anthropic" => Some((
            config.providers.anthropic.api_key_env.clone(),
            opi_ai::AuthScheme::ApiKey,
        )),
        "openai" => Some((
            resolve_env_name(&config.providers.openai.api_key_env, "OPENAI_API_KEY"),
            opi_ai::AuthScheme::Bearer,
        )),
        "openrouter" => Some((
            resolve_env_name(
                &config.providers.openrouter.api_key_env,
                "OPENROUTER_API_KEY",
            ),
            opi_ai::AuthScheme::Bearer,
        )),
        "mistral" => Some((
            resolve_env_name(&config.providers.mistral.api_key_env, "MISTRAL_API_KEY"),
            opi_ai::AuthScheme::Bearer,
        )),
        "openai-responses" => Some((
            resolve_env_name(
                &config.providers.openai_responses.api_key_env,
                "OPENAI_API_KEY",
            ),
            opi_ai::AuthScheme::Bearer,
        )),
        "google" => Some((
            resolve_env_name(&config.providers.google.api_key_env, "GEMINI_API_KEY"),
            opi_ai::AuthScheme::ApiKey,
        )),
        "azure" => Some((
            resolve_env_name(&config.providers.azure.api_key_env, "AZURE_OPENAI_API_KEY"),
            opi_ai::AuthScheme::ApiKey,
        )),
        "google-vertex" => Some((
            resolve_env_name(
                &config.providers.google_vertex.access_token_env,
                "VERTEX_ACCESS_TOKEN",
            ),
            opi_ai::AuthScheme::Bearer,
        )),
        _ => config
            .providers
            .openai_compatible
            .get(provider_id)
            .map(|profile| {
                let default_env = profile_api_key_env_default(&profile.id);
                (
                    resolve_env_name(&profile.api_key_env, &default_env),
                    opi_ai::AuthScheme::Bearer,
                )
            }),
    }
}

/// Build a lazy per-call auth resolver for a dispatchable route.
/// Credential IO happens inside the [`CredentialAuthResolver`] at
/// `prepare_call`, not here, so a missing credential is not a construction
/// failure. Bedrock uses its own typed [`BedrockAuthResolver`] instead.
fn route_auth_resolver(
    config: &OpiConfig,
    provider_id: &str,
    resolver: &CredentialResolver,
) -> Arc<CredentialAuthResolver> {
    let (env_name, scheme) = route_credentials(config, provider_id)
        .expect("route_auth_resolver is only called for single-credential providers");
    Arc::new(CredentialAuthResolver {
        resolver: resolver.clone(),
        provider_id: provider_id.to_owned(),
        env_name,
        scheme,
    })
}

fn build_openrouter_adapter(
    config: &OpiConfig,
    catalog: Vec<ModelInfo>,
) -> Result<Box<dyn Provider>, ProviderBuildError> {
    let config = &config.providers.openrouter;
    let client = build_proxied_client(config.proxy.as_ref())?;
    let base = remote_catalog::openrouter_root(config.base_url.as_deref());
    let headers = openrouter_headers(config);
    let completions = |models| -> Box<dyn Provider> {
        Box::new(
            opi_ai::providers::openai::OpenAiChatProvider::new_for_profile(
                base.into(),
                "openrouter".into(),
                Default::default(),
                headers.clone(),
                models,
            )
            .with_shared_client(client.clone()),
        )
    };
    let (messages, chat): (Vec<_>, Vec<_>) = catalog
        .iter()
        .cloned()
        .partition(|model| model.wire_api == WireApi::AnthropicMessages);
    if messages.is_empty() {
        return validate_single_wire_provider(completions(chat), WireApi::OpenAiCompletions);
    }
    let mut routes = Vec::new();
    if !chat.is_empty() {
        routes.push((WireApi::OpenAiCompletions, completions(chat)));
    }
    let native = Box::new(opi_ai::providers::anthropic::AnthropicProvider::for_route(
        "openrouter".into(),
        messages.clone(),
        Some(base.into()),
        ProviderHeaders::try_new(headers).map_err(|e| ProviderBuildError::Config(e.to_string()))?,
        client,
        false,
    ));
    routes.push((
        WireApi::AnthropicMessages,
        opi_ai::providers::collection::builtin_route("openrouter", messages, native),
    ));
    opi_ai::providers::mapped::ApiMappedProvider::try_new("openrouter", catalog, routes)
        .map(|provider| Box::new(provider) as Box<dyn Provider>)
        .map_err(|error| ProviderBuildError::Config(error.to_string()))
}

fn openrouter_headers(config: &crate::config::OpenRouterProviderConfig) -> Vec<(String, String)> {
    vec![
        (
            "HTTP-Referer".into(),
            config
                .referer
                .as_deref()
                .unwrap_or("https://github.com/OdradekAI/opi")
                .into(),
        ),
        ("X-Title".into(), "opi".into()),
    ]
}

/// Build the concrete provider adapter for `provider_id` without resolving any
/// secret. The adapter consumes already-resolved auth at its wire
/// boundary; the secret is supplied per-call by the route's auth resolver at
/// `prepare_call`. Non-secret CONFIG errors (bad proxy, missing endpoint
/// config, unparseable profile, unknown provider) fail here; a MISSING
/// CREDENTIAL does not — the provider is still dispatchable, including
/// Bedrock's AWS credential chain.
fn build_runtime_adapter(
    config: &OpiConfig,
    provider_id: &str,
) -> Result<Box<dyn Provider>, ProviderBuildError> {
    let (provider, wire_api) = match provider_id {
        "anthropic" => {
            let client = build_proxied_client(config.providers.anthropic.proxy.as_ref())?;
            (
                Box::new(
                    opi_ai::providers::anthropic::AnthropicProvider::with_client(
                        config.providers.anthropic.base_url.clone(),
                        client,
                    ),
                ) as Box<dyn Provider>,
                WireApi::AnthropicMessages,
            )
        }
        "openai" | "openai-responses" => {
            let profile = if provider_id == "openai" {
                &config.providers.openai
            } else {
                &config.providers.openai_responses
            };
            let client = build_proxied_client(profile.proxy.as_ref())?;
            (
                Box::new(
                    opi_ai::providers::openai_responses::OpenAiResponsesProvider::with_builtin_catalog(
                        profile.base_url.clone(),
                        provider_id.into(),
                        client,
                    ),
                ) as Box<dyn Provider>,
                WireApi::OpenAiResponses,
            )
        }
        "openrouter" => {
            return build_openrouter_adapter(config, remote_catalog::openrouter_chat_models());
        }
        "mistral" => {
            let client = build_proxied_client(config.providers.mistral.proxy.as_ref())?;
            (
                Box::new(
                    opi_ai::providers::mistral::mistral_provider(
                        config.providers.mistral.base_url.clone(),
                    )
                    .with_shared_client(client),
                ) as Box<dyn Provider>,
                WireApi::OpenAiCompletions,
            )
        }
        "google" => {
            let client = build_proxied_client(config.providers.google.proxy.as_ref())?;
            let provider = opi_ai::providers::gemini::google_provider(
                config.providers.google.base_url.clone(),
                client,
            );
            (
                Box::new(provider) as Box<dyn Provider>,
                WireApi::GoogleGenerativeAi,
            )
        }
        "amazon-bedrock" => {
            let provider = build_bedrock_adapter(config)?;
            let models = provider.models().to_vec();
            (
                opi_ai::providers::collection::canonical_route("amazon-bedrock", models, provider),
                WireApi::BedrockConverseStream,
            )
        }
        "azure" => {
            let azure_config = &config.providers.azure;
            return Ok(Box::new(
                opi_ai::providers::azure_openai::AzureCatalogProvider::new(
                    azure_config.endpoint.clone(),
                    azure_config.api_version.clone(),
                    Arc::new(opi_ai::auth::AmbientAuthContext),
                    build_proxied_client(azure_config.proxy.as_ref())?,
                )?,
            ));
        }
        "google-vertex" => (
            vertex_adapter(&config.providers.google_vertex)?,
            WireApi::GoogleVertex,
        ),
        "copilot" => {
            return Err(ProviderBuildError::Config(
                "'copilot' has been renamed; use provider id 'github-copilot' (login: /login github-copilot)"
                    .into(),
            ));
        }
        "codex" => {
            return Err(ProviderBuildError::Config(
                "'codex' has been renamed; use provider id 'openai-codex' (login: /login openai-codex)"
                    .into(),
            ));
        }
        other => {
            // Custom providers may map multiple wires; they skip the single-wire
            // catalog guard.
            if let Some(profile) = config.providers.custom.get(other) {
                let headers = custom_provider_headers(&profile.models, profile.headers.clone())
                    .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
                return build_custom_provider(profile, headers)
                    .map(|p| Box::new(p) as Box<dyn Provider>);
            }
            if let Some(profile) = config.providers.openai_compatible.get(other) {
                let client = build_proxied_client(profile.proxy.as_ref())?;
                let provider = build_openai_compatible_profile(profile, client)
                    .map_err(ProviderBuildError::Config)?;
                return validate_single_wire_provider(
                    Box::new(provider),
                    WireApi::OpenAiCompletions,
                );
            }
            return Err(ProviderBuildError::Config(format!(
                "unknown provider: {other}"
            )));
        }
    };
    validate_single_wire_provider(provider, wire_api)
}

/// Build a dispatchable route (adapter + lazy auth resolver) for `provider_id`.
/// Credential IO is deferred to the resolver at `prepare_call`.
fn build_runtime_route(
    config: &OpiConfig,
    provider_id: &str,
    resolver: &CredentialResolver,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    if provider_id == "amazon-bedrock" {
        return build_bedrock(config, resolver);
    }
    if provider_id == "google-vertex" {
        return build_vertex_route(config, resolver);
    }
    if let Some(profile) = config.providers.custom.get(provider_id) {
        let headers = custom_provider_headers(&profile.models, profile.headers.clone())
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
        let (fixed, options) = headers.into_chat_options();
        let provider = build_custom_provider(profile, fixed)?;
        let auth = configured_auth::ConfiguredAuthResolver::new(profile, resolver.clone(), options);
        return Ok((Box::new(provider), Arc::new(auth)));
    }
    let provider = build_runtime_adapter(config, provider_id)?;
    let auth_resolver = route_auth_resolver(config, provider_id, resolver);
    Ok((provider, auth_resolver))
}

/// Test/diagnostic seam over [`build_runtime_route`] (the crate-private
/// policy owner); production callers go through the harness collection
/// builder.
#[doc(hidden)]
pub fn build_runtime_route_for_tests(
    config: &OpiConfig,
    provider_id: &str,
    resolver: &CredentialResolver,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    build_runtime_route(config, provider_id, resolver)
}

use opi_ai::auth::adc::native::{AdcNativeOwner, AdcResolutionError, ScopedAdcEnv};

/// Lazy per-call auth resolver for the vertex route.
///
/// Source precedence follows the pinned provider contract: a stored
/// credential or `GOOGLE_CLOUD_API_KEY` selects API-key Express auth; the
/// configured access-token env selects a static Bearer; otherwise the ADC
/// native chain (explicit `GOOGLE_APPLICATION_CREDENTIALS` file, then the
/// portable well-known file) exchanges a Bearer at `prepare_call`. Missing
/// configured credentials report [`ProviderError::CredentialNeeded`] and
/// never trigger metadata discovery; a selected ADC file that cannot be read
/// or parsed fails typed before any generation send.
struct VertexAuthResolver {
    resolver: CredentialResolver,
    access_token_env: String,
    bearer_scope_configured: bool,
    /// Shared ADC owner: cross-call token cache (fixed 5-minute eager
    /// window) and in-place refresh-token rotation without rewriting the
    /// credentials file.
    adc: Arc<AdcNativeOwner>,
}

impl opi_ai::AuthResolver for VertexAuthResolver {
    fn check_configuration(
        &self,
    ) -> Option<opi_ai::BoxAuthFuture<'_, Result<bool, ProviderError>>> {
        Some(Box::pin(async move {
            if self
                .resolver
                .resolve_api_key("google-vertex", "GOOGLE_CLOUD_API_KEY")
                .await
                .map_err(|error| {
                    ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
                        format!("credential store error: {error}"),
                    ))
                })?
                .is_some()
            {
                return Ok(true);
            }
            if !self.bearer_scope_configured {
                return Ok(false);
            }
            if self.resolver.env_value(&self.access_token_env).is_some() {
                return Ok(true);
            }
            self.adc.check_configured().map_err(map_vertex_adc_error)
        }))
    }

    fn resolve<'a>(
        &'a self,
    ) -> opi_ai::BoxAuthFuture<'a, Result<opi_ai::ResolvedAuth, ProviderError>> {
        Box::pin(async move { self.resolve_inner().await })
    }
}

impl VertexAuthResolver {
    async fn resolve_inner(&self) -> Result<opi_ai::ResolvedAuth, ProviderError> {
        // Stored credential first, then GOOGLE_CLOUD_API_KEY (Gemini keys are
        // never reused for Vertex).
        if let Some(key) = self
            .resolver
            .resolve_api_key("google-vertex", "GOOGLE_CLOUD_API_KEY")
            .await
            .map_err(|error| {
                ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
                    format!("credential store error: {error}"),
                ))
            })?
        {
            let provenance = key.provenance();
            return Ok(opi_ai::ResolvedAuth {
                env: Default::default(),
                scheme: opi_ai::AuthScheme::ApiKey,
                secret: key.value,
                base_url: None,
                account_id: None,
                provenance,
            });
        }
        // Configured static access token (default VERTEX_ACCESS_TOKEN).
        if let Some(token) = self.resolver.env_value(&self.access_token_env) {
            return Ok(opi_ai::ResolvedAuth {
                env: Default::default(),
                scheme: opi_ai::AuthScheme::Bearer,
                secret: secrecy::SecretString::from(token),
                base_url: None,
                account_id: None,
                provenance: opi_ai::AuthProvenance {
                    source: opi_ai::AuthProvenanceSource::Environment {
                        name: self.access_token_env.clone(),
                    },
                    fallback: opi_ai::AuthFallback::NotAttempted,
                },
            });
        }
        // ADC native chain; NotConfigured is a missing credential, every
        // configured-but-failing source is a typed failure.
        let token = self
            .adc
            .resolve_token()
            .await
            .map_err(map_vertex_adc_error)?;
        Ok(opi_ai::ResolvedAuth {
            env: Default::default(),
            scheme: opi_ai::AuthScheme::Bearer,
            secret: token.access_token,
            base_url: None,
            account_id: None,
            provenance: opi_ai::AuthProvenance {
                source: opi_ai::AuthProvenanceSource::Adc {
                    source: token.source,
                },
                fallback: opi_ai::AuthFallback::NotAttempted,
            },
        })
    }
}

fn map_vertex_adc_error(error: AdcResolutionError) -> ProviderError {
    match error {
        AdcResolutionError::NotConfigured => ProviderError::CredentialNeeded {
            provider_id: "google-vertex".into(),
        },
        other => ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
            other.safe_summary(),
        )),
    }
}

/// Build the vertex dispatchable route: the real adapter plus the lazy
/// multi-source auth resolver.
fn build_vertex_route(
    config: &OpiConfig,
    resolver: &CredentialResolver,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    use opi_ai::auth::adc::native::{
        AdcAuthSelection, AdcNativeOwner, ReqwestAdcTransport, SystemAdcClock,
    };

    let vertex_config = &config.providers.google_vertex;
    let provider = vertex_adapter(vertex_config)?;
    let adc = Arc::new(
        AdcNativeOwner::new(
            AdcAuthSelection::Auto,
            Arc::new(ReqwestAdcTransport::new()),
            Arc::new(SystemAdcClock),
        )
        .with_scoped(ScopedAdcEnv::default())
        .with_mutation_queue(resolver.mutation_queue()),
    );
    let auth_resolver = Arc::new(VertexAuthResolver {
        resolver: resolver.clone(),
        access_token_env: resolve_env_name(&vertex_config.access_token_env, "VERTEX_ACCESS_TOKEN"),
        bearer_scope_configured: vertex_bearer_scope_configured(vertex_config),
        adc,
    });
    Ok((provider, auth_resolver))
}

fn vertex_project_location(
    config: &crate::config::VertexProviderConfig,
) -> Result<Option<(&str, &str)>, &'static str> {
    match (config.project.as_deref(), config.location.as_deref()) {
        (Some(project), Some(location)) => Ok(Some((project, location))),
        (None, None) => Ok(None),
        (Some(_), None) => Err("vertex provider requires location when project is set"),
        (None, Some(_)) => Err("vertex provider requires project when location is set"),
    }
}

fn vertex_bearer_scope_configured(config: &crate::config::VertexProviderConfig) -> bool {
    vertex_project_location(config)
        .ok()
        .flatten()
        .is_some_and(|(project, location)| {
            !project.trim().is_empty() && !location.trim().is_empty()
        })
}

fn vertex_adapter(
    config: &crate::config::VertexProviderConfig,
) -> Result<Box<dyn Provider>, ProviderBuildError> {
    let project_location = vertex_project_location(config)
        .map_err(|message| ProviderBuildError::Config(message.into()))?
        .map(|(project, location)| (project.to_owned(), location.to_owned()));
    Ok(Box::new(opi_ai::providers::vertex::google_vertex_provider(
        project_location,
        config.base_url.clone(),
        build_proxied_client(config.proxy.as_ref())?,
    )))
}

struct BedrockAuthResolver {
    config: Arc<BedrockProviderConfig>,
    /// Cross-call source cache: single-flight lookups, the 5-minute/30-second
    /// refresh windows, and near-expiry background refreshes registered with
    /// the same credential mutation owner used by the product store.
    source_cache: Arc<AwsSourceCache>,
    /// Shared source transport (also the passive-refresh dependency).
    transport: Arc<ReqwestSourceTransport>,
}

/// Process-wide clock/jti singletons for the Bedrock source chain.
static SYSTEM_SOURCE_CLOCK: SystemSourceClock = SystemSourceClock;
static RANDOM_DPPO_JTI: RandomDpopJti = RandomDpopJti;

impl opi_ai::AuthResolver for BedrockAuthResolver {
    fn resolve<'a>(
        &'a self,
    ) -> opi_ai::BoxAuthFuture<'a, Result<opi_ai::ResolvedAuth, ProviderError>> {
        Box::pin(async move {
            resolve_bedrock_auth(&self.config, &self.source_cache, &self.transport).await
        })
    }
}

async fn resolve_bedrock_auth(
    bedrock_config: &BedrockProviderConfig,
    source_cache: &Arc<AwsSourceCache>,
    source_transport: &Arc<ReqwestSourceTransport>,
) -> Result<opi_ai::ResolvedAuth, ProviderError> {
    use opi_ai::auth::AmbientAuthContext;
    use opi_ai::auth::aws::local::{
        AwsAuthSelection, AwsLocalChainInput, ScopedAwsEnv, resolve_local_aws_auth,
    };
    use opi_ai::auth::aws::process::{CredentialProcessPolicy, SpawnedCredentialProcess};

    // The configured pair is a selected typed source: attempted-but-incomplete
    // fails closed and never falls through to ambient sources.
    let configured_attempted = bedrock_config.access_key_id.is_some()
        || bedrock_config.secret_access_key_env.is_some()
        || bedrock_config.session_token_env.is_some();

    let session_token = bedrock_config
        .session_token_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok());
    let session_token_env = session_token
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .and(bedrock_config.session_token_env.as_deref())
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned);

    let selection = if configured_attempted {
        let secret_key = bedrock_config
            .secret_access_key_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok());
        let configured_access_key = bedrock_config
            .access_key_id
            .as_ref()
            .map(ExposeSecret::expose_secret);
        if !complete_bedrock_credential_pair(configured_access_key, secret_key.as_deref()) {
            return Err(map_bedrock_resolution_error(
                opi_ai::auth::aws::local::CredentialResolutionError::IncompleteSource {
                    credential_source: opi_ai::auth::aws::local::CredentialSource::ExplicitConfig,
                },
            ));
        }
        AwsAuthSelection::SigV4(opi_ai::AwsSigV4Credentials {
            access_key_id: bedrock_config.access_key_id.clone().unwrap_or_default(),
            secret_access_key: secrecy::SecretString::from(secret_key.unwrap_or_default()),
            session_token: session_token
                .filter(|token| !token.trim().is_empty())
                .map(secrecy::SecretString::from),
            region: bedrock_config
                .region
                .clone()
                .filter(|region| !region.trim().is_empty())
                .unwrap_or_else(|| "us-east-1".to_owned()),
            expires_at: None,
        })
    } else {
        let env_profile = std::env::var("AWS_PROFILE").ok();
        match select_bedrock_profile(bedrock_config.profile.as_deref(), env_profile.as_deref()) {
            Some(profile) => AwsAuthSelection::Profile(profile.to_owned()),
            None => AwsAuthSelection::Auto,
        }
    };

    let ambient = AmbientAuthContext;
    let credentials_file = aws_credentials_path();
    let config_file = aws_config_path();
    let process = SpawnedCredentialProcess::with_policy(CredentialProcessPolicy::default());
    let sso_cache_dir = aws_sso_cache_dir();
    let login_cache_dir = aws_login_cache_dir();
    // Real auth-source HTTP transport: STS/web-identity/ECS/IMDS/SSO/SignIn
    // legs run on the controlled client with redirects disabled; no
    // presenter is injected at the product boundary, so profile-required
    // MFA terminates typed instead of prompting.
    let input = AwsLocalChainInput {
        selection,
        scoped: ScopedAwsEnv::empty(),
        ambient: &ambient,
        credentials_file: credentials_file.as_deref(),
        config_file: config_file.as_deref(),
        process: &process,
        transport: source_transport.as_ref(),
        mfa: None,
        sts_endpoint: None,
        source_cache: Some(source_cache.as_ref()),
        clock: &SYSTEM_SOURCE_CLOCK,
        dpop_jti: &RANDOM_DPPO_JTI,
        sso_cache_dir: sso_cache_dir.as_deref(),
        login_cache_dir: login_cache_dir.as_deref(),
        sso_endpoint: None,
        oidc_endpoint: None,
        signin_endpoint: None,
        region: bedrock_config.region.as_deref(),
        default_region: "us-east-1",
    };
    let mut auth = resolve_local_aws_auth(&input)
        .await
        .map_err(map_bedrock_resolution_error)?;
    if configured_attempted {
        let secret_access_key_env = bedrock_config
            .secret_access_key_env
            .clone()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| {
                ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
                    "configured Bedrock credential source is incomplete",
                ))
            })?;
        auth.provenance.source = opi_ai::AuthProvenanceSource::AwsSigV4 {
            source: opi_ai::AwsCredentialSource::ConfiguredEnvironment {
                secret_access_key_env,
                session_token_env,
            },
        };
    }
    Ok(auth)
}

fn map_bedrock_resolution_error(
    error: opi_ai::auth::aws::local::CredentialResolutionError,
) -> ProviderError {
    match error {
        opi_ai::auth::aws::local::CredentialResolutionError::Exhausted => {
            ProviderError::CredentialNeeded {
                provider_id: "amazon-bedrock".into(),
            }
        }
        other => ProviderError::Config(other.into_safe_provider_summary()),
    }
}

fn complete_bedrock_credential_pair(access_key_id: Option<&str>, secret_key: Option<&str>) -> bool {
    access_key_id.is_some_and(|value| !value.trim().is_empty())
        && secret_key.is_some_and(|value| !value.trim().is_empty())
}

fn build_bedrock_adapter(config: &OpiConfig) -> Result<Box<dyn Provider>, ProviderBuildError> {
    let bedrock_config = &config.providers.amazon_bedrock;
    let client = build_proxied_client(bedrock_config.proxy.as_ref())?;
    let provider =
        opi_ai::providers::bedrock::BedrockProvider::new(bedrock_config.base_url.clone(), client);
    let models = provider.models().to_vec();
    // The adapter keeps its historical id; routes publish the canonical one.
    Ok(opi_ai::providers::collection::canonical_route(
        "amazon-bedrock",
        models,
        Box::new(provider),
    ))
}

fn build_bedrock(
    config: &OpiConfig,
    resolver: &CredentialResolver,
) -> Result<ProviderAuthPair, ProviderBuildError> {
    let provider = build_bedrock_adapter(config)?;
    // Source rotations and credential writes share the bundle's store owner,
    // so every attached collection observes the same mutation cutoff.
    let transport = Arc::new(ReqwestSourceTransport::new());
    let source_cache = Arc::new(
        AwsSourceCache::with_mutation_queue(resolver.mutation_queue()).with_passive_deps(Arc::new(
            opi_ai::auth::aws::cache::PassiveRefreshDeps {
                transport: transport.clone(),
                clock: Arc::new(SystemSourceClock),
                jti: Arc::new(RandomDpopJti),
            },
        )),
    );
    let auth: Arc<dyn opi_ai::AuthResolver> = Arc::new(BedrockAuthResolver {
        config: Arc::new(config.providers.amazon_bedrock.clone()),
        source_cache,
        transport,
    });
    Ok((provider, auth))
}

/// Apply the production single-wire catalog guard before returning a provider
/// to a caller that can register it for prepared dispatch.
#[doc(hidden)]
pub fn validate_single_wire_provider(
    provider: Box<dyn Provider>,
    expected_wire: WireApi,
) -> Result<Box<dyn Provider>, ProviderBuildError> {
    validate_single_wire_models(provider.id(), expected_wire, provider.models())?;
    Ok(provider)
}

/// Validate a single-wire production factory catalog before the provider can
/// issue a request.
#[doc(hidden)]
pub fn validate_single_wire_models(
    provider_id: &str,
    expected_wire: WireApi,
    models: &[ModelInfo],
) -> Result<(), ProviderError> {
    for model in models {
        model.validate().map_err(|error| match error {
            opi_ai::ModelInfoError::WireCompatMismatch {
                model_id,
                wire_api,
                compat_wire,
            } => ProviderError::WireCompatMismatch {
                model_id,
                wire_api,
                compat_wire,
            },
            other => ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
                other.to_string(),
            )),
        })?;
        if model.wire_api != expected_wire {
            return Err(ProviderError::MissingWireRoute {
                provider_id: provider_id.to_owned(),
                wire_api: model.wire_api,
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Auth + compat descriptor mapping (the auth-seam policy)
// ---------------------------------------------------------------------------

/// Derive the redacted auth descriptor a config-sourced built-in provider
/// reports through the collection. Returns `None` for ids that are not
/// config-sourced built-ins (e.g. extension-supplied provider ids).
///
/// Bedrock resolves credentials from several sources (env/profile/file); the
/// descriptor reflects its primary env var (`AWS_ACCESS_KEY_ID`) for redacted
/// status reporting and does not gate dispatch.
pub fn auth_descriptor_for(config: &OpiConfig, provider_id: &str) -> Option<AuthDescriptor> {
    let env_var = match provider_id {
        "anthropic" => config.providers.anthropic.api_key_env.clone(),
        "openai" => resolve_env_name(&config.providers.openai.api_key_env, "OPENAI_API_KEY"),
        "openrouter" => resolve_env_name(
            &config.providers.openrouter.api_key_env,
            "OPENROUTER_API_KEY",
        ),
        "mistral" => resolve_env_name(&config.providers.mistral.api_key_env, "MISTRAL_API_KEY"),
        "openai-responses" => resolve_env_name(
            &config.providers.openai_responses.api_key_env,
            "OPENAI_API_KEY",
        ),
        "google" => resolve_env_name(&config.providers.google.api_key_env, "GEMINI_API_KEY"),
        "azure" => resolve_env_name(&config.providers.azure.api_key_env, "AZURE_OPENAI_API_KEY"),
        "google-vertex" => resolve_env_name(
            &config.providers.google_vertex.access_token_env,
            "VERTEX_ACCESS_TOKEN",
        ),
        "amazon-bedrock" => "AWS_ACCESS_KEY_ID".to_string(),
        _ => return None,
    };
    // API-key providers (everything except Bedrock's AWS
    // credential chain) describe their credential as keychain-sourced when the
    // user selects the keychain backend. The descriptor is secret-free; the
    // redacted probe state is injected separately by the caller.
    if config.defaults.credential_backend == Some(crate::config::CredentialBackendSource::Keychain)
        && provider_id != "amazon-bedrock"
    {
        Some(AuthDescriptor::StoreCredential {
            key: provider_id.to_owned(),
            display_source: format!("keychain opi:{provider_id}"),
        })
    } else {
        Some(AuthDescriptor::EnvApiKey { env_var })
    }
}

/// Derive the auth descriptor for a user-declared openai_compatible profile.
pub fn auth_descriptor_for_profile(profile: &OpenAiCompatibleProviderConfig) -> AuthDescriptor {
    let default = profile_api_key_env_default(&profile.id);
    let env_var = resolve_env_name(&profile.api_key_env, &default);
    AuthDescriptor::EnvApiKey { env_var }
}

/// Compat metadata for a built-in provider id. Built-ins do not carry
/// user-declared openai_compatible profile flags at the collection level.
pub fn compat_metadata_for(provider_id: &str) -> CompatMetadata {
    match provider_id {
        "openai" | "openrouter" | "mistral" => CompatMetadata {
            openai_compatible: true,
            profile: Some(provider_id.to_owned()),
        },
        _ => CompatMetadata::default(),
    }
}

/// Compat metadata for a user-declared openai_compatible profile.
pub fn compat_metadata_for_profile(profile: &OpenAiCompatibleProviderConfig) -> CompatMetadata {
    CompatMetadata {
        openai_compatible: true,
        profile: Some(profile.id.clone()),
    }
}

// ---------------------------------------------------------------------------
// Collection assembly
// ---------------------------------------------------------------------------

/// Build the provider collection for `--list-models` from CLI config + env.
///
/// Each config-sourced provider that successfully constructs is registered
/// through [`Models::register`] with its derived auth descriptor
/// and compatibility metadata, so listing routes through the collection/auth
/// seam. Providers with missing credentials are skipped silently; broken
/// config (e.g. invalid proxy) is fatal.
pub fn build_collection_for_listing(
    config: &OpiConfig,
    store_probe: &std::collections::HashMap<String, opi_ai::CredentialSource>,
) -> Result<Models, ListModelsError> {
    let store_probe = metadata_probes_from_sources(store_probe);
    build_collection_for_listing_with_probes(
        config,
        &store_probe,
        &remote_catalog::Catalogs::new(),
        None,
        None,
    )
}

fn build_collection_for_listing_with_probes(
    config: &OpiConfig,
    store_probe: &std::collections::HashMap<
        String,
        crate::credential_store::CredentialMetadataProbe,
    >,
    catalogs: &remote_catalog::Catalogs,
    openrouter: Option<&[ModelInfo]>,
    mut copilot_availability: Option<CopilotChatAvailability>,
) -> Result<Models, ListModelsError> {
    let mut collection = Models::new();
    for provider_id in BUILT_IN_PROVIDER_IDS {
        let availability = provider_availability(
            config,
            provider_id,
            &|name| std::env::var(name).ok(),
            store_probe,
        )
        .expect("built-in provider has availability policy");
        if !availability.listing_available() {
            continue;
        }
        let mut provider = build_list_models_metadata(config, provider_id)?;
        if *provider_id == COPILOT {
            provider.copilot_availability = copilot_availability.take();
        }
        if *provider_id == "openrouter"
            && let Some(models) = openrouter
        {
            provider.models = models.to_vec();
        } else if let Some(models) =
            remote_catalog::overlay_chat(provider_id, provider.models(), catalogs)
        {
            provider.models = models;
        }
        // Preserve the store descriptor only when the live source selection
        // actually chose a compatible stored credential.
        let auth = match (
            availability.source_is_keychain(),
            auth_descriptor_for(config, provider_id),
        ) {
            (true, Some(store_auth @ AuthDescriptor::StoreCredential { .. })) => store_auth,
            _ => AuthDescriptor::Resolved {
                source: if *provider_id == "amazon-bedrock" {
                    "aws credential chain".to_owned()
                } else {
                    availability.label.clone()
                },
            },
        };
        let compat = compat_metadata_for(provider_id);
        if let Err(e) = collection.register(Box::new(provider), auth.clone(), compat) {
            return Err(ListModelsError::Config(format!(
                "provider registration failed: {e}"
            )));
        }
        if matches!(auth, AuthDescriptor::StoreCredential { .. }) {
            let source = store_probe
                .get(*provider_id)
                .map(|probe| probe.source.clone())
                .unwrap_or(opi_ai::CredentialSource::Absent);
            collection.set_probe(provider_id, source);
        }
    }
    for profile in config.providers.openai_compatible.values() {
        // Registration is configuration-shaped only: every config-valid
        // profile registers with its real env descriptor, and the SDK
        // configuration check (`Models::get_available` over `check_auth`)
        // decides availability on demand through the ambient source.
        let _ = build_proxied_client_for_listing(profile.proxy.as_ref())?;
        let models = openai_compatible_model_catalog(profile).map_err(ListModelsError::Config)?;
        let provider = ListingMetadataProvider::new(profile.id.clone(), models);
        let auth = auth_descriptor_for_profile(profile);
        let compat = compat_metadata_for_profile(profile);
        if let Err(e) = collection.register(Box::new(provider), auth, compat) {
            return Err(ListModelsError::Config(format!(
                "profile registration failed: {e}"
            )));
        }
    }
    for profile in config.providers.custom.values() {
        let availability = provider_availability(
            config,
            &profile.id,
            &|name| std::env::var(name).ok(),
            store_probe,
        )
        .expect("configured custom provider has availability policy");
        if !availability.listing_available() {
            continue;
        }
        let _ = build_proxied_client_for_listing(profile.proxy.as_ref())?;
        let provider = ListingMetadataProvider::new(profile.id.clone(), profile.models.clone());
        let auth = AuthDescriptor::Resolved {
            source: availability.label,
        };
        if let Err(error) = collection.register(Box::new(provider), auth, CompatMetadata::default())
        {
            return Err(ListModelsError::Config(format!(
                "custom provider registration failed: {error}"
            )));
        }
    }
    Ok(collection)
}

/// Delete one provider's stored credential through the SDK management layer.
///
/// Builds a management collection with the store attached and delegates to
/// [`opi_ai::Models::logout`], whose acknowledgement means exactly "the
/// selected local store confirmed the entry is gone": no environment variable
/// is unset, no remote session is revoked, and other providers' entries stay
/// untouched. Store failures surface as typed product diagnostics.
pub async fn logout_stored_credential(
    store: &crate::credential_store::KeychainCredentialStore,
    provider_id: &str,
) -> Result<(), ProviderError> {
    let collection = Models::new();
    collection
        .logout(store, provider_id)
        .await
        .map_err(|error| {
            // Stable, non-secret diagnostics: the typed ModelsError text carries
            // provider ids and backend reasons, never credential material.
            ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
                format!("logout failed for {error}"),
            ))
        })
}

/// List model entries for providers whose source configuration checks out.
///
/// Drives `--list-models` availability through the SDK management layer
/// ([`opi_ai::Models::get_available`] over [`opi_ai::Models::check_auth`]):
/// registered-but-unconfigured providers (for example compatible profiles
/// whose API-key environment variable is unset) are filtered on demand.
pub async fn available_model_entries(
    collection: &Models,
) -> Result<Vec<crate::model_listing::ModelEntry>, String> {
    let available = collection
        .get_available(None)
        .await
        .map_err(|error| error.to_string())?;
    Ok(available
        .into_iter()
        .map(|(provider_id, model)| crate::model_listing::ModelEntry {
            provider_id,
            model_id: model.id,
            display_name: model.display_name,
        })
        .collect())
}

/// Probe stored credential presence, then build a metadata-only listing collection.
pub async fn build_collection_for_listing_with_store(
    config: &OpiConfig,
    store: &dyn crate::credential_store::CredentialMetadataStore,
) -> Result<Models, ListModelsError> {
    build_collection_for_listing_with_catalogs(
        config,
        store,
        &remote_catalog::Catalogs::new(),
        None,
        None,
    )
    .await
}

async fn build_collection_for_listing_with_catalogs(
    config: &OpiConfig,
    store: &dyn crate::credential_store::CredentialMetadataStore,
    catalogs: &remote_catalog::Catalogs,
    openrouter: Option<&[ModelInfo]>,
    copilot_availability: Option<CopilotChatAvailability>,
) -> Result<Models, ListModelsError> {
    let provider_ids = BUILT_IN_PROVIDER_IDS
        .iter()
        .filter(|provider_id| !matches!(**provider_id, "github-copilot" | "openai-codex"))
        .map(|provider_id| (*provider_id).to_owned())
        .chain(config.providers.custom.keys().cloned());
    let probes = crate::credential_store::collect_credential_probes(store, provider_ids).await;
    build_collection_for_listing_with_probes(
        config,
        &probes,
        catalogs,
        openrouter,
        copilot_availability,
    )
}

pub(crate) async fn openrouter_account(
    config: &OpiConfig,
    resolver: &CredentialResolver,
) -> Result<Option<remote_catalog::OpenRouterAccount>, opi_ai::CredentialStoreError> {
    let profile = &config.providers.openrouter;
    let env_name = resolve_env_name(&profile.api_key_env, "OPENROUTER_API_KEY");
    Ok(resolver
        .resolve_api_key("openrouter", &env_name)
        .await?
        .map(|key| remote_catalog::OpenRouterAccount::new(profile.base_url.as_deref(), key.value)))
}

async fn select_openrouter_startup_model(
    config: &OpiConfig,
    user_dir: &Path,
    resolver: &CredentialResolver,
    cached: Option<&(remote_catalog::OpenRouterAccount, Vec<ModelInfo>)>,
) -> Option<String> {
    if config.startup_model_explicit
        || config.defaults.model != crate::config::DEFAULT_STARTUP_MODEL
    {
        return None;
    }
    let Adoption::Imported { model: Some(model) } =
        Adoption::read(user_dir, PiAccount::OpenRouter).ok()??
    else {
        return None;
    };
    openrouter_account(config, resolver).await.ok()??;
    let known = match cached {
        Some((_, models)) => models.iter().any(|entry| entry.id == model),
        None => remote_catalog::openrouter_chat_models()
            .iter()
            .any(|entry| entry.id == model),
    };
    known.then(|| format!("openrouter:{model}"))
}

async fn cached_openrouter(
    config: &OpiConfig,
    resolver: &CredentialResolver,
    user_dir: &std::path::Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<(remote_catalog::OpenRouterAccount, Vec<ModelInfo>)> {
    if !remote_catalog::OpenRouterAccount::has_cache(user_dir) {
        return None;
    }
    let account = openrouter_account(config, resolver).await.ok().flatten()?;
    match account.cached_models(user_dir) {
        Ok(models) => models.map(|models| (account, models)),
        Err(_) => {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                "remote_model_catalog",
                SOURCE_PROVIDER,
                "Could not read the cached OpenRouter account catalog. Using built-in models.",
            ));
            None
        }
    }
}

fn cached_remote_catalogs(
    user_config_dir: &std::path::Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> remote_catalog::Catalogs {
    match remote_catalog::read(user_config_dir) {
        Ok(catalogs) => catalogs,
        Err(_) => {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                "remote_model_catalog",
                SOURCE_PROVIDER,
                "Could not read the cached model catalog. Using built-in models.",
            ));
            remote_catalog::Catalogs::new()
        }
    }
}

/// Run the explicit product catalog refresh with a 15-second total deadline.
/// Public catalogs require only provider configuration. OpenRouter also uses
/// the current local key to request a separate account catalog.
#[doc(hidden)]
pub async fn refresh_model_catalogs(
    config: &OpiConfig,
    user_config_dir: &std::path::Path,
    backend_factory: crate::credential_store::KeyringBackendFactory,
    force: bool,
    token: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    let remote = remote_catalog::RemoteCatalog::production().map_err(|error| error.to_string())?;
    refresh_model_catalogs_with(
        config,
        user_config_dir,
        backend_factory,
        force,
        token,
        &remote,
    )
    .await
}

pub(crate) async fn refresh_model_catalogs_with(
    config: &OpiConfig,
    user_config_dir: &std::path::Path,
    backend_factory: crate::credential_store::KeyringBackendFactory,
    force: bool,
    token: &tokio_util::sync::CancellationToken,
    remote: &remote_catalog::RemoteCatalog,
) -> Result<(), String> {
    let refresh = async {
        let store = product_credential_store(user_config_dir, backend_factory, None).await;
        let providers = configured_remote_catalog_providers(config, store.as_ref()).await;
        let personalized = async {
            if let Some(profile) = config.pi_copilot.as_ref() {
                store
                    .adopt_pi_account(profile, PiAccount::OpenRouter)
                    .await
                    .map_err(|_| {
                        "could not import the saved Pi OpenRouter credential".to_owned()
                    })?;
            }
            let resolver = CredentialResolver::production(store.clone());
            if let Some(account) = openrouter_account(config, &resolver)
                .await
                .map_err(|_| "could not read the local OpenRouter credential".to_owned())?
            {
                let client = build_proxied_client(config.providers.openrouter.proxy.as_ref())
                    .map_err(|_| "could not configure the OpenRouter HTTP client".to_owned())?;
                remote
                    .refresh_openrouter(user_config_dir, &account, &client, token)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok::<(), String>(())
        };
        let (report, personalized) = tokio::join!(
            remote.refresh(user_config_dir, &providers, force, token),
            personalized,
        );
        let mut report = report.map_err(|error| error.to_string())?;
        if report.cancelled {
            return Err("Model catalog refresh cancelled".to_owned());
        }
        if let Err(reason) = personalized {
            report.errors.insert("openrouter".into(), reason);
        }
        if report.errors.is_empty() {
            return Ok(());
        }
        let failures = report
            .errors
            .into_iter()
            .map(|(provider, reason)| format!("{provider}: {reason}"))
            .collect::<Vec<_>>();
        Err(format!(
            "Could not refresh model catalogs ({})",
            failures.join(", ")
        ))
    };
    tokio::select! {
        biased;
        _ = token.cancelled() => Err("Model catalog refresh cancelled".to_owned()),
        result = tokio::time::timeout(remote_catalog::REFRESH_TIMEOUT, refresh) => {
            result.map_err(|_| "Model catalog refresh timed out".to_owned())?
        }
    }
}

pub(crate) async fn configured_remote_catalog_providers(
    config: &OpiConfig,
    store: &dyn crate::credential_store::CredentialMetadataStore,
) -> Vec<String> {
    let ids = remote_catalog::PROVIDERS
        .iter()
        .copied()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let probes = crate::credential_store::collect_credential_probes(store, ids).await;
    remote_catalog::PROVIDERS
        .iter()
        .filter_map(|id| {
            let availability =
                provider_availability(config, id, &|name| std::env::var(name).ok(), &probes)?;
            (availability.state == AvailabilityState::Present).then(|| (*id).to_owned())
        })
        .collect()
}

/// Production model-listing command core: create the backend inside the
/// command path and retain its native-store owner while presence probes run.
#[doc(hidden)]
pub async fn build_collection_for_listing_command(
    config: &OpiConfig,
    user_config_dir: std::path::PathBuf,
    backend_factory: crate::credential_store::KeyringBackendFactory,
) -> Result<Models, ListModelsError> {
    build_listing_with_radius(config, user_config_dir, backend_factory)
        .await
        .map(|(collection, _)| collection)
}

/// Product model-list command including cached catalogs and diagnostics.
#[doc(hidden)]
pub async fn build_listing_with_radius(
    config: &OpiConfig,
    user_config_dir: std::path::PathBuf,
    backend_factory: crate::credential_store::KeyringBackendFactory,
) -> Result<(Models, Vec<Diagnostic>), ListModelsError> {
    let config_error = |error: ProviderBuildError| ListModelsError::Config(error.to_string());
    let radius = RadiusStartup::from_config(config, &user_config_dir).map_err(config_error)?;
    let store = product_credential_store(&user_config_dir, backend_factory, radius.as_ref()).await;
    let mut diagnostics = Vec::new();
    adopt_pi_accounts(config, &store, &mut diagnostics).await;
    let catalogs = cached_remote_catalogs(&user_config_dir, &mut diagnostics);
    let resolver = CredentialResolver::production(store.clone());
    let openrouter = cached_openrouter(config, &resolver, &user_config_dir, &mut diagnostics).await;
    let copilot_availability = CopilotChatAvailability::read(store.as_ref())
        .await
        .unwrap_or_else(|_| {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                "copilot_account_catalog",
                SOURCE_PROVIDER,
                "Could not read the saved GitHub Copilot account for model listing.",
            ));
            CopilotChatAvailability::Unavailable
        });
    let mut collection = build_collection_for_listing_with_catalogs(
        config,
        store.as_ref(),
        &catalogs,
        openrouter.as_ref().map(|(_, models)| models.as_slice()),
        Some(copilot_availability),
    )
    .await?;
    let Some(radius) = radius else {
        return Ok((collection, diagnostics));
    };
    let prepared = prepare_radius(
        &radius,
        &user_config_dir,
        &store,
        None,
        CatalogStartup::Offline,
    )
    .await
    .map_err(config_error)?;
    if prepared.listed {
        collection
            .register(
                Box::new(ListingMetadataProvider::new("radius", prepared.models)),
                AuthDescriptor::Resolved {
                    source: "local Radius directory".into(),
                },
                CompatMetadata::default(),
            )
            .map_err(|error| ListModelsError::Config(error.to_string()))?;
    }
    diagnostics.extend(prepared.diagnostics);
    Ok((collection, diagnostics))
}

#[cfg(test)]
#[path = "github_copilot/profile_replay.rs"]
mod pi_copilot_replay;

#[cfg(test)]
#[path = "openai_codex/profile_replay.rs"]
mod pi_codex_replay;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Arc, Mutex};

    use super::{build_bedrock, build_collection_for_listing_command, resolve_bedrock_auth};
    use crate::config::{BedrockProviderConfig, OpiConfig};
    use crate::credential_store::{CredentialResolver, FakeKeyringBackend};
    use crate::doctor::{DoctorContext, DoctorScope, run_doctor};

    static BEDROCK_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn copilot_provider_status_uses_the_allowed_credential_source() {
        use opi_ai::CredentialSource;

        use super::{AvailabilityState, COPILOT, COPILOT_ENV, provider_availability};
        use crate::credential_store::{
            CredentialMetadataProbe, CredentialProbeFailure, StoredCredentialKind,
        };

        let config = OpiConfig::default();
        let lookup = |name: &str| (name == COPILOT_ENV).then(|| "synthetic-env".to_owned());
        let status = |probe: CredentialMetadataProbe| {
            let probes = HashMap::from([(COPILOT.to_owned(), probe)]);
            provider_availability(&config, COPILOT, &lookup, &probes).unwrap()
        };
        let no_marker = status(CredentialSource::Absent.into());
        assert_eq!(no_marker.state, AvailabilityState::Present);
        assert_eq!(no_marker.label, "env COPILOT_GITHUB_TOKEN");
        let unavailable = CredentialSource::BackendUnavailable {
            reason: "test".into(),
        };
        assert_eq!(status(unavailable.clone().into()), no_marker);

        let oauth = status(CredentialMetadataProbe {
            source: CredentialSource::Present {
                label: "test".into(),
            },
            kind: Some(StoredCredentialKind::OAuthToken),
            failure: None,
        });
        assert_eq!(oauth.state, AvailabilityState::Present);
        assert_eq!(oauth.label, "keychain opi:github-copilot");

        for failure in [
            CredentialProbeFailure::Operational,
            CredentialProbeFailure::CorruptMarker,
        ] {
            let invalid = status(CredentialMetadataProbe {
                source: unavailable.clone(),
                kind: None,
                failure: Some(failure),
            });
            assert_eq!(invalid.state, AvailabilityState::BackendUnavailable);
        }
    }
    const BEDROCK_ENV_NAMES: [&str; 10] = [
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_PROFILE",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CONFIG_FILE",
        "OPI_TEST_BEDROCK_SECRET",
        "OPI_TEST_BEDROCK_SESSION",
    ];

    struct ScopedBedrockEnv(Vec<(&'static str, Option<OsString>)>);

    fn empty_credential_resolver(root: &std::path::Path) -> CredentialResolver {
        CredentialResolver::new(
            Arc::new(crate::credential_store::KeychainCredentialStore::new(
                Box::new(FakeKeyringBackend::new()),
                root.to_path_buf(),
            )),
            Arc::new(|_| None),
        )
    }

    #[tokio::test]
    async fn inactive_oauth_and_layered_anthropic_routes_are_dispatchable() {
        let temp = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::credential_store::KeychainCredentialStore::new(
            Box::new(FakeKeyringBackend::new()),
            temp.path().to_path_buf(),
        ));
        let resolver =
            crate::credential_store::CredentialResolver::new(store, std::sync::Arc::new(|_| None));
        let registry = crate::oauth::OAuthProviderRegistry::registry_with_builtins();
        let mut config = OpiConfig::default();
        config.defaults.model = "openai:gpt-4o".to_owned();

        let (routes, _skip_diagnostics) =
            super::build_extra_dispatch_routes(&config, &resolver, &registry, "openai", None).await;
        let ids: std::collections::BTreeSet<_> =
            routes.iter().map(|(provider, _)| provider.id()).collect();

        assert!(ids.contains("anthropic"));
        assert!(ids.contains("github-copilot"));
        assert!(ids.contains("openai-codex"));
    }

    impl ScopedBedrockEnv {
        fn new(
            values: &[(&str, &str)],
            credentials_file: &std::path::Path,
            config_file: &std::path::Path,
        ) -> Self {
            let original = BEDROCK_ENV_NAMES
                .into_iter()
                .map(|name| (name, std::env::var_os(name)))
                .collect();
            for name in BEDROCK_ENV_NAMES {
                // SAFETY: this test module serializes and restores these variables.
                unsafe { std::env::remove_var(name) };
            }
            // SAFETY: this test module serializes and restores these variables.
            unsafe {
                std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", credentials_file);
                std::env::set_var("AWS_CONFIG_FILE", config_file);
            }
            for (name, value) in values {
                assert!(BEDROCK_ENV_NAMES.contains(name), "untracked env {name}");
                // SAFETY: this test module serializes and restores these variables.
                unsafe { std::env::set_var(name, value) };
            }
            Self(original)
        }
    }

    impl Drop for ScopedBedrockEnv {
        fn drop(&mut self) {
            for (name, value) in self.0.drain(..) {
                match value {
                    Some(value) => {
                        // SAFETY: this test module serializes and restores these variables.
                        unsafe { std::env::set_var(name, value) };
                    }
                    None => {
                        // SAFETY: this test module serializes and restores these variables.
                        unsafe { std::env::remove_var(name) };
                    }
                }
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn configured_bedrock_environment_provenance_is_truthful_and_non_secret() {
        let _env_lock = BEDROCK_ENV_LOCK.lock().expect("Bedrock env lock");
        let root = tempfile::tempdir().expect("temp root");
        let credentials_file = root.path().join("credentials");
        let config_file = root.path().join("config");
        std::fs::write(&credentials_file, "").expect("credentials fixture");
        std::fs::write(&config_file, "").expect("config fixture");
        let access = "AKIA_CONFIGURED_MIXED_CANARY";
        let secret = "configured-mixed-secret-canary";
        let session = "configured-mixed-session-canary";
        let _env = ScopedBedrockEnv::new(
            &[
                ("OPI_TEST_BEDROCK_SECRET", secret),
                ("OPI_TEST_BEDROCK_SESSION", session),
            ],
            &credentials_file,
            &config_file,
        );
        let config = BedrockProviderConfig {
            access_key_id: Some(access.into()),
            secret_access_key_env: Some("OPI_TEST_BEDROCK_SECRET".into()),
            session_token_env: Some("OPI_TEST_BEDROCK_SESSION".into()),
            region: Some("us-east-1".into()),
            ..Default::default()
        };

        let auth = resolve_bedrock_auth(
            &config,
            &std::sync::Arc::new(opi_ai::auth::aws::cache::AwsSourceCache::new()),
            &std::sync::Arc::new(opi_ai::auth::aws::source_http::ReqwestSourceTransport::new()),
        )
        .await
        .expect("configured source resolves");
        match &auth.provenance.source {
            opi_ai::AuthProvenanceSource::AwsSigV4 {
                source:
                    opi_ai::AwsCredentialSource::ConfiguredEnvironment {
                        secret_access_key_env,
                        session_token_env,
                    },
            } => {
                assert_eq!(secret_access_key_env, "OPI_TEST_BEDROCK_SECRET");
                assert_eq!(
                    session_token_env.as_deref(),
                    Some("OPI_TEST_BEDROCK_SESSION")
                );
            }
            other => panic!("unexpected provenance: {other:?}"),
        }
        let debug = format!("{auth:?} {config:?}");
        for canary in [access, secret, session] {
            assert!(
                !debug.contains(canary),
                "credential leaked through Debug: {debug}"
            );
        }

        drop(_env);
        let _blank_session_env = ScopedBedrockEnv::new(
            &[
                ("OPI_TEST_BEDROCK_SECRET", secret),
                ("OPI_TEST_BEDROCK_SESSION", " \t"),
            ],
            &credentials_file,
            &config_file,
        );
        let auth = resolve_bedrock_auth(
            &config,
            &std::sync::Arc::new(opi_ai::auth::aws::cache::AwsSourceCache::new()),
            &std::sync::Arc::new(opi_ai::auth::aws::source_http::ReqwestSourceTransport::new()),
        )
        .await
        .expect("configured pair resolves without a blank optional token");
        assert!(matches!(
            auth.provenance.source,
            opi_ai::AuthProvenanceSource::AwsSigV4 {
                source: opi_ai::AwsCredentialSource::ConfiguredEnvironment {
                    session_token_env: None,
                    ..
                }
            }
        ));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn bedrock_factory_resolves_environment_and_profile_sources_per_call() {
        let _env_lock = BEDROCK_ENV_LOCK.lock().expect("Bedrock env lock");
        let root = tempfile::tempdir().expect("temp root");
        let credentials_file = root.path().join("credentials");
        let config_file = root.path().join("config");
        std::fs::write(&credentials_file, "").expect("credentials fixture");
        std::fs::write(&config_file, "").expect("config fixture");

        // Without a governing profile, a complete ambient pair is selected.
        let _env = ScopedBedrockEnv::new(
            &[
                ("AWS_ACCESS_KEY_ID", "ENV_ACCESS"),
                ("AWS_SECRET_ACCESS_KEY", "ENV_SECRET"),
            ],
            &credentials_file,
            &config_file,
        );
        let config = OpiConfig::default();
        let credential_resolver = empty_credential_resolver(root.path());
        let (_provider, resolver) =
            build_bedrock(&config, &credential_resolver).expect("lazy Bedrock factory");
        let environment = resolver.resolve().await.expect("environment source");
        assert!(matches!(
            environment.provenance.source,
            opi_ai::AuthProvenanceSource::AwsSigV4 {
                source: opi_ai::AwsCredentialSource::Environment
            }
        ));

        // An explicitly configured profile governs: the ambient environment
        // pair is skipped entirely (verified adapter rule), and an absent
        // profile is a typed credential-needed outcome, not an env fallback.
        let mut profiled = OpiConfig::default();
        profiled.providers.amazon_bedrock.profile = Some("fixture".into());
        let (_provider, profiled_resolver) =
            build_bedrock(&profiled, &credential_resolver).expect("lazy Bedrock factory");
        assert!(matches!(
            profiled_resolver.resolve().await,
            Err(opi_ai::provider::ProviderError::CredentialNeeded { .. })
        ));

        std::fs::write(
            &credentials_file,
            "[fixture]\naws_access_key_id=PROFILE_ACCESS\naws_secret_access_key=PROFILE_SECRET\n",
        )
        .expect("profile credentials fixture");
        let profile = profiled_resolver
            .resolve()
            .await
            .expect("credentials profile source");
        assert!(matches!(
            profile.provenance.source,
            opi_ai::AuthProvenanceSource::AwsSigV4 {
                source: opi_ai::AwsCredentialSource::ProfileFile
            }
        ));

        std::fs::write(&credentials_file, "").expect("empty credentials fixture");
        std::fs::write(
            &config_file,
            "[profile fixture]\naws_access_key_id=CONFIG_ACCESS\naws_secret_access_key=CONFIG_SECRET\n",
        )
        .expect("config credentials fixture");
        let shared_config = profiled_resolver
            .resolve()
            .await
            .expect("config profile source");
        assert!(matches!(
            shared_config.provenance.source,
            opi_ai::AuthProvenanceSource::AwsSigV4 {
                source: opi_ai::AwsCredentialSource::ConfigFile
            }
        ));
    }

    #[test]
    fn bedrock_resolution_failures_retain_distinct_closed_safe_reasons() {
        use opi_ai::auth::aws::local::{CredentialResolutionError, CredentialSource};

        let incomplete =
            super::map_bedrock_resolution_error(CredentialResolutionError::IncompleteSource {
                credential_source: CredentialSource::ExplicitConfig,
            });
        let scoped =
            super::map_bedrock_resolution_error(CredentialResolutionError::IncompleteSource {
                credential_source: CredentialSource::ScopedEnvironment,
            });
        let exhausted = super::map_bedrock_resolution_error(CredentialResolutionError::Exhausted);
        let summary = |error: opi_ai::provider::ProviderError| match error {
            opi_ai::provider::ProviderError::Config(summary) => summary,
            other => panic!("expected config failure, got {other:?}"),
        };
        let incomplete = summary(incomplete);
        let scoped = summary(scoped);
        assert!(matches!(
            exhausted,
            opi_ai::provider::ProviderError::CredentialNeeded { .. }
        ));

        assert_ne!(incomplete.as_str(), "[REDACTED]");
        assert_ne!(scoped.as_str(), "[REDACTED]");
        assert_ne!(incomplete, scoped);
        assert!(incomplete.as_str().contains("incomplete"));
        assert!(scoped.as_str().contains("incomplete"));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn partial_bedrock_sources_fail_closed_before_lower_precedence_sources() {
        let _env_lock = BEDROCK_ENV_LOCK.lock().expect("Bedrock env lock");
        let root = tempfile::tempdir().expect("temp root");
        let credentials_file = root.path().join("credentials");
        let config_file = root.path().join("config");
        std::fs::write(
            &credentials_file,
            "[default]\naws_access_key_id=PROFILE_ACCESS\naws_secret_access_key=PROFILE_SECRET\n",
        )
        .expect("credentials fixture");
        std::fs::write(&config_file, "").expect("config fixture");

        {
            let _env = ScopedBedrockEnv::new(
                &[
                    ("AWS_ACCESS_KEY_ID", "ENV_ACCESS"),
                    ("AWS_SECRET_ACCESS_KEY", "ENV_SECRET"),
                ],
                &credentials_file,
                &config_file,
            );
            let config = BedrockProviderConfig {
                access_key_id: Some("CONFIG_ACCESS".into()),
                secret_access_key_env: Some("OPI_TEST_BEDROCK_SECRET".into()),
                ..Default::default()
            };
            let mut listing_config = OpiConfig::default();
            listing_config.providers.amazon_bedrock = config.clone();
            let env_values = HashMap::from([
                ("AWS_ACCESS_KEY_ID", "ENV_ACCESS"),
                ("AWS_SECRET_ACCESS_KEY", "ENV_SECRET"),
            ]);
            let env_var = |name: &str| env_values.get(name).map(|value| (*value).to_owned());
            assert_eq!(
                super::bedrock_auth_presence(&listing_config, &env_var),
                super::BedrockAuthPresence::MissingConfigPair {
                    secret_env: Some("OPI_TEST_BEDROCK_SECRET".into()),
                }
            );
            let listing = build_collection_for_listing_command(
                &listing_config,
                root.path().to_path_buf(),
                Box::new(|| Box::new(FakeKeyringBackend::new())),
            )
            .await
            .expect("listing collection");
            assert!(listing.registry().get_provider("amazon-bedrock").is_none());
            assert!(matches!(
                resolve_bedrock_auth(
                    &config,
                    &std::sync::Arc::new(opi_ai::auth::aws::cache::AwsSourceCache::new()),
                    &std::sync::Arc::new(
                        opi_ai::auth::aws::source_http::ReqwestSourceTransport::new()
                    ),
                )
                .await,
                Err(opi_ai::provider::ProviderError::Config(_))
            ));

            let token_only_config = BedrockProviderConfig {
                session_token_env: Some("OPI_TEST_BEDROCK_SESSION".into()),
                ..Default::default()
            };
            listing_config.providers.amazon_bedrock = token_only_config.clone();
            assert_eq!(
                super::bedrock_auth_presence(&listing_config, &env_var),
                super::BedrockAuthPresence::MissingConfigPair { secret_env: None }
            );
            assert!(matches!(
                resolve_bedrock_auth(
                    &token_only_config,
                    &std::sync::Arc::new(opi_ai::auth::aws::cache::AwsSourceCache::new()),
                    &std::sync::Arc::new(
                        opi_ai::auth::aws::source_http::ReqwestSourceTransport::new()
                    ),
                )
                .await,
                Err(opi_ai::provider::ProviderError::Config(_))
            ));
        }

        {
            // A partial ambient pair is continue-eligible per the fixed Node
            // corpus: the chain advances past the half pair and selects the
            // complete default profile below it.
            let _env = ScopedBedrockEnv::new(
                &[("AWS_ACCESS_KEY_ID", "ENV_ACCESS")],
                &credentials_file,
                &config_file,
            );
            let auth = resolve_bedrock_auth(
                &BedrockProviderConfig::default(),
                &std::sync::Arc::new(opi_ai::auth::aws::cache::AwsSourceCache::new()),
                &std::sync::Arc::new(opi_ai::auth::aws::source_http::ReqwestSourceTransport::new()),
            )
            .await
            .expect("partial ambient pair continues to the default profile");
            assert!(matches!(
                auth.provenance.source,
                opi_ai::AuthProvenanceSource::AwsSigV4 {
                    source: opi_ai::AwsCredentialSource::ProfileFile
                }
            ));
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn bedrock_whitespace_presence_matches_listing_and_doctor_while_runtime_stays_lazy() {
        struct Case {
            name: &'static str,
            access_key_id: Option<&'static str>,
            secret_access_key_env: Option<&'static str>,
            configured: Option<&'static str>,
            env: &'static [(&'static str, &'static str)],
            expected_present: bool,
        }

        for case in [
            Case {
                name: "all absent",
                access_key_id: None,
                secret_access_key_env: None,
                configured: None,
                env: &[],
                expected_present: false,
            },
            Case {
                name: "blank configured access key",
                access_key_id: Some(" \t"),
                secret_access_key_env: Some("OPI_TEST_BEDROCK_SECRET"),
                configured: None,
                env: &[("OPI_TEST_BEDROCK_SECRET", "secret")],
                expected_present: false,
            },
            Case {
                name: "blank configured secret",
                access_key_id: Some("access"),
                secret_access_key_env: Some("OPI_TEST_BEDROCK_SECRET"),
                configured: None,
                env: &[("OPI_TEST_BEDROCK_SECRET", " \n")],
                expected_present: false,
            },
            Case {
                name: "blank environment access key",
                access_key_id: None,
                secret_access_key_env: None,
                configured: None,
                env: &[
                    ("AWS_ACCESS_KEY_ID", " \t"),
                    ("AWS_SECRET_ACCESS_KEY", "secret"),
                ],
                expected_present: false,
            },
            Case {
                name: "blank environment secret",
                access_key_id: None,
                secret_access_key_env: None,
                configured: None,
                env: &[
                    ("AWS_ACCESS_KEY_ID", "access"),
                    ("AWS_SECRET_ACCESS_KEY", " \n"),
                ],
                expected_present: false,
            },
            Case {
                name: "blank profiles",
                access_key_id: None,
                secret_access_key_env: None,
                configured: Some(" \t"),
                env: &[("AWS_PROFILE", " \n")],
                expected_present: false,
            },
            Case {
                name: "blank configured profile falls through to environment profile",
                access_key_id: None,
                secret_access_key_env: None,
                configured: Some(" \t"),
                env: &[("AWS_PROFILE", "env-profile")],
                expected_present: true,
            },
            Case {
                name: "valid configured profile wins",
                access_key_id: None,
                secret_access_key_env: None,
                configured: Some("config-profile"),
                env: &[("AWS_PROFILE", "env-profile")],
                expected_present: true,
            },
        ] {
            let _env_lock = BEDROCK_ENV_LOCK.lock().expect("Bedrock env lock");
            let root = tempfile::tempdir().expect("temp root");
            let credentials_file = root.path().join("credentials");
            let config_file = root.path().join("config");
            std::fs::write(
                &credentials_file,
                "[config-profile]\naws_access_key_id = config-access\naws_secret_access_key = config-secret\n\
                 [env-profile]\naws_access_key_id = env-access\naws_secret_access_key = env-secret\n",
            )
            .expect("credentials fixture");
            std::fs::write(&config_file, "").expect("config fixture");
            let _env = ScopedBedrockEnv::new(case.env, &credentials_file, &config_file);
            let mut config = OpiConfig::default();
            config.defaults.model = "amazon-bedrock:anthropic.claude-test".into();
            config.providers.amazon_bedrock.access_key_id =
                case.access_key_id.map(secrecy::SecretString::from);
            config.providers.amazon_bedrock.secret_access_key_env =
                case.secret_access_key_env.map(str::to_owned);
            config.providers.amazon_bedrock.profile = case.configured.map(str::to_owned);
            let env_values: HashMap<_, _> = case.env.iter().copied().collect();
            let env_var = |name: &str| env_values.get(name).map(|value| (*value).to_owned());
            let empty_probe = HashMap::new();
            let doctor_context = DoctorContext {
                config: &config,
                config_error: None,
                workspace_root: root.path(),
                user_config_dir: root.path(),
                sessions_dir: root.path(),
                term: None,
                term_program: None,
                term_features: None,
                no_color: false,
                colorterm: None,
                env_var: &env_var,
                store_probe: &empty_probe,
            };
            let doctor = run_doctor(&[DoctorScope::Provider], &doctor_context);
            let doctor_present = doctor.entries.iter().find_map(|entry| {
                entry
                    .diagnostic
                    .details
                    .as_ref()
                    .and_then(|details| details["credentials_present"].as_bool())
            });

            assert_eq!(
                doctor_present,
                Some(case.expected_present),
                "{}: doctor",
                case.name
            );
            let collection = build_collection_for_listing_command(
                &config,
                root.path().to_path_buf(),
                Box::new(|| Box::new(FakeKeyringBackend::new())),
            )
            .await
            .unwrap_or_else(|error| panic!("{}: listing: {error}", case.name));
            assert_eq!(
                collection
                    .registry()
                    .get_provider("amazon-bedrock")
                    .is_some(),
                case.expected_present,
                "{}: listing",
                case.name
            );
            assert!(
                build_bedrock(&config, &empty_credential_resolver(root.path())).is_ok(),
                "{}: runtime construction defers credential resolution",
                case.name
            );
        }
    }
}

#[cfg(test)]
mod vertex_configuration_checks {
    use crate::credential_store::{
        CredentialResolver, FakeKeyringBackend, KeychainCredentialStore,
    };
    use opi_ai::auth::adc::native::{
        AdcAuthSelection, AdcNativeOwner, FixedAdcClock, ReqwestAdcTransport,
    };
    use opi_ai::auth::{AuthContext, AuthContextError, AuthResolver};
    use opi_ai::credential::{Credential, CredentialStore};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct FailingAdcContext(Arc<AtomicUsize>);
    impl AuthContext for FailingAdcContext {
        fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(AuthContextError::EnvAccess {
                name: name.to_owned(),
                reason: "controlled ADC context failure".into(),
            })
        }
        fn file_exists(&self, path: &str) -> Result<bool, AuthContextError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(AuthContextError::FileProbe {
                path: path.to_owned(),
                reason: "controlled ADC context failure".into(),
            })
        }
    }

    #[tokio::test]
    async fn vertex_configuration_preserves_express_and_static_bearer_precedence() {
        for selected in ["stored-key", "access-token", "adc"] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(KeychainCredentialStore::new(
                Box::new(FakeKeyringBackend::new()),
                dir.path().to_owned(),
            ));
            if selected == "stored-key" {
                store
                    .write(
                        "google-vertex",
                        &Credential::ApiKey("synthetic-express-key".into()),
                    )
                    .await
                    .unwrap();
            }
            let resolver = CredentialResolver::new(
                store,
                Arc::new(move |name| {
                    (selected == "access-token" && name == "CONTROLLED_VERTEX_TOKEN")
                        .then(|| "synthetic-bearer".into())
                }),
            );
            let calls = Arc::new(AtomicUsize::new(0));
            let adc = Arc::new(
                AdcNativeOwner::new(
                    AdcAuthSelection::Auto,
                    Arc::new(ReqwestAdcTransport::new()),
                    Arc::new(FixedAdcClock::new(
                        time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap(),
                    )),
                )
                .with_ambient(Arc::new(FailingAdcContext(calls.clone()))),
            );
            let resolver = super::VertexAuthResolver {
                resolver,
                access_token_env: "CONTROLLED_VERTEX_TOKEN".into(),
                bearer_scope_configured: true,
                adc,
            };
            let configured = resolver.check_configuration().unwrap().await;
            if selected == "adc" {
                assert!(configured.is_err());
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            } else {
                assert!(configured.unwrap());
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    0,
                    "selected credentials bypass ADC checks"
                );
            }
        }
    }
}
