//! AWS Bedrock provider profile.
//!
//! Endpoint, route identity, model catalog and immutable dispatch
//! configuration live here. Bedrock Converse request projection, SigV4
//! signing, event-stream decoding and the direct Chat API live in
//! [`crate::api::bedrock`].

use std::sync::{Arc, OnceLock};

#[cfg(feature = "builtins")]
use secrecy::ExposeSecret;
use secrecy::SecretString;

use crate::auth::aws::sigv4::AwsCredentials;
use crate::catalog::CatalogModel;
use crate::http::HttpClient;
use crate::model_info::WireApi;
use crate::provider::routes::BedrockRouteContext;
#[cfg(feature = "builtins")]
use crate::provider::routes::BuiltinBedrockRetry;
use crate::provider::{ModelInfo, ProviderError, ProviderErrorSummary};
use crate::retry::smithy as retry;

#[cfg(feature = "builtins")]
impl BuiltinBedrockRetry {
    fn host_settings(
        &self,
    ) -> Result<(Option<retry::SmithyRetryMode>, Option<u32>), ProviderError> {
        let mode = self.host.env_raw("AWS_RETRY_MODE").map_err(|_| {
            ProviderError::Config(ProviderErrorSummary::attested_static(
                "could not read AWS_RETRY_MODE",
            ))
        })?;
        let attempts = self.host.env_raw("AWS_MAX_ATTEMPTS").map_err(|_| {
            ProviderError::Config(ProviderErrorSummary::attested_static(
                "could not read AWS_MAX_ATTEMPTS",
            ))
        })?;
        Ok((
            mode.as_deref().map(bedrock_retry_mode),
            attempts.as_deref().and_then(retry::parse_max_attempts),
        ))
    }

    pub(crate) fn config_without_profile(
        &self,
        mut config: retry::SmithyRetryConfig,
    ) -> Result<retry::SmithyRetryConfig, ProviderError> {
        let (mode, attempts) = self.host_settings()?;
        config.mode = mode.unwrap_or(config.mode);
        config.max_attempts = attempts.unwrap_or(config.max_attempts);
        Ok(config)
    }

    pub(crate) async fn config_for_call(
        &self,
        mut config: retry::SmithyRetryConfig,
        auth: &crate::auth::ResolvedAuth,
    ) -> Result<retry::SmithyRetryConfig, ProviderError> {
        let (host_mode, host_attempts) = self.host_settings()?;
        if let (Some(mode), Some(max_attempts)) = (host_mode, host_attempts) {
            config.mode = mode;
            config.max_attempts = max_attempts;
            return Ok(config);
        }

        let scoped_profile = auth
            .env
            .get("AWS_PROFILE")
            .map(ExposeSecret::expose_secret)
            .filter(|profile| !profile.is_empty());
        let host_profile;
        let profile = match self.configured_profile.as_deref().or(scoped_profile) {
            Some(profile) => profile,
            None => {
                host_profile = self.host.env_raw("AWS_PROFILE").map_err(|_| {
                    ProviderError::Config(ProviderErrorSummary::attested_static(
                        "could not read AWS_PROFILE",
                    ))
                })?;
                host_profile
                    .as_deref()
                    .filter(|profile| !profile.is_empty())
                    .unwrap_or("default")
            }
        };

        // Smithy overlays config on credentials per key. Select the winning
        // profile entry before interpreting it, so a malformed config value
        // shadows the corresponding credentials value.
        let (profile_mode, profile_attempts) = self
            .shared_file("AWS_CONFIG_FILE", "config")
            .await?
            .as_deref()
            .map(|text| retry::read_profile_retry_entries(text, Some(profile)))
            .unwrap_or_default();
        let (credentials_mode, credentials_attempts) = if (host_mode.is_none()
            && profile_mode.is_none())
            || (host_attempts.is_none() && profile_attempts.is_none())
        {
            self.shared_file("AWS_SHARED_CREDENTIALS_FILE", "credentials")
                .await?
                .as_deref()
                .map(|text| retry::read_credentials_profile_retry_entries(text, profile))
                .unwrap_or_default()
        } else {
            (None, None)
        };
        config.mode = host_mode.unwrap_or_else(|| {
            profile_mode
                .or(credentials_mode)
                .as_deref()
                .map_or(config.mode, bedrock_retry_mode)
        });
        config.max_attempts = match host_attempts {
            Some(attempts) => attempts,
            None => profile_attempts
                .or(credentials_attempts)
                .as_deref()
                .and_then(retry::parse_max_attempts)
                .unwrap_or(config.max_attempts),
        };
        Ok(config)
    }

    async fn shared_file(
        &self,
        variable: &str,
        filename: &str,
    ) -> Result<Option<String>, ProviderError> {
        let path =
            crate::auth::aws::local::shared_file_path(self.host.as_ref(), None, variable, filename)
                .map_err(|error| ProviderError::Config(error.into_safe_provider_summary()))?;
        match path {
            Some(path) => Ok(tokio::fs::read_to_string(path).await.ok()),
            None => Ok(None),
        }
    }
}

