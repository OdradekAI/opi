//! pi-messages Provider profile.
//!
//! Radius endpoint selection, its mixed gateway catalog and client ownership
//! live here. Pi Messages and Pi Decision dispatch live in their API modules.

use std::sync::Arc;

use crate::http::HttpClient;
use crate::model_info::WireApi;
use crate::provider::ModelInfo;
use crate::provider::routes::PiMessagesRouteContext;
use crate::registry::ModelCapabilities;

/// Default Radius gateway.
pub const BASE_URL: &str = "https://radius.pi.dev";

/// Canonical provider-facing name for the neutral Pi Messages route context.
pub type PiMessagesProvider = PiMessagesRouteContext;

impl std::fmt::Debug for PiMessagesRouteContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PiMessagesProvider")
            .field("base_url", &self.base_url)
            .field("models", &self.models)
            .finish_non_exhaustive()
    }
}

impl PiMessagesRouteContext {
    pub fn new(base_url: Option<String>) -> Self {
        let models = if base_url.as_deref().is_none_or(|base| base == BASE_URL) {
            model_catalog().to_vec()
        } else {
            Vec::new()
        };
        Self {
            base_url: base_url.unwrap_or_else(|| BASE_URL.into()),
            client: Arc::new(HttpClient::new()),
            models,
            gateway_origin: None,
        }
    }

    /// Replace the profile's advertised model records.
    pub fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.models = models;
        self
    }

    pub(crate) fn validate_model_origin(
        &self,
        model: &ModelInfo,
    ) -> Result<(), crate::provider::ProviderError> {
        if let (Some(origin), Some(base)) = (&self.gateway_origin, &model.base_url)
            && !gateway_urls::in_scope(base, origin)
        {
            return Err(crate::provider::ProviderError::Config(
                crate::provider::ProviderErrorSummary::attested_static(
                    "Radius model URL does not belong to the configured gateway",
                ),
            ));
        }
        Ok(())
    }
}

/// Fallback chat catalog for a Radius provider constructed with default
/// model metadata.
pub fn model_catalog() -> Vec<ModelInfo> {
    vec![ModelInfo::new(
        "claude-sonnet-4-5",
        "claude-sonnet-4-5",
        WireApi::PiMessages,
        ModelCapabilities::new(200_000, 16_384)
            .with_streaming(true)
            .with_thinking(true)
            .with_images(true),
    )]
}

#[cfg(feature = "builtins")]
pub use gateway::RadiusGateway;

mod gateway_urls {
    pub(super) fn in_scope(value: &str, origin: &str) -> bool {
        url::Url::parse(value)
            .is_ok_and(|url| valid(&url) && url.origin().ascii_serialization() == origin)
    }

    pub(super) fn valid(url: &url::Url) -> bool {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    }
}

#[cfg(feature = "builtins")]
mod gateway {
    use super::{Arc, BASE_URL, HttpClient, ModelInfo, PiMessagesRouteContext};
    use crate::auth::{AuthScheme, OAuthProvider, ResolvedAuth};
    use crate::catalog::{AuthenticatedCatalog, CatalogRecord, ModelsStoreEntry};
    use crate::classifier::{ClassifierModelRecord, PI_DECISION_ID};
    use crate::credential::BoxAuthFuture;
    use crate::provider::{ProviderError, ProviderErrorSummary};
    use secrecy::ExposeSecret;
    use serde::{Deserialize, Serialize};
    use url::Url;

    /// A validated Radius gateway shared by chat, OAuth, and the model catalog.
    pub struct RadiusGateway {
        base_url: String,
        origin: String,
        client: Arc<HttpClient>,
    }

    impl RadiusGateway {
        /// Construct a gateway without network or credential-store access.
        pub fn new(gateway: &str, client: Arc<HttpClient>) -> Result<Self, ProviderError> {
            let gateway = if gateway.contains("://") {
                gateway.to_owned()
            } else {
                format!("https://{gateway}")
            };
            let gateway = gateway_url(&gateway).ok_or_else(|| {
                ProviderError::Config(ProviderErrorSummary::attested_static(
                    "invalid Radius gateway URL",
                ))
            })?;
            Ok(Self {
                base_url: gateway.as_str().trim_end_matches('/').to_owned(),
                origin: gateway.origin().ascii_serialization(),
                client,
            })
        }

        pub(crate) fn is_default(&self) -> bool {
            self.base_url == BASE_URL
        }

        pub(crate) fn http_client(&self) -> &HttpClient {
            &self.client
        }

        /// Canonical origin used for credential and catalog ownership.
        pub fn origin(&self) -> &str {
            &self.origin
        }

