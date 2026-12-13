//! Lazy source selection for builtin profiles. Construction never reads sources.
//!
//! The resolver/factory half is consumed by the bundled provider collection;
//! protocol-only callers still use the source-owned URL helper below. Keep
//! the unused collection half lint-clean when that collection is omitted.

#![cfg_attr(feature = "provider-protocol-common", allow(dead_code))]

use std::collections::BTreeMap;
use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};

use super::store_oauth::{OAuthResolution, StoreOAuthResolver, as_oauth};
use super::{
    AuthContext, AuthProvenance, AuthProvenanceSource, AuthResolver, AuthScheme, ChatAuthOptions,
    OAuthCredential, OAuthProvider, ResolvedAuth, ResolvedChatAuth,
};
use crate::credential::{BoxAuthFuture, Credential, CredentialStore, CredentialStoreError};
use crate::model_info::ModelInfo;
use crate::models::{
    AuthCheck, AuthCheckKind, BuiltinAuthBindings, BuiltinAuthFactory, BuiltinAuthStatus,
};
use crate::provider::{ProviderError, ProviderErrorSummary};
use crate::providers::BuiltinProviderProfile;

fn config(message: impl Into<String>) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::from_untrusted(message.into()))
}

async fn stored(
    store: Option<&Arc<dyn CredentialStore>>,
    id: &str,
    allow_unavailable: bool,
) -> Result<Option<Credential>, ProviderError> {
    match store {
        Some(store) => match store.read(id).await {
            Err(CredentialStoreError::BackendUnavailable { .. }) if allow_unavailable => Ok(None),
            result => result.map_err(|error| config(error.to_string())),
        },
        None => Ok(None),
    }
}

pub(crate) struct CloudApiKeyInput {
    pub key: Option<(SecretString, AuthProvenanceSource)>,
    pub env: super::AuthEnv,
}

/// Select the key input before reading the credential store, and overlay
/// call-scoped values on stored scope. Each provider interprets empty keys.
pub(crate) async fn cloud_api_key_input(
    store: Option<&Arc<dyn CredentialStore>>,
    id: &str,
    options: ChatAuthOptions<'_>,
) -> Result<CloudApiKeyInput, ProviderError> {
    if let Some(key) = options.api_key {
        return Ok(CloudApiKeyInput {
            key: Some((key.clone(), AuthProvenanceSource::Explicit)),
            env: options.env.clone(),
        });
    }
    let (key, mut env) = match stored(store, id, false).await? {
        Some(Credential::ApiKey(credential)) => (
            credential.key().cloned().map(|key| {
                (
                    key,
                    AuthProvenanceSource::CredentialStore { kind: id.into() },
                )
            }),
            credential.env().clone(),
        ),
        Some(Credential::OAuthToken { .. }) => {
            return Err(config(format!("{id} requires an API key credential")));
        }
        None => (None, BTreeMap::new()),
    };
    env.extend(options.env.clone());
    Ok(CloudApiKeyInput { key, env })
}

/// Capture credential-scoped configuration without reading ambient sources.
pub(crate) fn scoped_context(
    base: Arc<dyn AuthContext>,
    env: &BTreeMap<String, SecretString>,
) -> Arc<dyn AuthContext> {
    Arc::new(ScopedContext {
        base,
        env: env.clone(),
    })
}

struct ScopedContext {
    base: Arc<dyn AuthContext>,
    env: BTreeMap<String, SecretString>,
}
impl AuthContext for ScopedContext {
    fn home_dir(&self) -> Result<Option<std::path::PathBuf>, super::AuthContextError> {
        self.base.home_dir()
    }

    fn env(&self, name: &str) -> Result<Option<String>, super::AuthContextError> {
        match self.env.get(name) {
            Some(value) => Ok(Some(value.expose_secret().to_owned())),
            None => self.base.env(name),
        }
    }

