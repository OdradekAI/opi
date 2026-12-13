//! The builtin provider collection (task 20.34).
//!
//! Turns the [`crate::providers`] profile table plus the bundled
//! [`Catalog`] into registered providers on an existing [`Models`]
//! collection. Mapped profiles assemble multiple per-wire routes. Radius
//! installs its Pi Messages and Pi Decision routes before refreshing its catalog. Canonical ids
//! replace the legacy opi ids (`gemini`, `vertex`, `bedrock`,
//! `openai-responses`): nothing here registers a permanent alias. Source-backed
//! profiles remain registered while credentials and dynamic endpoint inputs
//! resolve lazily for each call.
//! Classifier and image builtins register through the typed classifier/image
//! seams with catalog records. Construction is data-only: no environment,
//! store, or network access happens here. Calls and authenticated catalog
//! refresh resolve keys through the injected [`AuthContext`].

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::auth::aws::proxy::BedrockProxy;
use crate::auth::{AuthContext, AuthProvenanceSource, AuthResolver, AuthScheme, ResolvedAuth};
use crate::catalog::{AuthenticatedCatalog, Catalog, CatalogModel, CatalogOperation};
use crate::classifier::{ClassifierModelRecord, PI_DECISION_ID};
use crate::http::HttpClient;
use crate::images::{ImageCostRates, ImageModelRecord, ImageOutputModality};
use crate::models::{AuthDescriptor, CompatMetadata, Models};
use crate::registry::RegistrationError;

use crate::model_info::{ModelInfo, ModelPricing, PricingTier, WireApi};
use crate::provider::operation::SimpleOptions;
use crate::provider::{
    EventStream, ModelInfo as ProviderModelInfo, Provider, ProviderError, Request,
};
use crate::providers::azure_openai::AzureCatalogProvider;
use crate::providers::pi_messages::{BASE_URL as RADIUS_BASE_URL, RadiusGateway};
use crate::providers::{
    BuiltinEndpoint, BuiltinProviderProfile, builtin_provider_profiles, catalog_routes,
};
use crate::stream::Pricing;
use crate::types::headers::ProviderHeaders;

/// Per-construction configuration the builtin table cannot supply itself.
#[derive(Debug, Clone, Default)]
pub struct BuiltinOverrides {
    /// Azure API base; omitted values resolve from the injected source context.
    pub azure_endpoint: Option<String>,
    /// Azure API version (e.g. `2024-10-21`).
    pub azure_api_version: Option<String>,
    /// Vertex project fallback for `vertex_auth`.
    pub vertex_project: Option<String>,
    /// Vertex location (e.g. `us-central1`).
    pub vertex_location: Option<String>,
    /// Vertex source owner and endpoint overrides; fields here take precedence.
    pub vertex_auth: crate::auth::builtin_vertex::BuiltinVertexConfig,
    /// Bedrock source-chain inputs and isolated source transports.
    pub aws_auth: crate::auth::builtin_aws::BuiltinAwsConfig,
    /// Per-provider default base URL overrides (tests point profiles at
    /// local mock servers).
    pub base_urls: BTreeMap<String, String>,
}

impl BuiltinOverrides {
    fn vertex_config(&self) -> crate::auth::builtin_vertex::BuiltinVertexConfig {
        let mut config = self.vertex_auth.clone();
        config.project = config.project.or_else(|| self.vertex_project.clone());
        config.location = config.location.or_else(|| self.vertex_location.clone());
        config.base_url = config
            .base_url
            .or_else(|| self.base_urls.get("google-vertex").cloned());
        config
    }
}

/// What `register_builtin` registered and what it skipped, with reasons.
#[derive(Debug, Default, Clone)]
pub struct BuiltinReport {
    /// Canonical provider ids registered for chat dispatch/lookup.
    pub registered: Vec<String>,
    /// `(provider, reason)` pairs for profiles not registered.
    pub skipped: Vec<(String, String)>,
    /// Registered classifier API ids.
    pub classifier_apis: Vec<String>,
    /// Registered image API ids.
    pub image_apis: Vec<String>,
}

/// Typed failure of builtin construction.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuiltinError {
    /// The bundled catalog is unavailable or invalid.
    #[error("builtin catalog unavailable: {0}")]
    Catalog(String),
    /// One catalog entry could not be converted.
    #[error("provider {provider} model {model}: {reason}")]
    InvalidModel {
        /// Owning provider id.
        provider: String,
        /// Model id.
        model: String,
        /// Why the entry is invalid.
        reason: String,
    },
    /// Registration into the collection failed.
    #[error("registration failed for {provider}: {source}")]
    Registration {
        /// Provider id.
        provider: String,
        /// Underlying registration error.
        #[source]
        source: RegistrationError,
    },
    /// A provider could not be constructed from its profile.
    #[error("provider {provider} construction failed: {message}")]
    Construction {
        /// Provider id.
        provider: String,
        /// Construction failure message.
        message: String,
    },
}

/// Env-key auth resolver for one builtin profile.
///
/// Reads through the injected [`AuthContext`] (never the process
/// environment directly) and resolves the profile's scheme. An unset or
/// empty variable is the typed missing-credential signal, so availability
/// checks report the provider as unconfigured instead of failing the call.
#[derive(Clone)]
pub struct BuiltinEnvAuthResolver {
    context: Arc<dyn AuthContext>,
    env_var: String,
    scheme: AuthScheme,
}

impl BuiltinEnvAuthResolver {
    /// Build a resolver reading `env_var` through `context` as `scheme`.
    pub fn new(
        context: Arc<dyn AuthContext>,
        env_var: impl Into<String>,
        scheme: AuthScheme,
    ) -> Self {
        Self {
            context,
            env_var: env_var.into(),
            scheme,
        }
    }
}

impl AuthResolver for BuiltinEnvAuthResolver {
    fn resolve<'a>(
        &'a self,
    ) -> crate::credential::BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        let scheme = self.scheme.clone();
        let env_var = self.env_var.clone();
        let value = self.context.env(&env_var);
        Box::pin(async move {
            match value {
                Ok(Some(secret)) => Ok(ResolvedAuth {
                    env: Default::default(),
                    scheme,
                    secret: secrecy::SecretString::from(secret),
                    base_url: None,
                    account_id: None,
                    provenance: crate::auth::AuthProvenance {
                        source: AuthProvenanceSource::Environment {
                            name: env_var.clone(),
                        },
                        fallback: crate::auth::AuthFallback::NotAttempted,
                    },
                }),
                Ok(None) => Err(ProviderError::CredentialNeeded {
                    provider_id: env_var.clone(),
                }),
                Err(error) => Err(ProviderError::Config(
                    crate::provider::ProviderErrorSummary::sanitized(format!(
                        "auth context read failed for {env_var}: {error}"
                    )),
                )),
            }
        })
    }
}

/// A route wrapper republishing one concrete provider under its canonical
/// profile id with the profile's catalog subset.
///
/// Profile authentication and session headers are applied before dispatch.
/// A prepared replacement retains those policies and the selected model
/// snapshot. The inner provider owns dispatch, resources, and refresh.
struct CanonicalRoute {
    id: String,
    models: Vec<ModelInfo>,
    inner: Arc<dyn Provider>,
    builtin_auth: bool,
}

