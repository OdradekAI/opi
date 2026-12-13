//! Lazy builtin Vertex source selection over the existing ADC owner.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use secrecy::{ExposeSecret, SecretString};

use super::adc::native::{
    AdcAuthSelection, AdcNativeOwner, AdcSourceHttpError, AdcSourceRequest, AdcSourceResponse,
    AdcSourceTransport, ReqwestAdcTransport, SystemAdcClock, is_metadata_url,
};
use super::{
    AuthContext, AuthEnv, AuthProvenance, AuthProvenanceSource, AuthResolver, AuthScheme,
    ChatAuthOptions, ResolvedAuth, ResolvedChatAuth,
};
use crate::credential::{BoxAuthFuture, CredentialStore};
use crate::model_info::ModelInfo;
use crate::models::{
    AuthCheck, AuthCheckKind, BuiltinAuthBindings, BuiltinAuthFactory, BuiltinAuthStatus,
};
use crate::provider::routes::VertexRouteContext;
use crate::provider::{ProviderError, ProviderErrorSummary};

/// Source and routing inputs for the builtin Vertex profile.
///
/// All fields are owned at registration. Environment reads, credential-store
/// access and ADC exchanges start only when an operation demands them.
#[derive(Clone, Default)]
pub struct BuiltinVertexConfig {
    /// Project override; otherwise GOOGLE_CLOUD_PROJECT then GCLOUD_PROJECT.
    pub project: Option<String>,
    /// Location override; otherwise GOOGLE_CLOUD_LOCATION.
    pub location: Option<String>,
    /// Custom model base for both Express and ADC. Include any version or
    /// project/location path required by the gateway. A missing version uses v1.
    pub base_url: Option<String>,
    /// Existing ADC owner with caller-selected source transport and clock.
    pub adc: Option<AdcNativeOwner>,
}

impl std::fmt::Debug for BuiltinVertexConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinVertexConfig")
            .field("project", &self.project)
            .field("location", &self.location)
            .field("base_url", &self.base_url)
            .field("has_adc_owner", &self.adc.is_some())
            .finish()
    }
}

struct LazyTransport {
    ambient: Arc<dyn AuthContext>,
    direct: OnceLock<ReqwestAdcTransport>,
    proxied: Mutex<Option<(url::Url, Arc<ReqwestAdcTransport>)>>,
}

impl LazyTransport {
    fn proxy_for(&self, target: &url::Url) -> Result<Option<url::Url>, AdcSourceHttpError> {
        let env = |name| {
            self.ambient
                .env(name)
                .map_err(|_| AdcSourceHttpError::Network)
        };
        let mut proxy = None;
        for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            if let Some(value) = env(name)?.filter(|value| !value.is_empty()) {
                proxy = Some(value);
                break;
            }
        }
        let Some(proxy) = proxy else {
            return Ok(None);
        };
        let bypass = |name| {
            self.ambient
                .env_raw(name)
                .map_err(|_| AdcSourceHttpError::Network)
        };
        let no_proxy = match bypass("NO_PROXY")? {
            Some(rules) => Some(rules),
            None => bypass("no_proxy")?,
        };
        if let Some(no_proxy) = no_proxy {
            let host = target.host_str().unwrap_or_default();
            let origin = target.origin().ascii_serialization();
            if no_proxy.split(',').map(str::trim).any(|rule| {
                let suffix = if rule.starts_with("*.") {
                    &rule[1..]
                } else {
                    rule
                };
                if suffix.starts_with('.') {
                    host.ends_with(suffix)
                } else {
                    rule == host || rule == origin || rule == target.as_str()
                }
            }) {
                return Ok(None);
            }
        }
        let proxy = url::Url::parse(&proxy).map_err(|_| AdcSourceHttpError::Network)?;
        if !matches!(proxy.scheme(), "http" | "https") || !proxy.has_host() {
            return Err(AdcSourceHttpError::Network);
        }
        Ok(Some(proxy))
    }
}