        /// Whether this URL belongs to the configured gateway's origin.
        pub fn owns_url(&self, url: &str) -> bool {
            super::gateway_urls::in_scope(url, self.origin())
        }

        /// Build a chat adapter with the supplied current catalog. Model
        /// endpoints must belong to this gateway's origin to dispatch.
        pub fn chat_provider(&self, models: Vec<ModelInfo>) -> PiMessagesRouteContext {
            PiMessagesRouteContext {
                base_url: self.base_url.clone(),
                client: self.client.clone(),
                models,
                gateway_origin: Some(self.origin.clone()),
            }
        }

        pub(crate) fn classifier_registration_record(&self) -> ClassifierModelRecord {
            // The authenticated catalog supplies the selectable models.
            ClassifierModelRecord {
                provider_id: "radius".into(),
                id: String::new(),
                name: String::new(),
                api: crate::types::ApiId::new(PI_DECISION_ID),
                base_url: self.base_url.clone(),
                headers: Vec::new(),
                input_limits: None,
                compat: None,
                input: Vec::new(),
                context_window: 0,
                cost: None,
            }
        }

        /// Build the OAuth flow whose exchange endpoints belong to this origin.
        pub fn oauth_flow(&self) -> Arc<dyn OAuthProvider> {
            Arc::new(
                crate::auth::oauth::radius::RadiusOAuthProvider::with_gateway_client(
                    &self.origin,
                    self.client.client().clone(),
                ),
            )
        }

        pub(crate) fn legacy_catalog(
            origin: &str,
            credential: &[u8],
        ) -> Result<Option<ModelsStoreEntry>, ProviderError> {
            // Deserialize only the metadata needed for import. Serde skips
            // access, refresh, expiry, and any other credential fields.
            let credential: LegacyCredential =
                serde_json::from_slice(credential).map_err(|_| {
                    ProviderError::Config(ProviderErrorSummary::attested_static(
                        "invalid Radius legacy credential JSON",
                    ))
                })?;
            if credential.kind.as_deref() != Some("oauth") {
                return Ok(None);
            }
            let Some(config) = credential
                .gateway_config
                .and_then(|config| serde_json::from_value::<LegacyConfig>(config).ok())
            else {
                return Ok(None);
            };
            let Some(base) = gateway_in_scope(&config.base_url, origin) else {
                return Ok(None);
            };
            let base = base.as_str().trim_end_matches('/');
            let models: Vec<_> = config
                .models
                .into_iter()
                .filter_map(|row| {
                    let model = serde_json::from_value::<GatewayModel>(row).ok()?;
                    model.into_record(base).ok().map(CatalogRecord::from)
                })
                .collect();
            Ok((!models.is_empty()).then(|| ModelsStoreEntry {
                models,
                checked_at: Some(crate::time::now_ms()),
                ..Default::default()
            }))
        }

        pub(crate) fn pi_store_catalog(
            origin: &str,
            bytes: &[u8],
        ) -> Result<Option<ModelsStoreEntry>, ProviderError> {
            let cached: PiStoreEntry = serde_json::from_slice(bytes).map_err(|_| {
                ProviderError::Config(ProviderErrorSummary::attested_static(
                    "invalid Pi Radius models store entry",
                ))
            })?;
            let empty = cached.models.is_empty();
            let models: Vec<_> = cached
                .models
                .iter()
                .filter_map(|row| {
                    if row.get("provider")?.as_str()? != "radius" {
                        return None;
                    }
                    let base = gateway_in_scope(row.get("baseUrl")?.as_str()?, origin)?;
                    let base = base.as_str().trim_end_matches('/');
                    match (
                        row.get("api")?.as_str()?,
                        row.get("type").and_then(serde_json::Value::as_str),
                    ) {
                        ("pi-messages", None | Some("chat")) => {
                            let model: GatewayModel = serde_json::from_value(row.clone()).ok()?;
                            model.into_record(base).ok().map(CatalogRecord::from)
                        }
                        (PI_DECISION_ID, Some("classifier")) => {
                            let model: GatewayClassifier =
                                serde_json::from_value(row.clone()).ok()?;
                            model.into_record(base).ok()
                        }
                        _ => None,
                    }
                })
                .collect();
            Ok((empty || !models.is_empty()).then(|| ModelsStoreEntry {
                models,
                checked_at: cached.checked_at,
                ..Default::default()
            }))
        }
    }

    impl AuthenticatedCatalog for RadiusGateway {
        fn scope(&self) -> &str {
            &self.origin
        }