impl std::fmt::Debug for CanonicalRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CanonicalRoute")
            .field("id", &self.id)
            .field("models", &self.models.len())
            .finish_non_exhaustive()
    }
}

impl CanonicalRoute {
    /// Republish the model spec under the inner adapter's historical id:
    /// prefix-sensitive adapters (Bedrock model families) parse their own
    /// `id:` prefix, so the canonical spec must not leak through.
    fn wire_auth(&self, wire: Option<WireApi>, mut auth: ResolvedAuth) -> ResolvedAuth {
        if self.builtin_auth
            && !matches!(auth.scheme, AuthScheme::AnthropicFederation)
            && matches!(
                auth.provenance.source,
                AuthProvenanceSource::CredentialStore { .. }
                    | AuthProvenanceSource::Environment { .. }
            )
        {
            let header_owned = matches!(&auth.provenance.source, AuthProvenanceSource::Environment { name } if name == "ANTHROPIC_AUTH_TOKEN");
            if !header_owned
                && (wire == Some(WireApi::GoogleGenerativeAi)
                    || (wire == Some(WireApi::AnthropicMessages)
                        && self.id != "github-copilot"
                        && self.id != "cloudflare-ai-gateway"))
            {
                auth.scheme = AuthScheme::ApiKey;
            }
        }
        auth
    }
    fn request_wire(&self, request: &Request) -> Option<WireApi> {
        let id = request
            .model
            .strip_prefix(&format!("{}:", self.id))
            .unwrap_or(&request.model);
        self.models
            .iter()
            .find(|model| model.id == id)
            .map(|model| model.wire_api)
    }
    fn rewrite_model_spec(&self, mut request: Request, wire: Option<WireApi>) -> Request {
        if self.builtin_auth
            && matches!(self.id.as_str(), "opencode" | "opencode-go")
            && matches!(
                wire,
                Some(
                    WireApi::AnthropicMessages
                        | WireApi::OpenAiCompletions
                        | WireApi::GoogleGenerativeAi
                )
            )
        {
            request.callbacks = request.callbacks.for_opencode_factory();
        }
        let canonical_prefix = format!("{}:", self.id);
        if let Some(rest) = request.model.strip_prefix(&canonical_prefix) {
            request.model = format!("{}:{rest}", self.inner.id());
        }
        request
    }
}

impl Provider for CanonicalRoute {
    fn prepare_model_call(
        &self,
        model: &mut ModelInfo,
        auth: &mut ResolvedAuth,
    ) -> Result<Option<Arc<dyn Provider>>, ProviderError> {
        if self.builtin_auth
            && model.base_url.is_none()
            && crate::providers::builtin_profile(&self.id)
                .is_some_and(|profile| profile.endpoint == BuiltinEndpoint::PerModelBaseUrl)
        {
            let base = self
                .models
                .iter()
                .find(|known| known.id == model.id)
                .and_then(|known| known.base_url.as_deref())
                .or_else(|| {
                    let (first, rest) = self.models.split_first()?;
                    first.base_url.as_deref().filter(|base| {
                        rest.iter()
                            .all(|model| model.base_url.as_deref() == Some(base))
                    })
                });
            model.base_url = base.map(str::to_owned);
        }
        *auth = self.wire_auth(Some(model.wire_api), auth.clone());
        Ok(self.inner.prepare_model_call(model, auth)?.map(|inner| {
            Arc::new(Self {
                id: self.id.clone(),
                models: vec![model.clone()],
                inner,
                builtin_auth: self.builtin_auth,
            }) as Arc<dyn Provider>
        }))
    }

    fn validate_simple_options(
        &self,
        model: &ProviderModelInfo,
        options: &SimpleOptions,
    ) -> Result<(), ProviderError> {
        self.inner.validate_simple_options(model, options)
    }
    fn prepare_simple_request(&self, model: &ProviderModelInfo, request: &mut Request) {
        self.inner.prepare_simple_request(model, request);
    }
    fn skips_shared_request_preparation(&self, model: &ProviderModelInfo) -> bool {
        self.inner.skips_shared_request_preparation(model)
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn models(&self) -> &[ProviderModelInfo] {
        &self.models
    }
    fn stream_prepared(&self, request: Request, auth: ResolvedAuth) -> EventStream {
        let wire = self.request_wire(&request);
        let auth = self.wire_auth(wire, auth);
        let request = self.rewrite_model_spec(request, wire);
        self.inner.stream_prepared(request, auth)
    }
    fn stream_attempt(
        &self,
        request: Request,
        auth: ResolvedAuth,
        attempt: crate::provider::AttemptContext,
    ) -> EventStream {
        let wire = self.request_wire(&request);
        let auth = self.wire_auth(wire, auth);
        let request = self.rewrite_model_spec(request, wire);
        self.inner.stream_attempt(request, auth, attempt)
    }
    fn stream_resource_attempt(
        &self,
        request: Request,
        auth: ResolvedAuth,
        attempt: crate::provider::AttemptContext,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        let wire = self.request_wire(&request);
        let auth = self.wire_auth(wire, auth);
        let request = self.rewrite_model_spec(request, wire);
        self.inner
            .stream_resource_attempt(request, auth, attempt, resources)
    }
    fn stream_model_resource_attempt(
        &self,
        model: ProviderModelInfo,
        options: SimpleOptions,
        request: Request,
        auth: ResolvedAuth,
        attempt: crate::provider::AttemptContext,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        let wire = Some(model.wire_api);
        let auth = self.wire_auth(wire, auth);
        let request = self.rewrite_model_spec(request, wire);
        self.inner
            .stream_model_resource_attempt(model, options, request, auth, attempt, resources)
    }
    fn acquisition_policy_default(&self) -> crate::retry::AcquisitionPolicy {
        self.inner.acquisition_policy_default()
    }
    fn resolve_acquisition_policy(&self) -> Result<crate::retry::AcquisitionPolicy, ProviderError> {
        self.inner.resolve_acquisition_policy()
    }
    fn resolve_acquisition_policy_for_call<'a>(
        &'a self,
        auth: &'a ResolvedAuth,
    ) -> crate::credential::BoxAuthFuture<'a, Result<crate::retry::AcquisitionPolicy, ProviderError>>
    {
        self.inner.resolve_acquisition_policy_for_call(auth)
    }
    fn session_resources(&self) -> Option<&dyn crate::codex_resources::SessionResourceOwner> {
        self.inner.session_resources()
    }
    fn replace_model_catalog(&mut self, models: Vec<ModelInfo>) -> Result<(), ProviderError> {
        let inner = Arc::get_mut(&mut self.inner).ok_or_else(|| {
            ProviderError::Config(crate::provider::ProviderErrorSummary::attested_static(
                "cannot replace a shared canonical route catalog",
            ))
        })?;
        inner.replace_model_catalog(models.clone())?;
        self.models = models;
        Ok(())
    }
    fn refresh_models(
        &self,
        context: crate::catalog::CatalogRefreshContext,
    ) -> crate::credential::BoxAuthFuture<'_, Result<Option<Vec<ModelInfo>>, ProviderError>> {
        self.inner.refresh_models(context)
    }
}