#[cfg(feature = "builtins")]
fn bedrock_retry_mode(value: &str) -> retry::SmithyRetryMode {
    // Smithy's Bedrock client enables adaptive mode only for this raw value.
    if value == "adaptive" {
        retry::SmithyRetryMode::Adaptive
    } else {
        retry::SmithyRetryMode::Standard
    }
}

/// Whether `base_url` is a standard AWS Bedrock runtime endpoint.
pub fn is_standard_bedrock_endpoint(base_url: &str) -> bool {
    crate::auth::aws::local::bedrock_endpoint_region(base_url).is_some()
}

/// Reject the explicit placeholder-signing mode for standard AWS endpoints.
pub fn validate_proxy_placeholder_endpoint(base_url: &str) -> Result<(), ProviderError> {
    if is_standard_bedrock_endpoint(base_url) {
        return Err(ProviderError::Config(ProviderErrorSummary::sanitized(
            "Bedrock ProxyPlaceholderSigning requires a caller-supplied nonstandard endpoint; \
                 standard AWS endpoints reject this mode",
        )));
    }
    Ok(())
}

/// Model families accepted for IDs outside the route catalog. `openai` covers
/// Bedrock-hosted GPT-OSS/GPT models (pi's effort engine carries dedicated
/// `gpt-oss`/`gpt-` arms keyed on the model id).
pub(crate) const SUPPORTED_FAMILIES: &[&str] =
    &["anthropic", "meta", "mistral", "amazon", "cohere", "openai"];

/// Fixed nonsecret placeholder identity for the explicit
/// proxy-placeholder-signing mode. These well-known values carry no
/// AWS account authority; the mode exists to reach a caller-supplied local
/// proxy without reading any real credential source, and it keeps a real
/// SigV4 signature instead of claiming unsigned `NoAuth`.
pub const PROXY_PLACEHOLDER_ACCESS_KEY_ID: &str = "dummy-access-key";
/// Fixed nonsecret placeholder secret key (see
/// [`PROXY_PLACEHOLDER_ACCESS_KEY_ID`]).
pub const PROXY_PLACEHOLDER_SECRET_ACCESS_KEY: &str = "dummy-secret-key";

/// Fixed nonsecret placeholder SigV4 credentials for a frozen region.
///
/// Part of the explicit proxy-placeholder-signing mode (see
/// [`proxy_placeholder_auth`]).
pub fn proxy_placeholder_credentials(region: &str) -> AwsCredentials {
    AwsCredentials {
        access_key_id: SecretString::from(PROXY_PLACEHOLDER_ACCESS_KEY_ID),
        secret_access_key: SecretString::from(PROXY_PLACEHOLDER_SECRET_ACCESS_KEY),
        session_token: None,
        region: region.to_owned(),
        expires_at: None,
    }
}

/// Build the explicit no-real-credential proxy-placeholder prepared
/// authentication for a caller-supplied nonstandard endpoint and frozen
/// region.
pub fn proxy_placeholder_auth(
    endpoint: &str,
    region: &str,
) -> Result<crate::auth::ResolvedAuth, ProviderError> {
    validate_proxy_placeholder_endpoint(endpoint)?;
    Ok(crate::auth::ResolvedAuth {
        env: Default::default(),
        scheme: crate::auth::AuthScheme::AwsSigV4(proxy_placeholder_credentials(region)),
        secret: SecretString::from(""),
        base_url: Some(endpoint.to_owned()),
        account_id: None,
        provenance: crate::auth::AuthProvenance {
            source: crate::auth::AuthProvenanceSource::AwsSigV4 {
                source: crate::auth::AwsCredentialSource::ProxyPlaceholder,
            },
            fallback: crate::auth::AuthFallback::NotAttempted,
        },
    })
}

/// Canonical provider-facing name for the neutral Bedrock route context.
pub type BedrockProvider = BedrockRouteContext;

impl BedrockRouteContext {
    /// Classify a candidate endpoint before wire selection.
    pub(crate) fn is_standard_endpoint(base_url: &str) -> bool {
        is_standard_bedrock_endpoint(base_url)
    }

    /// Validate the endpoint selected for placeholder signing.
    pub(crate) fn validate_placeholder_endpoint(base_url: &str) -> Result<(), ProviderError> {
        validate_proxy_placeholder_endpoint(base_url)
    }

    /// Construct a credential-free Bedrock provider profile.
    pub fn new(base_url: Option<String>, client: Arc<HttpClient>) -> Self {
        Self::from_models(base_url, client, model_catalog())
    }

    pub(crate) fn from_models(
        base_url: Option<String>,
        client: Arc<HttpClient>,
        models: Vec<ModelInfo>,
    ) -> Self {
        Self {
            provider_identity: "bedrock".into(),
            base_url,
            models,
            client,
            placeholder_client: None,
            #[cfg(feature = "builtins")]
            builtin_proxy: None,
            #[cfg(feature = "builtins")]
            builtin_retry: None,
            retry: retry::SmithyRetryConfig::default(),
        }
    }