    fn env_raw(&self, name: &str) -> Result<Option<String>, super::AuthContextError> {
        match self.env.get(name) {
            Some(value) => Ok(Some(value.expose_secret().to_owned())),
            None => self.base.env_raw(name),
        }
    }

    fn file_exists(&self, path: &str) -> Result<bool, super::AuthContextError> {
        self.base.file_exists(path)
    }
    fn process_snapshot(&self) -> Result<super::AuthProcessSnapshot, super::AuthContextError> {
        let mut snapshot = self.base.process_snapshot()?;
        snapshot.env.extend(
            self.env
                .iter()
                .map(|(name, value)| (name.clone(), value.expose_secret().to_owned())),
        );
        Ok(snapshot)
    }
}

#[derive(Clone)]
struct BuiltinResolver {
    profile: BuiltinProviderProfile,
    context: Arc<dyn AuthContext>,
    store: Option<Arc<dyn CredentialStore>>,
    flow: Option<Arc<dyn OAuthProvider>>,
    operation: BuiltinAuthOperation,
    key_env_override: Option<String>,
    allow_unavailable_store: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BuiltinAuthOperation {
    Chat,
    Classifier,
    Catalog,
}

enum Selection {
    Key(Box<ResolvedAuth>),
    OAuth(Box<OAuthCredential>),
}

impl BuiltinResolver {
    fn has_key_method(&self) -> bool {
        self.profile.api_key_env.is_some()
            || matches!(self.profile.id, "anthropic" | "cloudflare-ai-gateway")
    }