/// Republish one concrete provider under its canonical profile id with the
/// profile's catalog subset (a no-op pass-through when the ids already
/// match). The coding agent uses this to publish Vertex and Bedrock under
/// their canonical ids.
pub fn canonical_route(
    id: &str,
    models: Vec<ModelInfo>,
    inner: Box<dyn Provider>,
) -> Box<dyn Provider> {
    if inner.id() == id {
        inner
    } else {
        Box::new(CanonicalRoute {
            id: id.to_owned(),
            models,
            inner: Arc::from(inner),
            builtin_auth: false,
        })
    }
}

/// Apply the built-in profile's per-wire auth and request policy to a host
/// assembling a concrete provider route from an effective catalog.
#[doc(hidden)]
pub fn builtin_route(
    id: &str,
    models: Vec<ModelInfo>,
    inner: Box<dyn Provider>,
) -> Box<dyn Provider> {
    Box::new(CanonicalRoute {
        id: id.into(),
        models,
        inner: Arc::from(inner),
        builtin_auth: true,
    })
}

/// Azure's builtin profile uses its source Chat API as well as Responses.
/// The legacy direct Azure provider retains its separate deployment-URL API.
/// Catalog cost (base rates plus optional tiers) into typed pricing.
fn catalog_pricing(entry: &CatalogModel) -> Result<ModelPricing, BuiltinError> {
    let invalid = |reason: &str| BuiltinError::InvalidModel {
        provider: entry.provider.clone(),
        model: entry.id.clone(),
        reason: reason.to_owned(),
    };
    let read_rates = |value: &serde_json::Value| -> Option<Pricing> {
        Some(Pricing {
            input_cost_per_mtok: value.get("input")?.as_f64()?,
            output_cost_per_mtok: value.get("output")?.as_f64()?,
            cache_read_cost_per_mtok: value.get("cacheRead")?.as_f64()?,
            cache_write_cost_per_mtok: value.get("cacheWrite")?.as_f64()?,
        })
    };
    let raw_cost = entry
        .raw
        .get("cost")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let base = read_rates(&raw_cost).ok_or_else(|| invalid("cost rates are not finite numbers"))?;
    let mut tiers = Vec::new();
    if let Some(raw_tiers) = raw_cost.get("tiers").and_then(|tiers| tiers.as_array()) {
        for tier in raw_tiers {
            let input_tokens_above = tier
                .get("inputTokensAbove")
                .and_then(serde_json::Value::as_number)
                .filter(|threshold| threshold.as_f64().is_some_and(f64::is_finite))
                .cloned()
                .ok_or_else(|| invalid("tier threshold is not a finite number"))?;
            let pricing = read_rates(tier)
                .ok_or_else(|| invalid("tier cost rates are not finite numbers"))?;
            tiers.push(PricingTier {
                input_tokens_above,
                pricing,
            });
        }
    }
    let pricing = ModelPricing { base, tiers };
    pricing
        .validate_source_metadata()
        .map_err(|error| invalid(&error.to_string()))?;
    Ok(pricing)
}

/// One bundled chat entry into its complete registered [`ModelInfo`].
fn chat_model_info(
    entry: &CatalogModel,
    forced_base: Option<&str>,
) -> Result<ModelInfo, BuiltinError> {
    let invalid = |reason: String| BuiltinError::InvalidModel {
        provider: entry.provider.clone(),
        model: entry.id.clone(),
        reason,
    };
    let mut model = entry
        .to_chat_model_info()
        .map_err(|error| invalid(error.to_string()))?;
    model.capabilities.supports_streaming = true;
    if let Some(base) = forced_base {
        model.base_url = Some(base.to_owned());
    }
    Ok(model)
}

/// One bundled classifier entry into its complete record.
fn classifier_record(entry: &CatalogModel) -> Result<ClassifierModelRecord, BuiltinError> {
    let input = entry
        .input
        .iter()
        .map(|modality| match modality {
            crate::catalog::CatalogInputModality::Text => {
                crate::classifier::ClassifierInputModality::Text
            }
            crate::catalog::CatalogInputModality::Image => {
                crate::classifier::ClassifierInputModality::Image
            }
        })
        .collect();
    Ok(ClassifierModelRecord {
        headers: crate::catalog::wire::decode_record_headers(&entry.raw).map_err(|reason| {
            BuiltinError::InvalidModel {
                provider: entry.provider.clone(),
                model: entry.id.clone(),
                reason,
            }
        })?,
        input_limits: entry
            .raw
            .get("inputLimits")
            .filter(|value| !value.is_null())
            .cloned(),
        compat: crate::catalog::wire::decode_classifier_compat(&entry.raw).map_err(|reason| {
            BuiltinError::InvalidModel {
                provider: entry.provider.clone(),
                model: entry.id.clone(),
                reason,
            }
        })?,
        provider_id: entry.provider.clone(),
        id: entry.id.clone(),
        name: entry.name.clone(),
        api: crate::types::ApiId::new(&entry.api),
        base_url: entry.base_url.clone(),
        input,
        context_window: entry.context_window.unwrap_or(0),
        cost: entry
            .raw
            .get("cost")
            .filter(|cost| !cost.is_null())
            .map(|_| catalog_pricing(entry))
            .transpose()?,
    })
}

/// One bundled image entry into its complete record.
fn image_record(entry: &CatalogModel) -> Result<ImageModelRecord, BuiltinError> {
    Ok(ImageModelRecord {
        cost_tiers: crate::catalog::wire::decode_pricing_tiers(entry.raw.pointer("/cost/tiers"))
            .map_err(|reason| BuiltinError::InvalidModel {
                provider: entry.provider.clone(),
                model: entry.id.clone(),
                reason,
            })?,
        headers: crate::catalog::wire::decode_record_headers(&entry.raw).map_err(|reason| {
            BuiltinError::InvalidModel {
                provider: entry.provider.clone(),
                model: entry.id.clone(),
                reason,
            }
        })?,
        input_limits: entry
            .raw
            .get("inputLimits")
            .filter(|value| !value.is_null())
            .cloned(),
        input: entry.input.clone(),
        provider_id: entry.provider.clone(),
        id: entry.id.clone(),
        name: entry.name.clone(),
        api: crate::types::ApiId::new(&entry.api),
        base_url: entry.base_url.clone(),
        output: entry
            .raw
            .get("output")
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| match value.as_str() {
                        Some("image") => Some(ImageOutputModality::Image),
                        Some("text") => Some(ImageOutputModality::Text),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![ImageOutputModality::Image]),
        cost: entry.cost.as_ref().map(|cost| ImageCostRates {
            input: cost.input,
            output: cost.output,
            cache_read: cost.cache_read,
            cache_write: cost.cache_write,
        }),
    })
}

