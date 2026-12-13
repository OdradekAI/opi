//! Provider-neutral route contexts consumed by protocol adapters.
//!
//! A route context carries identity, catalog, endpoint and injected transport
//! state. Concrete provider profiles may expose aliases and constructors, but
//! API adapters depend on these lower contract values instead of profile types.

#[cfg(feature = "provider-protocol-common")]
use std::sync::Arc;

#[cfg(any(feature = "provider-gemini", feature = "provider-bedrock"))]
use crate::http::HttpClient;
#[cfg(any(feature = "provider-gemini", feature = "provider-openai-chat"))]
use crate::model_info::WireApi;
#[cfg(feature = "provider-protocol-common")]
use crate::provider::ModelInfo;

/// Route state shared by Google Gemini-compatible wire adapters.
#[cfg(feature = "provider-gemini")]
#[derive(Clone)]
pub struct GeminiRouteContext {
    pub(crate) provider_identity: String,
    pub(crate) base_url: String,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) uses_default_catalog: bool,
    pub(crate) client: Arc<HttpClient>,
    pub(crate) wire: WireApi,
}

/// Route state owned by Google Vertex AI and consumed by its wire adapter.
#[cfg(feature = "provider-vertex")]
#[derive(Clone)]
pub struct VertexRouteContext {
    pub(crate) project: String,
    pub(crate) location: String,
    pub(crate) base_url: Option<String>,
    pub(crate) inner: GeminiRouteContext,
    pub(crate) express: bool,
}

#[cfg(feature = "provider-vertex")]
impl VertexRouteContext {
    /// Select the default or host-supplied API origin and scope its model path.
    pub(crate) fn resolve_model_endpoint(
        base_url: Option<&str>,
        project_location: Option<(&str, &str)>,
        model_id: &str,
    ) -> String {
        let base = base_url.map(str::to_owned).unwrap_or_else(|| {
            match project_location.map(|(_, location)| location) {
                None | Some("global") => "https://aiplatform.googleapis.com".into(),
                Some(location @ ("us" | "eu")) => {
                    format!("https://aiplatform.{location}.rep.googleapis.com")
                }
                Some(location) => format!("https://{location}-aiplatform.googleapis.com"),
            }
        });
        let base = base.trim_end_matches('/');
        Self::scope_model_endpoint(format!("{base}/v1"), project_location, model_id)
    }

    /// Resolve a custom endpoint for the supplied Vertex model ID.
    /// Catalog entries with a location template use the default endpoint.
    pub(crate) fn custom_model_endpoint(base: &str, model_id: &str) -> Option<String> {
        let base = base.trim();
        if base.is_empty() || base.contains("{location}") {
            return None;
        }
        let version = if vertex_base_has_api_version(base) {
            ""
        } else {
            "/v1"
        };
        Some(Self::scope_model_endpoint(
            format!("{}{version}", base.trim_end_matches('/')),
            None,
            model_id,
        ))
    }

    /// Short names are relative to the publisher collection. A complete
    /// resource name supplies its own project, location and collection.
    fn scope_model_endpoint(
        api_base: String,
        project_location: Option<(&str, &str)>,
        model_id: &str,
    ) -> String {
        if model_id.starts_with("projects/") {
            return api_base;
        }
        match project_location {
            Some((project, location)) => {
                format!(
                    "{api_base}/projects/{project}/locations/{location}/publishers/google/models"
                )
            }
            None => format!("{api_base}/publishers/google/models"),
        }
    }
}