impl AdcSourceTransport for LazyTransport {
    fn send(
        &self,
        request: AdcSourceRequest,
    ) -> BoxAuthFuture<'_, Result<AdcSourceResponse, AdcSourceHttpError>> {
        Box::pin(async move {
            let target = url::Url::parse(&request.url).map_err(|_| AdcSourceHttpError::Network)?;
            if is_metadata_url(&target) {
                return self.send_metadata(request).await;
            }
            let Some(proxy) = self.proxy_for(&target)? else {
                return self
                    .direct
                    .get_or_init(ReqwestAdcTransport::new)
                    .send(request)
                    .await;
            };
            let transport = {
                let mut cached = self.proxied.lock().expect("ADC proxy lock");
                match cached.as_ref() {
                    Some((url, transport)) if *url == proxy => transport.clone(),
                    _ => {
                        let transport = Arc::new(ReqwestAdcTransport::with_proxy(proxy.clone())?);
                        *cached = Some((proxy, transport.clone()));
                        transport
                    }
                }
            };
            transport.send(request).await
        })
    }

    fn send_metadata(
        &self,
        request: AdcSourceRequest,
    ) -> BoxAuthFuture<'_, Result<AdcSourceResponse, AdcSourceHttpError>> {
        self.direct
            .get_or_init(ReqwestAdcTransport::new)
            .send_metadata(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adc_url_sources_keep_metadata_addresses_off_the_proxy() {
        for endpoint in [
            "http://169.254.169.254/metadata/identity/oauth2/token",
            "http://[fe80::1]/latest/api/token",
            "http://[fd00:ec2::254]/latest/api/token",
            "http://metadata.google.internal./computeMetadata/v1/",
        ] {
            assert!(is_metadata_url(&url::Url::parse(endpoint).unwrap()));
        }
        for endpoint in [
            "http://127.0.0.1/subject",
            "https://metadata.google.internal.example/subject",
        ] {
            assert!(!is_metadata_url(&url::Url::parse(endpoint).unwrap()));
        }
    }
}

#[derive(Clone)]
struct Resolver {
    context: Arc<dyn AuthContext>,
    store: Option<Arc<dyn CredentialStore>>,
    config: BuiltinVertexConfig,
    adc: AdcNativeOwner,
}

fn config_error(message: impl Into<String>) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::from_untrusted(message.into()))
}

struct Selection {
    context: Arc<dyn AuthContext>,
    env: BTreeMap<String, SecretString>,
    api_key: Option<(SecretString, AuthProvenanceSource)>,
}

impl Resolver {
    async fn selection(&self, options: ChatAuthOptions<'_>) -> Result<Selection, ProviderError> {
        let super::builtin::CloudApiKeyInput { key, env } =
            super::builtin::cloud_api_key_input(self.store.as_ref(), "google-vertex", options)
                .await?;
        let context = super::builtin::scoped_context(self.context.clone(), &env);
        let candidate = match key {
            Some(key) => Some(key),
            None => {
                const NAME: &str = "GOOGLE_CLOUD_API_KEY";
                // A stored credential's environment is ADC configuration.
                // Express uses its key field or the caller/host key.
                let key = match options.env.get(NAME) {
                    Some(key) => Some(key.clone()),
                    None => self
                        .context
                        .env(NAME)
                        .map_err(|error| config_error(error.to_string()))?
                        .map(SecretString::from),
                };
                key.map(|key| (key, AuthProvenanceSource::Environment { name: NAME.into() }))
            }
        };
        // These are the pinned provider's ADC markers, not usable API keys.
        let api_key = candidate.filter(|(key, _)| {
            let key = key.expose_secret().trim();
            let marker = key
                .strip_prefix('<')
                .and_then(|key| key.strip_suffix('>'))
                .is_some_and(|key| !key.is_empty() && !key.contains('>'));
            !key.is_empty() && key != "gcp-vertex-credentials" && !marker
        });
        Ok(Selection {
            context,
            env,
            api_key,
        })
    }

    fn project_location(
        &self,
        context: &dyn AuthContext,
    ) -> Result<Option<(String, String)>, ProviderError> {
        let env = |name| {
            context
                .env(name)
                .map_err(|error| config_error(error.to_string()))
        };
        let project = match self.config.project.clone() {
            Some(project) => Some(project),
            None => match env("GOOGLE_CLOUD_PROJECT")? {
                Some(project) => Some(project),
                None => env("GCLOUD_PROJECT")?,
            },
        };
        let location = match self.config.location.clone() {
            Some(location) => Some(location),
            None => env("GOOGLE_CLOUD_LOCATION")?,
        };
        Ok(project.zip(location).filter(|(project, location)| {
            !project.trim().is_empty() && !location.trim().is_empty()
        }))
    }