fn openai_compatible(wires: &BTreeMap<WireApi, Vec<ModelInfo>>) -> bool {
    wires.keys().any(|wire| {
        matches!(
            wire,
            WireApi::OpenAiCompletions
                | WireApi::OpenAiResponses
                | WireApi::OpenAiCodexResponses
                | WireApi::MistralConversations
        )
    })
}

/// Register every builtin profile from the bundled catalog onto `models`.
///
/// Chat profiles become [`crate::providers::mapped::ApiMappedProvider`]
/// registrations over existing wire routes (or direct providers for the
/// single-wire adapters); classifier and image catalogs register through the
/// typed seams. Construction reads no environment, store, or network: env
/// keys resolve at dispatch through `context`.
pub fn register_builtin(
    models: &mut Models,
    context: Arc<dyn AuthContext>,
    client: Arc<HttpClient>,
    overrides: &BuiltinOverrides,
) -> Result<BuiltinReport, BuiltinError> {
    let codex = crate::auth::oauth::codex::CodexOAuthProvider::with_model_transport(&client)
        .map(Arc::new)
        .map_err(|error| BuiltinError::Construction {
            provider: "openai-codex".into(),
            message: error.to_string(),
        })?;
    let catalog = Catalog::builtin().map_err(|error| BuiltinError::Catalog(error.to_string()))?;
    let radius = Arc::new(
        RadiusGateway::new(
            overrides
                .base_urls
                .get("radius")
                .map_or(RADIUS_BASE_URL, String::as_str),
            client.clone(),
        )
        .map_err(|error| BuiltinError::Construction {
            provider: "radius".into(),
            message: error.to_string(),
        })?,
    );
    let mut report = BuiltinReport::default();
    let bedrock_proxy = Arc::new(BedrockProxy::new(context.clone(), client.clone()));

    for profile in builtin_provider_profiles() {
        if profile.id == "radius" {
            register_radius_routes(models, &context, radius.clone(), catalog, profile)?;
            report.classifier_apis.push(PI_DECISION_ID.into());
            report.registered.push(profile.id.into());
        } else {
            register_chat_profile(
                models,
                catalog,
                profile,
                (&context, &client),
                overrides,
                &mut report,
                &bedrock_proxy,
            )?;
        }
        // A classifier-only profile may own the provider's default auth
        // management slot, but must not claim an existing custom chat route.
        models.mark_builtin_default_auth(profile.id, profile.classifier_only);
    }
    register_classifiers(models, catalog, &context, &client, overrides, &mut report)?;
    register_images(models, catalog, &context, &client, overrides, &mut report)?;
    for profile in builtin_provider_profiles() {
        let flow = models.bind_builtin_oauth_flow(profile.id, || match profile.id {
            "radius" => Some(radius.oauth_flow()),
            "openai-codex" => Some(codex.clone()),
            _ => crate::auth::oauth::builtin_oauth_provider(profile.id),
        });
        let factory = match profile.id {
            "google-vertex" => {
                crate::auth::builtin_vertex::factory(context.clone(), overrides.vertex_config())
            }
            "amazon-bedrock" => {
                let mut config = overrides.aws_auth.clone();
                config.base_url = config
                    .base_url
                    .or_else(|| overrides.base_urls.get(profile.id).cloned());
                crate::auth::builtin_aws::factory(context.clone(), config, bedrock_proxy.clone())
            }
            _ => crate::auth::builtin::factory(profile, context.clone(), flow),
        };
        models.register_builtin_auth_factory(profile.id, factory);
    }
    Ok(report)
}

/// Register only the Radius built-in. Hosts using an application-specific
/// provider collection can restore and refresh Radius without registering
/// unrelated profiles. Attach the host credential store to `models` for
/// OAuth, catalog refresh, and account management.
pub fn register_builtin_radius(
    models: &mut Models,
    context: Arc<dyn AuthContext>,
    radius: Arc<RadiusGateway>,
) -> Result<(), BuiltinError> {
    let profile = radius_profile();
    let catalog = Catalog::builtin().map_err(|error| BuiltinError::Catalog(error.to_string()))?;
    register_radius_routes(models, &context, radius.clone(), catalog, profile)?;
    models.mark_builtin_default_auth(profile.id, false);
    let flow = models.bind_builtin_oauth_flow(profile.id, || Some(radius.oauth_flow()));
    models.register_builtin_auth_factory(
        profile.id,
        crate::auth::builtin::factory(profile, context, flow),
    );
    Ok(())
}

fn radius_profile() -> &'static BuiltinProviderProfile {
    builtin_provider_profiles()
        .iter()
        .find(|profile| profile.id == "radius")
        .expect("builtin Radius profile")
}

/// Create the built-in Radius chat resolver for a host-owned route and store.
/// Credential selection and rotation match the Radius collection.
pub fn radius_chat_auth(
    context: Arc<dyn AuthContext>,
    store: Arc<dyn crate::CredentialStore>,
    flow: Arc<dyn crate::auth::OAuthProvider>,
) -> Arc<dyn AuthResolver> {
    crate::auth::builtin::factory(radius_profile(), context, None)(Some(store), Some(flow)).chat
}

fn register_radius_routes(
    models: &mut Models,
    context: &Arc<dyn AuthContext>,
    radius: Arc<RadiusGateway>,
    catalog: &Catalog,
    profile: &BuiltinProviderProfile,
) -> Result<(), BuiltinError> {
    let baseline = if radius.is_default() {
        chat_infos(catalog, profile, None)?
    } else {
        Vec::new()
    };
    let route = radius.chat_provider(baseline);
    let provider = builtin_route(profile.id, provider_models(&route), Box::new(route));
    register_env_route(
        models,
        profile,
        provider,
        context,
        CompatMetadata {
            openai_compatible: true,
            profile: Some(profile.name.into()),
        },
    )?;
    let decision = crate::api::pi_decision::PiDecisionApi::new(
        radius.http_client().clone(),
        radius.classifier_registration_record(),
    )
    .bound_to_gateway(radius.scope());
    models.register_authenticated_catalog(profile.id, radius);
    register_one_classifier(models, Box::new(decision), profile, context, Vec::new()).map_err(
        |source| BuiltinError::Registration {
            provider: profile.id.to_owned(),
            source,
        },
    )
}