#[cfg(feature = "provider-vertex")]
fn vertex_base_has_api_version(base: &str) -> bool {
    let parsed = url::Url::parse(base);
    let path = parsed.as_ref().map_or(base, url::Url::path);
    path.split('/').any(|part| {
        let Some(version) = part.strip_prefix('v') else {
            return false;
        };
        let (digits, beta) = version
            .split_once("beta")
            .map_or((version, None), |(digits, beta)| (digits, Some(beta)));
        !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && beta.is_none_or(|suffix| suffix.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

/// Inputs for the model retry policy on a registered Bedrock route.
#[cfg(feature = "builtins")]
#[derive(Clone)]
pub(crate) struct BuiltinBedrockRetry {
    pub(crate) host: Arc<dyn crate::auth::AuthContext>,
    pub(crate) configured_profile: Option<String>,
}

/// Route state owned by the AWS Bedrock Converse adapter.
#[cfg(feature = "provider-bedrock")]
#[derive(Clone)]
pub struct BedrockRouteContext {
    pub(crate) provider_identity: String,
    pub(crate) base_url: Option<String>,
    pub(crate) client: Arc<HttpClient>,
    pub(crate) placeholder_client: Option<Arc<HttpClient>>,
    #[cfg(feature = "builtins")]
    pub(crate) builtin_proxy: Option<Arc<crate::auth::aws::proxy::BedrockProxy>>,
    #[cfg(feature = "builtins")]
    pub(crate) builtin_retry: Option<BuiltinBedrockRetry>,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) retry: crate::retry::smithy::SmithyRetryConfig,
}

/// Route state shared by OpenAI Chat Completions-compatible profiles.
#[cfg(feature = "provider-openai-chat")]
#[derive(Clone)]
pub struct OpenAiRouteContext {
    pub(crate) wire: WireApi,
    pub(crate) base_url: String,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) provider_id: String,
    pub(crate) wire_model_override: Option<String>,
    pub(crate) headers: crate::types::headers::ProviderHeaders,
    pub(crate) route_headers: Vec<(String, String)>,
    pub(crate) client: Arc<crate::http::HttpClient>,
}

/// A configured OpenAI Chat route pairing neutral route state with the
/// provider-selected policy contract consumed by the wire adapter.
#[cfg(feature = "provider-openai-chat")]
#[derive(Clone)]
pub struct OpenAiConfiguredRoute {
    pub(crate) route: OpenAiRouteContext,
    pub(crate) policy: crate::provider::policies::OpenAiRoutePolicy,
}

/// Route state shared by the native Mistral Conversations adapter.
#[cfg(feature = "provider-mistral")]
#[derive(Clone)]
pub struct MistralRouteContext {
    pub(crate) provider_identity: String,
    pub(crate) base_url: String,
    pub(crate) client: Arc<crate::http::HttpClient>,
    pub(crate) models: Vec<ModelInfo>,
}

/// Route state shared by the Pi Messages adapter.
#[cfg(feature = "provider-pi-messages")]
#[derive(Clone)]
pub struct PiMessagesRouteContext {
    pub(crate) base_url: String,
    pub(crate) client: Arc<crate::http::HttpClient>,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) gateway_origin: Option<String>,
}

/// Route state shared by the Anthropic Messages adapter.
#[cfg(feature = "provider-anthropic")]
#[derive(Clone)]
pub struct AnthropicRouteContext {
    pub(crate) provider_id: String,
    pub(crate) default_base_url: String,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) headers: crate::types::headers::ProviderHeaders,
    pub(crate) auth_invalid_policy: crate::auth::AuthInvalidPolicy,
    pub(crate) direct_oauth_beta: bool,
    pub(crate) beta_messages_query: bool,
    pub(crate) copilot_headers: bool,
    pub(crate) client: Arc<crate::http::HttpClient>,
    pub(crate) federation: crate::auth::anthropic_federation::FederationCache,
}

/// Route state shared by OpenAI Responses-compatible adapters.
#[cfg(feature = "provider-openai-responses")]
#[derive(Clone)]
pub struct OpenAiResponsesRouteContext {
    pub(crate) base_url: String,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) config: crate::provider::policies::ResponsesConfig,
    pub(crate) provider_id: String,
    pub(crate) headers: crate::types::headers::ProviderHeaders,
    pub(crate) route_headers: Vec<(String, String)>,
    pub(crate) client: Arc<crate::http::HttpClient>,
}

/// A configured OpenAI Responses route pairing neutral route state with the
/// provider-selected policy contract consumed by the wire adapter.
#[cfg(feature = "provider-openai-responses")]
#[derive(Clone)]
pub struct OpenAiResponsesConfiguredRoute {
    pub(crate) route: OpenAiResponsesRouteContext,
    pub(crate) policy: crate::provider::policies::OpenAiResponsesRoutePolicy,
}

/// Route state shared by Azure's Chat and Responses wire adapters.
#[cfg(feature = "provider-azure-openai")]
#[derive(Clone)]
pub struct AzureRouteContext {
    pub(crate) endpoint: String,
    pub(crate) api_version: String,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) inner: OpenAiConfiguredRoute,
    pub(crate) client: Arc<crate::http::HttpClient>,
    pub(crate) deployment_map: Option<String>,
}

#[cfg(feature = "provider-azure-openai")]
impl AzureRouteContext {
    pub(crate) fn is_resource_endpoint(url: &url::Url) -> bool {
        const HOST_SUFFIXES: [&str; 3] = [
            ".openai.azure.com",
            ".cognitiveservices.azure.com",
            ".ai.azure.com",
        ];
        url.host_str()
            .is_some_and(|host| HOST_SUFFIXES.iter().any(|suffix| host.ends_with(suffix)))
    }
}

/// Route state shared by the subscription-specific Codex Responses adapters.
#[cfg(feature = "provider-openai-codex-responses")]
#[derive(Clone)]
pub struct OpenAiCodexRouteContext {
    pub(crate) base_url: String,
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) client: Arc<crate::http::HttpClient>,
    pub(crate) ws_state: Arc<crate::transport::codex::WsTransportState>,
}

#[cfg(feature = "provider-openai-codex-responses")]
pub const OPENAI_CODEX_PROVIDER_ID: &str = "openai-codex";