    fn key(
        &self,
        secret: SecretString,
        scheme: AuthScheme,
        source: AuthProvenanceSource,
        mut env: BTreeMap<String, SecretString>,
    ) -> Result<ResolvedAuth, ProviderError> {
        if secret.expose_secret().is_empty() {
            return Err(ProviderError::CredentialNeeded {
                provider_id: self.profile.id.into(),
            });
        }
        let ctx = scoped_context(self.context.clone(), &env);
        let field = |name: &str| ctx.env(name).map_err(|error| config(error.to_string()));
        let base_url = match self.profile.id {
            "cloudflare-workers-ai" | "cloudflare-ai-gateway" => {
                let account = field("CLOUDFLARE_ACCOUNT_ID")?
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| ProviderError::CredentialNeeded {
                        provider_id: self.profile.id.into(),
                    })?;
                let url = if self.profile.id == "cloudflare-ai-gateway" {
                    let gateway = field("CLOUDFLARE_GATEWAY_ID")?
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| ProviderError::CredentialNeeded {
                            provider_id: self.profile.id.into(),
                        })?;
                    let url = format!("https://gateway.ai.cloudflare.com/v1/{account}/{gateway}");
                    env.insert("CLOUDFLARE_GATEWAY_ID".into(), gateway.into());
                    url
                } else {
                    format!("https://api.cloudflare.com/client/v4/accounts/{account}")
                };
                env.insert("CLOUDFLARE_ACCOUNT_ID".into(), account.into());
                Some(url)
            }
            _ => None,
        };
        Ok(ResolvedAuth {
            env,
            scheme,
            secret,
            base_url,
            account_id: None,
            provenance: AuthProvenance {
                source,
                fallback: super::AuthFallback::NotAttempted,
            },
        })
    }

    async fn select(
        &self,
        options: ChatAuthOptions<'_>,
        lookup: bool,
    ) -> Result<Option<Selection>, ProviderError> {
        let explicit = options.api_key.filter(|_| self.has_key_method());
        let credential = if explicit.is_some() {
            None
        } else {
            stored(
                self.store.as_ref(),
                self.profile.id,
                self.allow_unavailable_store,
            )
            .await?
        };
        let (key, mut scoped) = match credential {
            Some(credential @ Credential::OAuthToken { .. }) => {
                if self.flow.is_none()
                    || (self.operation == BuiltinAuthOperation::Classifier
                        && self.profile.hides_classifiers_on_oauth)
                {
                    if lookup {
                        return Ok(None);
                    }
                    return Err(config(format!(
                        "{} does not accept OAuth for this operation",
                        self.profile.id
                    )));
                }
                return Ok(Some(Selection::OAuth(Box::new(
                    as_oauth(&credential).expect("OAuth envelope"),
                ))));
            }
            Some(Credential::ApiKey(credential)) => {
                if lookup && !self.has_key_method() {
                    return Ok(None);
                }
                if self.profile.id == "openai-codex" {
                    return Err(config("openai-codex requires OAuth credentials"));
                }
                let key = credential.key().cloned().map(|key| {
                    (
                        key,
                        AuthProvenanceSource::CredentialStore {
                            kind: self.profile.id.into(),
                        },
                    )
                });
                (key, credential.env().clone())
            }
            None => (None, BTreeMap::new()),
        };
        scoped.extend(
            options
                .env
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        let explicit = explicit
            .filter(|key| {
                matches!(
                    self.profile.id,
                    "cloudflare-workers-ai" | "cloudflare-ai-gateway"
                ) || !key.expose_secret().is_empty()
            })
            .map(|key| (key.clone(), AuthProvenanceSource::Explicit));
        if let Some((secret, source)) = explicit.or(key) {
            return self
                .key(secret, self.profile.auth_scheme.clone(), source, scoped)
                .map(|auth| Some(Selection::Key(Box::new(auth))));
        }
        let mut candidates: Vec<(&str, AuthScheme)> = match self.profile.id {
            "anthropic" => vec![
                ("ANTHROPIC_AUTH_TOKEN", AuthScheme::Bearer),
                ("ANTHROPIC_OAUTH_TOKEN", AuthScheme::ApiKey),
                ("ANTHROPIC_API_KEY", AuthScheme::ApiKey),
            ],
            "cloudflare-ai-gateway" => vec![("CLOUDFLARE_API_KEY", AuthScheme::ApiKey)],
            _ => self
                .key_env_override
                .as_deref()
                .or(self.profile.api_key_env)
                .map(|name| vec![(name, self.profile.auth_scheme.clone())])
                .unwrap_or_default(),
        };
        let qwen_legacy_key = match self.profile.id {
            "qwen-token-plan" | "qwen-token-plan-individual" => Some("QWEN_TOKEN_PLAN_API_KEY"),
            "qwen-token-plan-cn" | "qwen-token-plan-individual-cn" => {
                Some("QWEN_TOKEN_PLAN_CN_API_KEY")
            }
            _ => None,
        };
        if let Some(name) = qwen_legacy_key {
            candidates.push((name, AuthScheme::Bearer));
        }
        let ctx = scoped_context(self.context.clone(), &scoped);
        for (name, scheme) in candidates {
            if let Some(secret) = ctx
                .env(name)
                .map_err(|error| config(error.to_string()))?
                .filter(|value| !value.is_empty())
            {
                return self
                    .key(
                        secret.into(),
                        scheme,
                        AuthProvenanceSource::Environment { name: name.into() },
                        scoped,
                    )
                    .map(|auth| Some(Selection::Key(Box::new(auth))));
            }
        }
        if self.profile.id == "anthropic" {
            let mut env = scoped;
            for name in [
                "ANTHROPIC_FEDERATION_RULE_ID",
                "ANTHROPIC_ORGANIZATION_ID",
                "ANTHROPIC_IDENTITY_TOKEN_FILE",
            ] {
                let Some(value) = ctx
                    .env(name)
                    .map_err(|error| config(error.to_string()))?
                    .filter(|value| !value.is_empty())
                else {
                    return Ok(None);
                };
                env.insert(name.into(), value.into());
            }
            for name in ["ANTHROPIC_SERVICE_ACCOUNT_ID", "ANTHROPIC_WORKSPACE_ID"] {
                if let Some(value) = ctx
                    .env(name)
                    .map_err(|error| config(error.to_string()))?
                    .filter(|value| !value.is_empty())
                {
                    env.insert(name.into(), value.into());
                }
            }
            return Ok(Some(Selection::Key(Box::new(ResolvedAuth {
                scheme: AuthScheme::AnthropicFederation,
                secret: "".into(),
                base_url: None,
                account_id: None,
                env,
                provenance: AuthProvenance {
                    source: AuthProvenanceSource::Environment {
                        name: "ANTHROPIC_IDENTITY_TOKEN_FILE".into(),
                    },
                    fallback: super::AuthFallback::NotAttempted,
                },
            }))));
        }
        Ok(None)
    }

    async fn status(&self) -> Result<Option<BuiltinAuthStatus>, ProviderError> {
        let selection = match self.select(ChatAuthOptions::default(), false).await {
            Ok(selection) => selection,
            Err(ProviderError::CredentialNeeded { .. }) => None,
            Err(error) => return Err(error),
        };
        let Some(selection) = selection else {
            return Ok(None);
        };
        let (source, kind, available_model_ids, available_classifier_model_ids) = match selection {
            Selection::Key(auth) => {
                let source = if auth.scheme == AuthScheme::AnthropicFederation {
                    "workload identity federation".to_owned()
                } else {
                    match auth.provenance.source {
                        AuthProvenanceSource::Environment { name } => name,
                        _ => "credential store".into(),
                    }
                };
                (source, AuthCheckKind::ApiKey, None, None)
            }
            Selection::OAuth(credential) => (
                "OAuth".into(),
                AuthCheckKind::OAuth,
                credential.available_model_ids,
                if self.profile.id == "github-copilot" {
                    credential.available_classifier_model_ids
                } else {
                    None
                },
            ),
        };
        let oauth = kind == AuthCheckKind::OAuth;
        Ok(Some(BuiltinAuthStatus {
            check: AuthCheck {
                source: Some(source),
                kind,
            },
            available_model_ids,
            available_classifier_model_ids,
            responses_only: oauth && self.profile.id == "openai",
            classifiers_allowed: !(oauth && self.profile.hides_classifiers_on_oauth),
        }))
    }

    async fn resolve_selected(
        &self,
        options: ChatAuthOptions<'_>,
        lookup: bool,
    ) -> Result<ResolvedAuth, ProviderError> {
        match self.select(options, lookup).await? {
            Some(Selection::Key(auth)) => Ok(*auth),
            Some(Selection::OAuth(credential)) => {
                let resolver = StoreOAuthResolver::new(
                    self.store.clone().expect("selected stored OAuth"),
                    self.profile.id,
                    self.flow.clone().expect("selected OAuth flow"),
                );
                match (self.operation, lookup) {
                    (BuiltinAuthOperation::Catalog, _) => {
                        resolver
                            .resolve_observed(&credential, OAuthResolution::Catalog)
                            .await
                    }
                    (_, true) => {
                        resolver
                            .resolve_observed(
                                &credential,
                                OAuthResolution::Lookup(options.min_oauth_validity),
                            )
                            .await
                    }
                    (_, false) => resolver.resolve().await,
                }
            }
            None => Err(ProviderError::CredentialNeeded {
                provider_id: self.profile.id.into(),
            }),
        }
    }
}