fn register_chat_profile(
    models: &mut Models,
    catalog: &Catalog,
    profile: &BuiltinProviderProfile,
    host: (&Arc<dyn AuthContext>, &Arc<HttpClient>),
    overrides: &BuiltinOverrides,
    report: &mut BuiltinReport,
    bedrock_proxy: &Arc<BedrockProxy>,
) -> Result<(), BuiltinError> {
    let (context, client) = host;
    let id = profile.id;
    if profile.classifier_only {
        // typesafe ships only classifiers; the classifier seam registers it.
        report
            .skipped
            .push((id.into(), "classifier-only provider".into()));
        return Ok(());
    }
    match profile.endpoint {
        BuiltinEndpoint::AzureDeployment => {
            let records = chat_infos(
                catalog,
                profile,
                overrides
                    .azure_endpoint
                    .as_deref()
                    .or_else(|| overrides.base_urls.get(id).map(String::as_str)),
            )?;
            let provider = AzureCatalogProvider::from_models(
                records,
                context.clone(),
                client.clone(),
                overrides.azure_api_version.clone(),
            );
            register_env_route(
                models,
                profile,
                Box::new(provider),
                context,
                CompatMetadata {
                    openai_compatible: true,
                    profile: Some(profile.name.into()),
                },
            )?;
            report.registered.push(id.into());
            return Ok(());
        }
        BuiltinEndpoint::VertexLocation => {
            let config = overrides.vertex_config();
            let records = chat_infos(catalog, profile, config.base_url.as_deref())?;
            let provider = crate::providers::vertex::VertexProvider::from_models(
                id,
                config.project.zip(config.location),
                config.base_url,
                records,
                Arc::clone(client),
            );
            register_env_route(
                models,
                profile,
                Box::new(provider),
                context,
                CompatMetadata::default(),
            )?;
            report.registered.push(id.into());
            return Ok(());
        }
        BuiltinEndpoint::BedrockRegion => {
            let forced = overrides.base_urls.get(profile.id).map(String::as_str);
            let infos = chat_infos(catalog, profile, forced)?;
            let provider = crate::providers::bedrock::BedrockProvider::from_models(
                profile_base_url(profile, overrides),
                Arc::clone(client),
                infos,
            )
            .with_provider_identity(id)
            .with_builtin_host(
                context.clone(),
                bedrock_proxy.clone(),
                &overrides.aws_auth,
            );
            let provider = builtin_route(id, provider_models(&provider), Box::new(provider));
            // The lazy source factory below binds the native chain after registration.
            models
                .register(
                    provider,
                    AuthDescriptor::Resolved {
                        source: profile
                            .credential_label
                            .unwrap_or("aws credential chain")
                            .to_owned(),
                    },
                    CompatMetadata::default(),
                )
                .map_err(|source| BuiltinError::Registration {
                    provider: id.into(),
                    source,
                })?;
            report.registered.push(id.into());
            return Ok(());
        }
        _ => {}
    }

    // Generic path: one mapped provider over per-wire routes.
    let forced = overrides.base_urls.get(profile.id).map(String::as_str);
    let infos = chat_infos(catalog, profile, forced)?;
    let mut routes: BTreeMap<WireApi, Box<dyn Provider>> = BTreeMap::new();
    let base_url = profile_base_url(profile, overrides);
    let headers =
        ProviderHeaders::try_new(Vec::new()).map_err(|error| BuiltinError::Construction {
            provider: id.into(),
            message: error.to_string(),
        })?;
    let copilot = id == "github-copilot";
    for (wire, subset) in group_by_wire(infos)? {
        let route: Box<dyn Provider> = match wire {
            WireApi::OpenAiCompletions => {
                let route = crate::providers::openai::OpenAiChatProvider::for_route(
                    base_url.clone(),
                    id.to_owned(),
                    headers.clone(),
                    subset.clone(),
                    Arc::clone(client),
                );
                Box::new(if copilot {
                    route.with_auth_invalid_policy(crate::AuthInvalidPolicy::CredentialManaged)
                } else {
                    route
                })
            }
            WireApi::AnthropicMessages => {
                let route = crate::providers::anthropic::AnthropicProvider::for_route(
                    id.to_owned(),
                    subset.clone(),
                    base_url.clone(),
                    headers.clone(),
                    Arc::clone(client),
                    id == "anthropic",
                )
                .with_beta_messages_query();
                Box::new(if copilot {
                    route.with_auth_invalid_policy(crate::AuthInvalidPolicy::CredentialManaged)
                } else {
                    route
                })
            }
            WireApi::OpenAiResponses => {
                let route = crate::providers::openai_responses::OpenAiResponsesProvider::for_route(
                    base_url.clone(),
                    id.to_owned(),
                    headers.clone(),
                    subset.clone(),
                    Arc::clone(client),
                );
                Box::new(match id {
                    "github-copilot" => {
                        route.with_auth_invalid_policy(crate::AuthInvalidPolicy::CredentialManaged)
                    }
                    "opencode" | "opencode-go" => route.with_opencode_session_header(),
                    _ => route,
                })
            }
            WireApi::MistralConversations => Box::new(
                crate::providers::mistral::MistralConversationsProvider::new(base_url.clone())
                    .with_client(Arc::clone(client))
                    .with_models(subset.clone()),
            ),
            WireApi::OpenAiCodexResponses => Box::new(
                crate::providers::openai_codex::OpenAiCodexResponsesProvider::new(
                    base_url.clone(),
                    subset.clone(),
                    Arc::clone(client),
                ),
            ),
            WireApi::GoogleGenerativeAi => {
                Box::new(crate::providers::gemini::GeminiProvider::from_models(
                    id,
                    WireApi::GoogleGenerativeAi,
                    base_url.clone(),
                    subset.clone(),
                    Arc::clone(client),
                ))
            }
            other => {
                return Err(BuiltinError::Construction {
                    provider: id.into(),
                    message: format!("no builtin route for wire {other}"),
                });
            }
        };
        routes.insert(wire, builtin_route(id, subset, route));
    }
    let compat = CompatMetadata {
        openai_compatible: openai_compatible(&group_by_wire(chat_infos(
            catalog, profile, forced,
        )?)?),
        profile: Some(profile.name.to_owned()),
    };
    let mapped = crate::providers::mapped::ApiMappedProvider::try_new(
        id.to_owned(),
        all_infos(catalog, profile, forced)?,
        routes,
    )
    .map_err(|error| BuiltinError::Construction {
        provider: id.into(),
        message: error.to_string(),
    })?;
    register_env_route(models, profile, Box::new(mapped), context, compat)?;
    report.registered.push(id.into());
    Ok(())
}

fn provider_models(provider: &dyn Provider) -> Vec<ModelInfo> {
    provider.models().to_vec()
}

fn chat_infos(
    catalog: &Catalog,
    profile: &BuiltinProviderProfile,
    forced_base: Option<&str>,
) -> Result<Vec<ModelInfo>, BuiltinError> {
    let entries: Vec<&CatalogModel> = catalog
        .models(profile.id, CatalogOperation::Chat)
        .map(|entries| entries.collect())
        .unwrap_or_default();
    if entries.is_empty() {
        return Err(BuiltinError::Construction {
            provider: profile.id.into(),
            message: "no chat entries in the bundled catalog".into(),
        });
    }
    entries
        .iter()
        .map(|entry| chat_model_info(entry, forced_base))
        .collect()
}

fn all_infos(
    catalog: &Catalog,
    profile: &BuiltinProviderProfile,
    forced_base: Option<&str>,
) -> Result<Vec<ModelInfo>, BuiltinError> {
    chat_infos(catalog, profile, forced_base)
}

fn group_by_wire(infos: Vec<ModelInfo>) -> Result<BTreeMap<WireApi, Vec<ModelInfo>>, BuiltinError> {
    let mut grouped: BTreeMap<WireApi, Vec<ModelInfo>> = BTreeMap::new();
    for model in infos {
        grouped.entry(model.wire_api).or_default().push(model);
    }
    Ok(grouped)
}