        fn fetch(
            &self,
            auth: ResolvedAuth,
        ) -> BoxAuthFuture<'_, Result<ModelsStoreEntry, ProviderError>> {
            Box::pin(async move {
                if auth.scheme != AuthScheme::Bearer {
                    return Err(ProviderError::Config(
                        ProviderErrorSummary::attested_static(
                            "Radius catalog refresh requires Bearer authentication",
                        ),
                    ));
                }
                let response = self
                    .client
                    .client()
                    .get(format!("{}/v1/config", self.origin))
                    .header(reqwest::header::ACCEPT, "application/json")
                    .bearer_auth(auth.secret.expose_secret())
                    .timeout(std::time::Duration::from_secs(30))
                    .send()
                    .await
                    .map_err(|error| {
                        if error.is_timeout() {
                            ProviderError::Timeout
                        } else {
                            ProviderError::Network(ProviderErrorSummary::redacted())
                        }
                    })?;
                if !response.status().is_success() {
                    return Err(ProviderError::ServiceFault {
                        status: response.status().as_u16(),
                        error_name: None,
                        retry_after_ms: None,
                        detail: ProviderErrorSummary::attested_static(
                            "Radius config request failed",
                        ),
                    });
                }
                if response.url().origin().ascii_serialization() != self.origin {
                    return Err(invalid_config());
                }
                let config: GatewayConfig = response.json().await.map_err(|error| {
                    if error.is_timeout() {
                        ProviderError::Timeout
                    } else {
                        invalid_config()
                    }
                })?;
                let base =
                    gateway_in_scope(&config.base_url, &self.origin).ok_or_else(invalid_config)?;
                let base = base.as_str().trim_end_matches('/');

                let mut records = config
                    .models
                    .into_iter()
                    .map(|model| model.into_record(base).map(CatalogRecord::from))
                    .collect::<Result<Vec<_>, _>>()?;
                for model in config.classifiers.unwrap_or_default() {
                    records.push(model.into_record(base)?);
                }
                Ok(ModelsStoreEntry {
                    models: records,
                    checked_at: Some(crate::time::now_ms()),
                    ..Default::default()
                })
            })
        }
    }

    fn gateway_url(value: &str) -> Option<Url> {
        Url::parse(value).ok().filter(super::gateway_urls::valid)
    }

    fn gateway_in_scope(value: &str, origin: &str) -> Option<Url> {
        gateway_url(value).filter(|url| url.origin().ascii_serialization() == origin)
    }

    fn invalid_config() -> ProviderError {
        ProviderError::RequestFailed(ProviderErrorSummary::attested_static(
            "invalid Radius gateway config",
        ))
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GatewayConfig {
        base_url: String,
        models: Vec<GatewayModel>,
        classifiers: Option<Vec<GatewayClassifier>>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyCredential {
        #[serde(rename = "type")]
        kind: Option<String>,
        gateway_config: Option<serde_json::Value>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyConfig {
        base_url: String,
        models: Vec<serde_json::Value>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PiStoreEntry {
        models: Vec<serde_json::Value>,
        checked_at: Option<i64>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct GatewayModel {
        id: String,
        name: String,
        reasoning: bool,
        thinking_level_map: Option<serde_json::Map<String, serde_json::Value>>,
        input: Vec<InputModality>,
        cost: serde_json::Map<String, serde_json::Value>,
        context_window: u64,
        max_tokens: u64,
        input_limits: Option<serde_json::Value>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "lowercase")]
    enum InputModality {
        Text,
        Image,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct GatewayClassifier {
        id: String,
        name: String,
        input: Vec<InputModality>,
        cost: serde_json::Map<String, serde_json::Value>,
        context_window: u64,
    }

    impl GatewayClassifier {
        fn into_record(self, base: &str) -> Result<CatalogRecord, ProviderError> {
            if self.input.is_empty() {
                return Err(invalid_config());
            }
            let mut entry = serde_json::to_value(self).map_err(|_| invalid_config())?;
            entry["type"] = "classifier".into();
            entry["api"] = PI_DECISION_ID.into();
            entry["baseUrl"] = base.into();
            crate::catalog::wire::decode_catalog_record("radius", &entry)
                .map_err(|_| invalid_config())
        }
    }

    impl GatewayModel {
        fn into_record(self, base: &str) -> Result<ModelInfo, ProviderError> {
            if self.input.is_empty() {
                return Err(invalid_config());
            }
            let mut entry = serde_json::to_value(self).map_err(|_| invalid_config())?;
            entry["api"] = "pi-messages".into();
            entry["baseUrl"] = base.into();
            let mut record =
                crate::catalog::wire::decode_model_entry(&entry).map_err(|_| invalid_config())?;
            record.capabilities.supports_streaming = true;
            Ok(record)
        }
    }
}