impl AuthResolver for BuiltinResolver {
    fn check_configuration(&self) -> Option<BoxAuthFuture<'_, Result<bool, ProviderError>>> {
        (self.operation == BuiltinAuthOperation::Classifier).then(|| {
            Box::pin(async move {
                match self.select(ChatAuthOptions::default(), true).await {
                    Ok(source) => Ok(source.is_some()),
                    Err(ProviderError::CredentialNeeded { .. }) => Ok(false),
                    Err(error) => Err(error),
                }
            }) as BoxAuthFuture<'_, _>
        })
    }

    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(self.resolve_selected(ChatAuthOptions::default(), false))
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        _model: Option<&'a crate::ModelInfo>,
        env: &'a super::AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let auth = self
                .resolve_selected(
                    ChatAuthOptions {
                        env,
                        ..Default::default()
                    },
                    false,
                )
                .await?;
            Ok(ResolvedChatAuth::new(auth, Vec::new()))
        })
    }

    fn resolve_chat_lookup<'a>(
        &'a self,
        _model: Option<&'a ModelInfo>,
        options: ChatAuthOptions<'a>,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let auth = self.resolve_selected(options, true).await?;
            Ok(ResolvedChatAuth::new(auth, Vec::new()))
        })
    }
}

pub(crate) fn factory(
    profile: &BuiltinProviderProfile,
    context: Arc<dyn AuthContext>,
    flow: Option<Arc<dyn OAuthProvider>>,
) -> BuiltinAuthFactory {
    let profile = profile.clone();
    Arc::new(move |store, flow_override| {
        let chat = Arc::new(BuiltinResolver {
            profile: profile.clone(),
            context: context.clone(),
            store,
            flow: flow_override.or_else(|| flow.clone()),
            operation: BuiltinAuthOperation::Chat,
            key_env_override: None,
            allow_unavailable_store: false,
        });
        let checker = chat.clone();
        let mut classifier = (*chat).clone();
        classifier.operation = BuiltinAuthOperation::Classifier;
        let catalog = (profile.id == "radius").then(|| {
            let mut resolver = (*chat).clone();
            resolver.operation = BuiltinAuthOperation::Catalog;
            Arc::new(resolver) as Arc<dyn AuthResolver>
        });
        BuiltinAuthBindings {
            chat,
            classifier: Arc::new(classifier),
            catalog,
            check: Arc::new(move || {
                let checker = checker.clone();
                Box::pin(async move { checker.status().await })
            }),
        }
    })
}