fn profile_base_url(
    profile: &BuiltinProviderProfile,
    overrides: &BuiltinOverrides,
) -> Option<String> {
    overrides
        .base_urls
        .get(profile.id)
        .cloned()
        .or_else(|| profile.base_url.map(str::to_owned))
}

fn register_env_route(
    models: &mut Models,
    profile: &BuiltinProviderProfile,
    provider: Box<dyn Provider>,
    context: &Arc<dyn AuthContext>,
    compat: CompatMetadata,
) -> Result<(), BuiltinError> {
    let source = match profile.api_key_env {
        Some(env_var) => {
            let resolver = BuiltinEnvAuthResolver::new(
                Arc::clone(context),
                env_var,
                profile.auth_scheme.clone(),
            );
            let source = AuthProvenanceSource::Environment {
                name: env_var.to_owned(),
            };
            return models
                .register_route(provider, Arc::new(resolver), source, compat)
                .map_err(|source| BuiltinError::Registration {
                    provider: profile.id.into(),
                    source,
                });
        }
        None => AuthProvenanceSource::Static,
    };
    // Env-less profiles (e.g. cloudflare-ai-gateway) register with a
    // label-only descriptor: dispatch needs an explicit route or credential.
    let descriptor = match profile.credential_label {
        Some(label) => AuthDescriptor::Resolved {
            source: label.to_owned(),
        },
        None => AuthDescriptor::Resolved {
            source: profile.name.to_owned(),
        },
    };
    let _ = source;
    models
        .register(provider, descriptor, compat)
        .map_err(|source| BuiltinError::Registration {
            provider: profile.id.into(),
            source,
        })
}

fn register_classifiers(
    models: &mut Models,
    catalog: &Catalog,
    context: &Arc<dyn AuthContext>,
    client: &Arc<HttpClient>,
    overrides: &BuiltinOverrides,
    report: &mut BuiltinReport,
) -> Result<(), BuiltinError> {
    for (provider_id, api_id) in catalog_routes::CLASSIFIERS {
        let profile = crate::providers::builtin_profile(provider_id)
            .expect("classifier builtin profile exists");
        let mut records = classifier_records(catalog, provider_id, api_id)?;
        if let Some(base) = overrides.base_urls.get(*provider_id) {
            for record in &mut records {
                record.base_url.clone_from(base);
            }
        }
        let (resolver, source) = builtin_classifier_auth(profile, context);
        if install_builtin_classifier(models, client, records, (resolver, Some(source)))? {
            models.mark_builtin_classifier_auth(provider_id, &crate::types::ApiId::new(*api_id));
            report.classifier_apis.push((*api_id).into());
        }
    }
    Ok(())
}

fn classifier_records(
    catalog: &Catalog,
    provider: &str,
    api: &str,
) -> Result<Vec<ClassifierModelRecord>, BuiltinError> {
    catalog
        .models(provider, CatalogOperation::Classifier)
        .into_iter()
        .flatten()
        .filter(|entry| entry.api == api)
        .map(classifier_record)
        .collect()
}

fn install_builtin_classifier(
    models: &mut Models,
    client: &HttpClient,
    records: Vec<ClassifierModelRecord>,
    (resolver, source): (Arc<dyn AuthResolver>, Option<AuthProvenanceSource>),
) -> Result<bool, BuiltinError> {
    let Some(record) = records.first().cloned() else {
        return Ok(false);
    };
    let provider = record.provider_id.clone();
    let copilot_v1 = provider == "github-copilot";
    let http = client.clone();
    let result = match record.api.as_str() {
        "typesafe-system-one" => models
            .install_classifier_api(
                Arc::new(crate::api::system_one::TypesafeSystemOneApi::new(http, record)),
                resolver, source, records, copilot_v1,
            )
            .map(|_| ()),
        "openai-decisions" => models
            .install_classifier_api(
                Arc::new(crate::api::openai_decisions::OpenAiDecisionsApi::new(http, record)),
                resolver, source, records, copilot_v1,
            )
            .map(|_| ()),
        "cloudflare-workers-ai-system-one" => models
            .install_classifier_api(
                Arc::new(crate::api::cloudflare_workers_ai_system_one::CloudflareWorkersAiSystemOneApi::new(
                    http, record,
                )),
                resolver, source, records, copilot_v1,
            )
            .map(|_| ()),
        _ => unreachable!("classifier route comes from the built-in catalog route table"),
    };
    result.map_err(|source| BuiltinError::Registration { provider, source })?;
    Ok(true)
}

/// Host configuration for one provider's builtin classifier routes.
#[derive(Default)]
pub struct ClassifierRouteConfig<'a> {
    /// An explicit override for the model's published API base.
    pub base_url: Option<&'a str>,
    /// The host's API-key environment variable override.
    pub api_key_env: Option<&'a str>,
    /// Host defaults merged with the catalog's model headers.
    pub headers: &'a [(String, String)],
}

/// Install one provider's builtin classifier catalog and adapters using the
/// host's store and HTTP client, without replacing its chat or image routes.
/// Copilot and Radius use their account- and gateway-specific registration
/// functions.
pub fn register_host_classifiers(
    models: &mut Models,
    client: &HttpClient,
    store: Arc<dyn crate::CredentialStore>,
    provider: &str,
    config: ClassifierRouteConfig<'_>,
) -> Result<(), BuiltinError> {
    if provider == "github-copilot" {
        return Ok(());
    }
    let Some(profile) = crate::providers::builtin_profile(provider) else {
        return Ok(());
    };
    let catalog = Catalog::builtin().map_err(|error| BuiltinError::Catalog(error.to_string()))?;
    let resolver = crate::auth::builtin::host_classifier(
        profile,
        models.auth_context().clone(),
        store,
        crate::auth::oauth::builtin_oauth_provider(provider),
        config.api_key_env,
    );
    for (_, api) in catalog_routes::CLASSIFIERS
        .iter()
        .filter(|(id, _)| *id == provider)
    {
        let mut records = classifier_records(catalog, provider, api)?;
        for record in &mut records {
            if let Some(base) = config.base_url {
                record.base_url = base.to_owned();
            }
            record.headers.extend(
                config
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), Some(value.clone()))),
            );
        }
        install_builtin_classifier(models, client, records, (resolver.clone(), None))?;
    }
    Ok(())
}

/// Install classifiers from a host's restored Radius directory on its validated
/// gateway. The same gateway owns the OAuth flow and bounds model dispatch.
pub fn register_radius_classifiers(
    models: &mut Models,
    gateway: &RadiusGateway,
    store: Arc<dyn crate::CredentialStore>,
    cached: &[crate::catalog::CatalogRecord],
) -> Result<(), BuiltinError> {
    let records = cached
        .iter()
        .filter_map(|row| {
            let crate::catalog::CatalogRecord::Classifier(record) = row else {
                return None;
            };
            (record.provider_id == "radius"
                && record.api.as_str() == PI_DECISION_ID
                && gateway.owns_url(&record.base_url))
            .then(|| record.clone())
        })
        .collect::<Vec<_>>();
    if records.is_empty() {
        return Ok(());
    }
    let resolver = crate::auth::builtin::host_classifier(
        radius_profile(),
        models.auth_context().clone(),
        store,
        Some(gateway.oauth_flow()),
        None,
    );
    let api = crate::api::pi_decision::PiDecisionApi::new(
        gateway.http_client().clone(),
        gateway.classifier_registration_record(),
    )
    .bound_to_gateway(gateway.scope());
    models
        .install_classifier_api(Arc::new(api), resolver, None, records, false)
        .map_err(|source| BuiltinError::Registration {
            provider: "radius".into(),
            source,
        })?;
    Ok(())
}