    /// Replace the model catalog for a direct adapter or test.
    pub fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.models = models;
        self
    }

    /// Bind capture and replay to the registered canonical provider identity.
    #[cfg(feature = "builtins")]
    pub(crate) fn with_provider_identity(mut self, provider: &str) -> Self {
        self.provider_identity = provider.to_owned();
        self
    }

    #[cfg(feature = "builtins")]
    pub(crate) fn with_builtin_host(
        mut self,
        context: Arc<dyn crate::auth::AuthContext>,
        proxy: Arc<crate::auth::aws::proxy::BedrockProxy>,
        auth: &crate::auth::builtin_aws::BuiltinAwsConfig,
    ) -> Self {
        self.builtin_proxy = Some(proxy);
        // The Pi 1.6.1 release lock uses Smithy 3.41.1, where these constants
        // are always active.
        self.retry.smithy_2026 = true;
        let profile = match &auth.selection {
            Some(crate::auth::aws::local::AwsAuthSelection::Profile(profile))
                if !profile.is_empty() =>
            {
                Some(profile.as_str())
            }
            _ => auth
                .scoped
                .profile
                .as_deref()
                .filter(|profile| !profile.is_empty()),
        };
        self.builtin_retry = Some(BuiltinBedrockRetry {
            host: context,
            configured_profile: profile.map(str::to_owned),
        });
        self
    }

    /// Freeze an explicit AWS retry configuration.
    pub fn with_retry_config(self, retry: retry::SmithyRetryConfig) -> Self {
        Self {
            retry,
            #[cfg(feature = "builtins")]
            builtin_retry: None,
            ..self
        }
    }

    /// Attach the dedicated HTTP/1.1 client used only by the explicit
    /// proxy-placeholder-signing mode.
    pub fn with_placeholder_client(mut self, client: Arc<HttpClient>) -> Self {
        self.placeholder_client = Some(client);
        self
    }

    /// Replace the HTTP client with a shared one.
    pub fn with_client(self, client: Arc<HttpClient>) -> Self {
        Self {
            client,
            #[cfg(feature = "builtins")]
            builtin_proxy: None,
            ..self
        }
    }

    /// Access the shared HTTP client.
    pub fn http_client(&self) -> &Arc<HttpClient> {
        &self.client
    }

    /// Return model families accepted for unlisted IDs.
    pub fn supported_model_families(&self) -> Vec<&str> {
        SUPPORTED_FAMILIES.to_vec()
    }

    /// Validate a registered Converse model ID or ARN, or an unlisted ID
    /// in a supported family.
    pub fn validate_model_id(&self, model_id: &str) -> Result<(), ProviderError> {
        let family = model_id.split('.').next().unwrap_or("");
        let mut arn = model_id.splitn(6, ':');
        let bedrock_arn = matches!(
            (arn.next(), arn.next(), arn.next(), arn.next(), arn.next(), arn.next()),
            (Some("arn"), Some("aws" | "aws-cn" | "aws-us-gov"), Some("bedrock"),
             Some(region), Some(_), Some(resource))
                if !region.is_empty() && resource.split_once('/').is_some_and(
                    |(kind, name)| !kind.is_empty() && !name.is_empty()
                )
        );
        // A registered ID can name a regional inference profile or a family
        // outside the unlisted-model set. It still occupies one URL segment.
        if SUPPORTED_FAMILIES.contains(&family)
            || (model_id.starts_with(|ch: char| ch.is_ascii_alphanumeric())
                && model_id.bytes().all(|ch| {
                    ch.is_ascii_alphanumeric()
                        || matches!(ch, b'.' | b'-' | b'_' | b':')
                        || (bedrock_arn && ch == b'/')
                })
                && self.models.iter().any(|model| {
                    model.id == model_id && model.wire_api == WireApi::BedrockConverseStream
                }))
        {
            Ok(())
        } else {
            Err(ProviderError::Config(ProviderErrorSummary::sanitized(
                format!(
                    "unsupported Bedrock model family '{family}' in model ID '{model_id}'; supported families: {}",
                    SUPPORTED_FAMILIES.join(", ")
                ),
            )))
        }
    }
}

/// Redact AWS credentials for safe display.
pub fn redact_credentials(_access_key_id: &str, _secret_key: &str) -> String {
    "***".to_string()
}

/// Model metadata from the reviewed Amazon Bedrock catalog.
///
/// The standalone route resolves standard AWS endpoints through its
/// configured endpoint and authentication region.
pub fn model_catalog() -> Vec<ModelInfo> {
    static MODELS: OnceLock<Vec<ModelInfo>> = OnceLock::new();
    MODELS
        .get_or_init(|| {
            let entries: Vec<serde_json::Value> = serde_json::from_slice(include_bytes!(
                "../../resources/catalog/providers/amazon-bedrock.json"
            ))
            .expect("validated Amazon Bedrock provider catalog");
            entries
                .iter()
                .map(|entry| {
                    let mut model = CatalogModel::parse("amazon-bedrock", entry)
                        .and_then(|row| row.to_chat_model_info())
                        .expect("validated Amazon Bedrock chat record");
                    if model
                        .base_url
                        .as_deref()
                        .is_some_and(is_standard_bedrock_endpoint)
                    {
                        model.base_url = None;
                    }
                    model
                })
                .collect()
        })
        .clone()
}