pub(crate) fn host_classifier(
    profile: &BuiltinProviderProfile,
    context: Arc<dyn AuthContext>,
    store: Arc<dyn CredentialStore>,
    flow: Option<Arc<dyn OAuthProvider>>,
    key_env_override: Option<&str>,
) -> Arc<dyn AuthResolver> {
    Arc::new(BuiltinResolver {
        profile: profile.clone(),
        context,
        store: Some(store),
        flow,
        operation: BuiltinAuthOperation::Classifier,
        key_env_override: key_env_override.map(str::to_owned),
        allow_unavailable_store: true,
    })
}

/// Materialize Cloudflare scope placeholders in the selected model's API base.
/// Copilot owns its selected account's endpoint.
pub(crate) fn effective_base_url(provider: &str, selected: &str, auth: &ResolvedAuth) -> String {
    let template = match provider {
        "cloudflare-workers-ai" => {
            "https://api.cloudflare.com/client/v4/accounts/{CLOUDFLARE_ACCOUNT_ID}"
        }
        "cloudflare-ai-gateway" => {
            "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}"
        }
        "github-copilot" => return auth.base_url.as_deref().unwrap_or(selected).into(),
        _ => return selected.into(),
    };
    let mut base = match (selected.strip_prefix(template), auth.base_url.as_deref()) {
        (Some(suffix), Some(resolved)) => format!("{}{suffix}", resolved.trim_end_matches('/')),
        _ => selected.to_owned(),
    };
    for (name, placeholder) in [
        ("CLOUDFLARE_ACCOUNT_ID", "{CLOUDFLARE_ACCOUNT_ID}"),
        ("CLOUDFLARE_GATEWAY_ID", "{CLOUDFLARE_GATEWAY_ID}"),
    ] {
        if let Some(value) = auth.env.get(name)
            && base.contains(placeholder)
        {
            base = base.replace(placeholder, value.expose_secret());
        }
    }
    base
}