/// Install the two published Copilot classifier routes in an existing collection
/// using the host's account resolver. Chat routes and the credential store are
/// supplied separately by the host. The host owns account-aware discovery.
///
/// Pass the records of an already validated, visible provider shard. Only
/// classifier rows for Copilot on its two known APIs are admitted. Cached
/// metadata can add a model or update its metadata while the local protocol,
/// fallback endpoint, and headers remain authoritative.
pub fn register_copilot_classifiers(
    models: &mut Models,
    client: &HttpClient,
    resolver: Arc<dyn AuthResolver>,
    cached: &[crate::catalog::CatalogRecord],
) -> Result<(), BuiltinError> {
    const PROVIDER: &str = "github-copilot";
    let catalog = Catalog::builtin().map_err(|error| BuiltinError::Catalog(error.to_string()))?;
    for (provider, api) in catalog_routes::CLASSIFIERS {
        if *provider != PROVIDER {
            continue;
        }
        let mut records = classifier_records(catalog, provider, api)?;
        let Some(route) = records.first().cloned() else {
            continue;
        };
        for cached in cached {
            let crate::catalog::CatalogRecord::Classifier(update) = cached else {
                continue;
            };
            if update.provider_id != PROVIDER || update.api != route.api {
                continue;
            }
            let local = catalog.model(PROVIDER, CatalogOperation::Classifier, &update.id);
            if local.is_some_and(|local| local.api != *api) {
                continue;
            }
            let existing = records.iter().position(|model| model.id == update.id);
            let mut model = update.clone();
            let local = existing.map_or(&route, |index| &records[index]);
            model.base_url.clone_from(&local.base_url);
            model.headers.clone_from(&local.headers);
            if let Some(index) = existing {
                records[index] = model;
            } else {
                records.push(model);
            }
        }
        install_builtin_classifier(models, client, records, (resolver.clone(), None))?;
    }
    Ok(())
}

#[allow(clippy::type_complexity)]
fn register_one_classifier<O: Send + 'static>(
    models: &mut Models,
    api: Box<dyn crate::api::ClassifierApi<O>>,
    profile: &BuiltinProviderProfile,
    context: &Arc<dyn AuthContext>,
    records: Vec<ClassifierModelRecord>,
) -> Result<(), RegistrationError> {
    let provider_id = api.provider_id().to_owned();
    let api_id = api.api_id().clone();
    let api: Arc<dyn crate::api::ClassifierApi<O>> = Arc::from(api);
    let (resolver, source) = builtin_classifier_auth(profile, context);
    models.install_classifier_api(api, resolver, Some(source), records, false)?;
    models.mark_builtin_classifier_auth(&provider_id, &api_id);
    Ok(())
}

fn builtin_classifier_auth(
    profile: &BuiltinProviderProfile,
    context: &Arc<dyn AuthContext>,
) -> (Arc<dyn AuthResolver>, AuthProvenanceSource) {
    match profile.api_key_env {
        Some(env_var) => (
            Arc::new(BuiltinEnvAuthResolver::new(
                Arc::clone(context),
                env_var,
                profile.auth_scheme.clone(),
            )) as Arc<dyn AuthResolver>,
            AuthProvenanceSource::Environment {
                name: env_var.to_owned(),
            },
        ),
        None => (
            Arc::new(crate::auth::StaticAuthResolver::new(
                profile.auth_scheme.clone(),
                secrecy::SecretString::from(String::new()),
            )) as Arc<dyn AuthResolver>,
            AuthProvenanceSource::Static,
        ),
    }
}

fn register_images(
    models: &mut Models,
    catalog: &Catalog,
    context: &Arc<dyn AuthContext>,
    client: &Arc<HttpClient>,
    overrides: &BuiltinOverrides,
    report: &mut BuiltinReport,
) -> Result<(), BuiltinError> {
    let (provider_id, api_id) = catalog_routes::IMAGE;
    let Some(profile) = crate::providers::builtin_profile(provider_id) else {
        return Ok(());
    };
    let mut records = openrouter_image_records(catalog)?;
    if let Some(base) = overrides.base_urls.get(provider_id) {
        for record in &mut records {
            record.base_url.clone_from(base);
        }
    }
    let resolver = Arc::new(BuiltinEnvAuthResolver::new(
        Arc::clone(context),
        profile.api_key_env.unwrap_or("OPENROUTER_API_KEY"),
        profile.auth_scheme.clone(),
    ));
    if install_openrouter_images(
        models,
        client,
        resolver,
        Some(AuthProvenanceSource::Environment {
            name: "OPENROUTER_API_KEY".to_owned(),
        }),
        records,
    )? {
        models.mark_builtin_image_auth(provider_id, &crate::types::ApiId::new(api_id));
        report.image_apis.push(api_id.into());
    }
    Ok(())
}

fn openrouter_image_records(catalog: &Catalog) -> Result<Vec<ImageModelRecord>, BuiltinError> {
    catalog
        .models(catalog_routes::IMAGE.0, CatalogOperation::Image)
        .into_iter()
        .flatten()
        .map(image_record)
        .collect()
}

/// Install the bundled OpenRouter image models using a host's transport and
/// request-time credentials. Chat routes and their auth configuration are untouched.
pub fn register_openrouter_images(
    models: &mut Models,
    client: &HttpClient,
    resolver: Arc<dyn AuthResolver>,
    base_url: &str,
    headers: &[(String, Option<String>)],
) -> Result<(), BuiltinError> {
    let catalog = Catalog::builtin().map_err(|error| BuiltinError::Catalog(error.to_string()))?;
    let mut records = openrouter_image_records(catalog)?;
    for record in &mut records {
        record.base_url = base_url.to_owned();
        record.headers = headers.to_vec();
    }
    install_openrouter_images(models, client, resolver, None, records)?;
    Ok(())
}

