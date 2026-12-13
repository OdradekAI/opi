//! Per-call authentication resolution contract and fixed-value adapter.

use std::collections::BTreeMap;
use std::time::Duration;

use super::credential::BoxAuthFuture;
use super::{AuthProvenance, AuthProvenanceSource, AuthScheme, ResolvedAuth};
use crate::callbacks::NullableHeaderList;
use crate::errors::{ProviderError, ProviderErrorSummary};
use crate::model_info::ModelInfo;
use secrecy::SecretString;

/// Host-supplied environment values scoped to one authentication lookup.
/// A resolver can use these without changing the process environment.
pub type AuthEnv = BTreeMap<String, SecretString>;

/// Per-query input for [`crate::Models::get_chat_auth_with_options`].
#[derive(Clone, Copy)]
pub struct ChatAuthOptions<'a> {
    /// Values scoped to this lookup.
    pub env: &'a AuthEnv,
    /// Candidate key for a provider that accepts API-key input.
    pub api_key: Option<&'a SecretString>,
    /// Required remaining validity of a store-owned OAuth token, with a
    /// floor of five minutes and any flow-specific refresh margin. This bound
    /// is checked after any refresh ACK.
    pub min_oauth_validity: Option<Duration>,
}

impl Default for ChatAuthOptions<'_> {
    fn default() -> Self {
        static EMPTY: AuthEnv = AuthEnv::new();
        Self {
            env: &EMPTY,
            api_key: None,
            min_oauth_validity: None,
        }
    }
}

impl std::fmt::Debug for ChatAuthOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatAuthOptions")
            .field("environment_entries", &self.env.len())
            .field("has_api_key", &self.api_key.is_some())
            .field("min_oauth_validity", &self.min_oauth_validity)
            .finish()
    }
}

/// Object-safe per-logical-call auth resolver.
///
/// [`crate::Models::prepare_call`] invokes the selected route's
/// resolver once and freezes the resulting [`ResolvedAuth`] for that prepared
/// logical call. Each permitted sequential retry receives the same prepared
/// auth through [`crate::Provider::stream_prepared`] without invoking the
/// resolver again. The resolver may read the keychain, perform a locked
/// refresh, or return a baked key; providers remain unaware of the source
/// mechanism.
pub trait AuthResolver: Send + Sync {
    /// Check this source's configuration without resolving or refreshing it.
    ///
    /// Sources may inspect configuration, store metadata or file existence;
    /// this must not exchange tokens or parse credential-file contents. `None`
    /// keeps an opaque resolver's registered source-classification check.
    fn check_configuration(&self) -> Option<BoxAuthFuture<'_, Result<bool, ProviderError>>> {
        None
    }

    /// Resolve auth for one prepared logical call. Returning
    /// [`ProviderError::CredentialNeeded`] signals that no credential is
    /// available and the caller must obtain one (interactive login or a typed
    /// non-interactive diagnostic).
    fn resolve<'a>(&'a self) -> BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>>;

    /// Resolve for the selected model's base URL when the source needs to
    /// select a route before the model request. Most sources are independent
    /// of the model endpoint and use [`Self::resolve`] unchanged.
    fn resolve_for_endpoint<'a>(
        &'a self,
        _model_base_url: Option<&'a str>,
    ) -> BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        self.resolve()
    }

    /// Resolve authentication with a selected model and call-scoped environment.
    ///
    /// A model-scoped call uses [`Self::resolve_for_endpoint`] by default.
    /// A provider-only lookup uses [`Self::resolve`]. Override this method
    /// to consume the selected model or return editable request headers.
    fn resolve_scoped_chat<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        _env: &'a AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let auth = match model {
                Some(model) => self.resolve_for_endpoint(model.base_url.as_deref()).await?,
                None => self.resolve().await?,
            };
            Ok(ResolvedChatAuth::new(auth, Vec::new()))
        })
    }

    /// Resolve a chat auth query or a Models call that supplies a candidate key.
    ///
    /// The default uses the ordinary scoped resolver without injecting a key
    /// into a route whose credential method is opaque. Custom OAuth sources
    /// can implement this method to support the minimum validity check.
    fn resolve_chat_lookup<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        options: ChatAuthOptions<'a>,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let resolved = self.resolve_scoped_chat(model, options.env).await?;
            if options.min_oauth_validity.is_some()
                && matches!(
                    resolved.auth.provenance.source,
                    AuthProvenanceSource::OAuth { .. }
                )
            {
                return Err(ProviderError::AuthFailed(
                    ProviderErrorSummary::attested_static(
                        "OAuth resolver cannot attest token validity",
                    ),
                ));
            }
            Ok(resolved)
        })
    }
}

/// Authentication and editable per-call header options for a supported chat
/// wire. Model and call options can override the resolved options. Credential
/// attachment and endpoint selection retain their wire-specific rules.
pub struct ResolvedChatAuth {
    pub(crate) auth: ResolvedAuth,
    pub(crate) headers: NullableHeaderList,
    pub(crate) configured_model_headers: NullableHeaderList,
}

impl ResolvedChatAuth {
    /// Supply non-credential header options. `None` removes a lower-priority
    /// header and `Some("")` sends an empty value. Callbacks can inspect and
    /// edit these options, which follow normal HTTP redirect policy. Keep
    /// secrets in `auth`. The adapter rejects protected names before handing
    /// options to the header transform.
    pub fn new(auth: ResolvedAuth, headers: Vec<(String, Option<String>)>) -> Self {
        Self {
            auth,
            headers,
            configured_model_headers: Vec::new(),
        }
    }

    /// Add resolved host configuration for the selected model. These options
    /// override headers in its catalog record. Per-call header options and
    /// transforms still run afterwards. Only use this for model lookups.
    pub fn with_configured_model_headers(mut self, headers: Vec<(String, Option<String>)>) -> Self {
        self.configured_model_headers = headers;
        self
    }

    /// The selected credential and its source metadata.
    pub fn auth(&self) -> &ResolvedAuth {
        &self.auth
    }

    /// The editable header options returned by a collection auth lookup.
    pub fn headers(&self) -> &[(String, Option<String>)] {
        &self.headers
    }

    /// Take the selected credential and resolved header options from a lookup.
    pub fn into_parts(self) -> (ResolvedAuth, Vec<(String, Option<String>)>) {
        (self.auth, self.headers)
    }
}

impl std::fmt::Debug for ResolvedChatAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedChatAuth")
            .field("header_count", &self.headers.len())
            .field(
                "configured_model_header_count",
                &self.configured_model_headers.len(),
            )
            .finish_non_exhaustive()
    }
}

/// No-IO auth resolver wrapping a fixed secret.
///
/// Existing direct `opi-ai` constructors wrap their fixed key in this resolver
/// so library users retain a small construction path without moving env or
/// keychain access into `opi-ai`.
#[derive(Clone)]
pub struct StaticAuthResolver {
    scheme: AuthScheme,
    secret: SecretString,
}

impl StaticAuthResolver {
    /// Build a resolver that always returns `scheme` + `secret`.
    pub fn new(scheme: AuthScheme, secret: SecretString) -> Self {
        Self { scheme, secret }
    }
}

impl AuthResolver for StaticAuthResolver {
    fn resolve<'a>(&'a self) -> BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        let scheme = self.scheme.clone();
        let secret = self.secret.clone();
        Box::pin(async move {
            Ok(ResolvedAuth {
                env: Default::default(),
                scheme,
                secret,
                base_url: None,
                account_id: None,
                provenance: AuthProvenance::default(),
            })
        })
    }
}