    fn endpoint(
        &self,
        model: Option<&ModelInfo>,
        project_location: Option<(&str, &str)>,
    ) -> Result<String, ProviderError> {
        let model_id = model.map_or("", |model| model.id.as_str());
        if let Some(endpoint) = model
            .and_then(|model| model.base_url.as_deref())
            .and_then(|base| VertexRouteContext::custom_model_endpoint(base, model_id))
            .or_else(|| {
                self.config
                    .base_url
                    .as_deref()
                    .and_then(|base| VertexRouteContext::custom_model_endpoint(base, model_id))
            })
        {
            return Ok(endpoint);
        }
        // An ambient endpoint prefix still uses the configured ADC scope for
        // short model IDs.
        let base = self
            .context
            .env("GOOGLE_VERTEX_BASE_URL")
            .map_err(|error| config_error(error.to_string()))?;
        Ok(VertexRouteContext::resolve_model_endpoint(
            base.as_deref()
                .map(str::trim)
                .filter(|base| !base.is_empty()),
            project_location,
            model_id,
        ))
    }

    async fn status(&self) -> Result<Option<BuiltinAuthStatus>, ProviderError> {
        let selection = self.selection(Default::default()).await?;
        let source = if selection.api_key.is_some() {
            "Vertex API key"
        } else if self.project_location(selection.context.as_ref())?.is_some()
            && self
                .adc
                .clone()
                .with_ambient(selection.context)
                .check_configured()
                .map_err(|error| config_error(error.safe_summary()))?
        {
            "Application Default Credentials"
        } else {
            return Ok(None);
        };
        Ok(Some(BuiltinAuthStatus {
            check: AuthCheck {
                source: Some(source.into()),
                kind: AuthCheckKind::ApiKey,
            },
            available_model_ids: None,
            available_classifier_model_ids: None,
            responses_only: false,
            classifiers_allowed: false,
        }))
    }

    async fn resolve_with_options(
        &self,
        model: Option<&ModelInfo>,
        options: ChatAuthOptions<'_>,
    ) -> Result<ResolvedAuth, ProviderError> {
        let selection = self.selection(options).await?;
        if let Some((secret, source)) = selection.api_key {
            return Ok(ResolvedAuth {
                env: selection.env,
                scheme: AuthScheme::ApiKey,
                secret: SecretString::from(secret.expose_secret().trim()),
                base_url: Some(self.endpoint(model, None)?),
                account_id: None,
                provenance: AuthProvenance {
                    source,
                    ..Default::default()
                },
            });
        }
        let (project, location) = self
            .project_location(selection.context.as_ref())?
            .ok_or_else(|| ProviderError::CredentialNeeded {
                provider_id: "google-vertex".into(),
            })?;
        let endpoint = self.endpoint(model, Some((&project, &location)))?;
        let mut auth = self
            .adc
            .clone()
            .with_ambient(selection.context)
            .resolve()
            .await?;
        auth.env = selection.env;
        auth.base_url = Some(endpoint);
        Ok(auth)
    }
}

impl AuthResolver for Resolver {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(self.resolve_with_options(None, Default::default()))
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        env: &'a AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        self.resolve_chat_lookup(
            model,
            ChatAuthOptions {
                env,
                ..Default::default()
            },
        )
    }

    fn resolve_chat_lookup<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        options: ChatAuthOptions<'a>,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let auth = self.resolve_with_options(model, options).await?;
            Ok(ResolvedChatAuth::new(auth, Vec::new()))
        })
    }
}

pub(crate) fn factory(
    context: Arc<dyn AuthContext>,
    config: BuiltinVertexConfig,
) -> BuiltinAuthFactory {
    Arc::new(move |store, _flow| {
        let mut adc = config
            .adc
            .clone()
            .unwrap_or_else(|| {
                AdcNativeOwner::new(
                    AdcAuthSelection::Auto,
                    Arc::new(LazyTransport {
                        ambient: context.clone(),
                        direct: OnceLock::new(),
                        proxied: Mutex::new(None),
                    }),
                    Arc::new(SystemAdcClock),
                )
                .without_access_reuse()
            })
            .with_ambient(context.clone());
        if let Some(queue) = store.as_ref().and_then(|store| store.mutation_queue()) {
            adc = adc.with_mutation_queue(queue);
        }
        let resolver = Arc::new(Resolver {
            context: context.clone(),
            store,
            config: config.clone(),
            adc,
        });
        let check = resolver.clone();
        BuiltinAuthBindings {
            chat: resolver.clone(),
            classifier: resolver,
            catalog: None,
            check: Arc::new(move || {
                let check = check.clone();
                Box::pin(async move { check.status().await })
            }),
        }
    })
}