fn install_openrouter_images(
    models: &mut Models,
    client: &HttpClient,
    resolver: Arc<dyn AuthResolver>,
    source: Option<AuthProvenanceSource>,
    records: Vec<ImageModelRecord>,
) -> Result<bool, BuiltinError> {
    let Some(record) = records.first().cloned() else {
        return Ok(false);
    };
    let api = Arc::new(crate::api::openrouter_images::OpenRouterImagesApi::new(
        client.clone(),
        record,
    ));
    models
        .install_image_api(api, resolver, source, records)
        .map_err(|error| BuiltinError::Construction {
            provider: catalog_routes::IMAGE.0.into(),
            message: error.to_string(),
        })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_info::ModelCapabilities;

    #[test]
    fn canonical_route_replaces_uniquely_owned_inner_catalog() {
        let inner = crate::test_support::MockProvider::new("wire", vec![]);
        let mut route = CanonicalRoute {
            id: "canonical".into(),
            models: inner.models().to_vec(),
            inner: Arc::new(inner),
            builtin_auth: false,
        };
        let replacement = vec![ModelInfo::new(
            "replacement",
            "Replacement",
            WireApi::OpenAiCompletions,
            ModelCapabilities::new(4096, 1024),
        )];
        route.replace_model_catalog(replacement.clone()).unwrap();
        assert_eq!(route.models(), replacement);
        assert_eq!(route.inner.models(), replacement);
    }

    #[test]
    fn canonical_preparation_retains_selected_model_and_refuses_shared_catalog_mutation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct PreparingRoute {
            models: Vec<ModelInfo>,
            prepared: Arc<dyn Provider>,
            preparations: Arc<AtomicUsize>,
        }
        impl Provider for PreparingRoute {
            fn id(&self) -> &str {
                "preparation-source"
            }
            fn models(&self) -> &[ModelInfo] {
                &self.models
            }
            fn prepare_model_call(
                &self,
                model: &mut ModelInfo,
                auth: &mut ResolvedAuth,
            ) -> Result<Option<Arc<dyn Provider>>, ProviderError> {
                self.preparations.fetch_add(1, Ordering::SeqCst);
                model.base_url = Some("https://prepared.invalid/frozen".into());
                auth.base_url = model.base_url.clone();
                Ok(Some(self.prepared.clone()))
            }
            fn stream_prepared(&self, _: Request, _: ResolvedAuth) -> EventStream {
                panic!("dispatch must use the selected prepared adapter")
            }
        }

        let prepared_inner: Arc<dyn Provider> =
            Arc::new(crate::test_support::MockProvider::new("wire", vec![]));
        let original_inner_models = prepared_inner.models().to_vec();
        let preparations = Arc::new(AtomicUsize::new(0));
        let route = builtin_route(
            "opencode",
            original_inner_models.clone(),
            Box::new(PreparingRoute {
                models: original_inner_models.clone(),
                prepared: prepared_inner.clone(),
                preparations: preparations.clone(),
            }),
        );
        let mut selected = original_inner_models[0].clone();
        let mut auth = crate::test_support::resolved_auth();
        let mut prepared = route
            .prepare_model_call(&mut selected, &mut auth)
            .unwrap()
            .unwrap();
        assert_eq!(preparations.load(Ordering::SeqCst), 1);
        assert_eq!(prepared.id(), "opencode");
        assert_eq!(prepared.models(), [selected.clone()]);
        assert_eq!(
            selected.base_url.as_deref(),
            Some("https://prepared.invalid/frozen")
        );
        assert_eq!(auth.base_url, selected.base_url);

        let error = Arc::get_mut(&mut prepared)
            .unwrap()
            .replace_model_catalog(vec![])
            .unwrap_err();
        assert!(matches!(error, ProviderError::Config(_)));
        assert_eq!(prepared.models(), [selected]);
        assert_eq!(prepared_inner.models(), original_inner_models);
        assert_eq!(preparations.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn builtin_pricing_ingestion_retains_finite_number_thresholds() {
        let mut entry = Catalog::builtin()
            .unwrap()
            .models("openai", CatalogOperation::Chat)
            .unwrap()
            .next()
            .unwrap()
            .clone();
        entry.raw["cost"]["tiers"] = serde_json::json!([
            {"inputTokensAbove": -2, "input": 99, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            {"inputTokensAbove": -0.5, "input": 2, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            {"inputTokensAbove": 0.5, "input": 3, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            {"inputTokensAbove": 9_007_199_254_740_992_u64, "input": 4, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            {"inputTokensAbove": 9_007_199_254_740_993_u64, "input": 5, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        ]);
        let pricing = catalog_pricing(&entry).unwrap();
        assert_eq!(pricing.tiers.len(), 5);
        assert_eq!(pricing.effective(0).input_cost_per_mtok, 2.0);
        assert_eq!(pricing.effective(1).input_cost_per_mtok, 3.0);
        assert_eq!(
            pricing.tiers[4].input_tokens_above.as_u64(),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(
            pricing.effective(9_007_199_254_740_994).input_cost_per_mtok,
            5.0
        );
    }
    struct NoAmbient;

    impl AuthContext for NoAmbient {
        fn env(&self, name: &str) -> Result<Option<String>, crate::auth::AuthContextError> {
            assert!(
                !matches!(name, "AZURE_OPENAI_BASE_URL" | "AZURE_OPENAI_RESOURCE_NAME"),
                "selected scoped fields must not read ambient values"
            );
            Ok(None)
        }

        fn file_exists(&self, _: &str) -> Result<bool, crate::auth::AuthContextError> {
            panic!("Azure route preparation must not discover credential files")
        }
    }

    #[test]
    fn azure_blank_scoped_base_allows_same_scope_resource_before_model_fallback() {
        for wire in [WireApi::OpenAiCompletions, WireApi::AzureOpenAiResponses] {
            for base in ["", "  \t "] {
                for model_base in [None, Some("https://wrong-model.example.com")] {
                    let route = AzureCatalogProvider::from_models(
                        vec![],
                        Arc::new(NoAmbient),
                        Arc::new(HttpClient::new()),
                        None,
                    );
                    let mut model = ModelInfo::new(
                        "model",
                        "model",
                        wire,
                        ModelCapabilities::new(4096, 1024).with_streaming(true),
                    );
                    model.base_url = model_base.map(str::to_owned);
                    if let crate::WireCompat::AzureOpenAiResponses(compat) = &mut model.compat {
                        compat.source = crate::model_info::OpenAiResponsesSourceCompat {
                            supports_mid_convo_system_messages: Some(true),
                            supports_additional_tools: Some(true),
                            supports_tool_search: Some(false),
                            supports_strict_mode: Some(false),
                            supports_grammar_tools: Some(true),
                            supports_mid_convo_effort: Some(false),
                            ..Default::default()
                        };
                    }
                    let frozen_compat = model.compat.clone();
                    let mut auth = crate::test_support::resolved_auth();
                    auth.env = [
                        ("AZURE_OPENAI_BASE_URL".into(), base.into()),
                        (
                            "AZURE_OPENAI_RESOURCE_NAME".into(),
                            "scoped-resource".into(),
                        ),
                    ]
                    .into();
                    let prepared = route.prepare_model_call(&mut model, &mut auth);
                    assert_eq!(
                        model.compat, frozen_compat,
                        "auth endpoint finalization preserves frozen projection/source controls"
                    );
                    assert!(
                        prepared.is_ok(),
                        "wire={wire}, base={base:?}: {:?}",
                        prepared.err()
                    );
                    assert_eq!(
                        model.base_url.as_deref(),
                        Some("https://scoped-resource.openai.azure.com/openai/v1"),
                        "wire={wire}, base={base:?}, model_base={model_base:?}"
                    );
                }
            }
        }
    }
}
