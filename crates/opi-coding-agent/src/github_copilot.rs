//! Product authentication, catalog projection and client identity for GitHub Copilot.

use std::sync::Arc;

use opi_ai::catalog::{Catalog, CatalogModel, CatalogOperation};
use opi_ai::provider::ProviderError;
use opi_ai::{
    AuthResolver, BoxAuthFuture, Credential, CredentialStoreError, ModelInfo, OAuthProvider,
    ResolvedAuth,
};

use crate::credential_store::{
    AuthSource, CredentialResolver, KeychainCredentialStore, store_err_to_provider,
};

pub const GITHUB_COPILOT_DEFAULT_BASE_URL: &str = "https://api.individual.githubcopilot.com";
pub(crate) const PROVIDER_ID: &str = "github-copilot";
pub(crate) const TOKEN_ENV: &str = "COPILOT_GITHUB_TOKEN";

pub(crate) struct CopilotAuth {
    pub(crate) resolver: CredentialResolver,
    pub(crate) oauth: Arc<dyn OAuthProvider>,
}

impl AuthResolver for CopilotAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async move {
            let unavailable = match self.resolver.stored_kind(PROVIDER_ID).await {
                Ok(Some(_)) => {
                    return self
                        .resolver
                        .resolve_oauth(PROVIDER_ID, self.oauth.clone())
                        .await;
                }
                Ok(None) => None,
                Err(error @ CredentialStoreError::BackendUnavailable { .. }) => Some(error),
                Err(error) => return Err(store_err_to_provider(error)),
            };
            let environment = AuthSource::EnvOAuthToken {
                provider_id: PROVIDER_ID.into(),
                env_var: TOKEN_ENV.into(),
                env_lookup: self.resolver.env_lookup(),
            };
            match (environment.resolve().await, unavailable) {
                (Err(_), Some(error)) => Err(store_err_to_provider(error)),
                (result, _) => result,
            }
        })
    }
}

/// The offline discovery policy for one model type and the current account or env bearer.
/// An environment bearer or an older account without a picker list exposes
/// the full catalog. An explicitly empty account list grants no picker entries.
pub(crate) enum ModelAvailability {
    Unavailable,
    All,
    Listed(Vec<String>),
}

impl ModelAvailability {
    pub(crate) async fn read(
        store: &KeychainCredentialStore,
    ) -> Result<Self, CredentialStoreError> {
        Self::read_for(store, false).await
    }

    pub(crate) async fn read_classifiers(
        store: &KeychainCredentialStore,
    ) -> Result<Self, CredentialStoreError> {
        Self::read_for(store, true).await
    }

    async fn read_for(
        store: &KeychainCredentialStore,
        classifier: bool,
    ) -> Result<Self, CredentialStoreError> {
        match store.read_copilot_account().await? {
            Some(Credential::OAuthToken {
                available_model_ids,
                available_classifier_model_ids,
                ..
            }) => {
                let ids = if classifier {
                    available_classifier_model_ids.map(Arc::unwrap_or_clone)
                } else {
                    available_model_ids
                };
                Ok(ids.map_or(Self::All, Self::Listed))
            }
            None if std::env::var(TOKEN_ENV).is_ok_and(|value| !value.trim().is_empty()) => {
                Ok(Self::All)
            }
            _ => Ok(Self::Unavailable),
        }
    }

    pub(crate) fn allows(&self, id: &str) -> bool {
        match self {
            Self::Unavailable => false,
            Self::All => true,
            Self::Listed(ids) => ids.iter().any(|allowed| allowed == id),
        }
    }
}

/// Prefer Pi's saved model on the full catalog. Otherwise select Pi's built-in
/// default if available, or the first allowed catalog entry.
pub(crate) fn inherited_startup_model(
    saved: Option<&str>,
    available: &ModelAvailability,
    models: &[ModelInfo],
) -> Option<String> {
    if matches!(available, ModelAvailability::Unavailable) {
        return None;
    }
    let model = saved
        .and_then(|saved| models.iter().find(|model| model.id == saved))
        .or_else(|| {
            models
                .iter()
                .find(|model| model.id == "gpt-6.1-sol" && available.allows(&model.id))
        })
        .or_else(|| models.iter().find(|model| available.allows(&model.id)))?;
    Some(format!("{PROVIDER_ID}:{}", model.id))
}

/// Headers pinned by the reviewed GitHub Copilot Chat profile.
pub fn github_copilot_static_headers() -> Vec<(String, String)> {
    [
        ("User-Agent", "GitHubCopilotChat/0.35.0"),
        ("Editor-Version", "vscode/1.107.0"),
        ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
        ("Copilot-Integration-Id", "vscode-chat"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect()
}

/// GitHub Copilot chat models from the embedded opi catalog.
///
/// The static listing, runtime factory and OAuth login policy use these
/// records before applying any account-specific selection.
pub fn github_copilot_catalog() -> Vec<ModelInfo> {
    Catalog::builtin()
        .expect("validated embedded model catalog")
        .models(PROVIDER_ID, CatalogOperation::Chat)
        .expect("GitHub Copilot exists in the embedded catalog")
        .map(CatalogModel::to_chat_model_info)
        .collect::<Result<_, _>>()
        .expect("validated GitHub Copilot chat records")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use opi_ai::{AuthProvenanceSource, CredentialStore, LoginPresenter, OAuthCredential};
    use secrecy::ExposeSecret;

    use super::*;
    use crate::credential_store::{
        BackendError, EnvLookup, FakeKeyringBackend, KEYCHAIN_PRESENCE_SERVICE, KeyringBackend,
    };

    struct OfflineOAuth;

    impl OAuthProvider for OfflineOAuth {
        fn id(&self) -> &str {
            PROVIDER_ID
        }

        fn login<'a>(
            &'a self,
            _: &'a dyn LoginPresenter,
        ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
            panic!("credential precedence does not start OAuth login");
        }

        fn refresh<'a>(
            &'a self,
            _: &'a OAuthCredential,
        ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
            panic!("credential precedence must reuse the fresh fixture account");
        }
    }

    fn auth(store: Arc<KeychainCredentialStore>, lookup: EnvLookup) -> CopilotAuth {
        CopilotAuth {
            resolver: CredentialResolver::new(store, lookup),
            oauth: Arc::new(OfflineOAuth),
        }
    }

    #[tokio::test]
    async fn copilot_environment_follows_current_credential_each_call() {
        let directory = tempfile::tempdir().unwrap();
        let backend = FakeKeyringBackend::new();
        let store = Arc::new(KeychainCredentialStore::new(
            Box::new(backend.clone()),
            directory.path().to_owned(),
        ));
        let value = Arc::new(Mutex::new("  synthetic-first  ".to_owned()));
        let auth = auth(store.clone(), {
            let value = value.clone();
            Arc::new(move |name| (name == TOKEN_ENV).then(|| value.lock().unwrap().clone()))
        });
        let first = auth.resolve().await.unwrap();
        assert_eq!(first.secret.expose_secret(), "  synthetic-first  ");
        assert_eq!(
            first.provenance.source,
            AuthProvenanceSource::Environment {
                name: TOKEN_ENV.into()
            }
        );
        let shaped = "tid=synthetic;exp=2;proxy-ep=proxy.fixture.invalid;";
        *value.lock().unwrap() = shaped.into();
        let next = auth.resolve().await.unwrap();
        assert_eq!(next.secret.expose_secret(), shaped);
        assert_eq!(next.base_url, None);
        assert_eq!(next.scheme, opi_ai::AuthScheme::Bearer);
        assert!(backend.set_windows().is_empty());

        store
            .write(
                PROVIDER_ID,
                &Credential::OAuthToken {
                    access: "synthetic-saved".into(),
                    refresh: "synthetic-grant".into(),
                    expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
                    base_url: Some("https://api.saved.fixture.invalid".into()),
                    account_id: None,
                    client_id: None,
                    enterprise_domain: None,
                    available_model_ids: Some(Vec::new()),
                    available_classifier_model_ids: None,
                    scopes: None,
                },
            )
            .await
            .unwrap();
        let saved = auth.resolve().await.unwrap();
        assert_eq!(saved.secret.expose_secret(), "synthetic-saved");
        assert_eq!(
            saved.base_url.as_deref(),
            Some("https://api.saved.fixture.invalid")
        );
        let visible = ModelAvailability::read(&store).await.unwrap();
        assert!(!visible.allows("gpt-6.1-sol"));
        store.delete(PROVIDER_ID).await.unwrap();
        assert_eq!(auth.resolve().await.unwrap().secret.expose_secret(), shaped);
        assert_eq!(backend.set_windows().len(), 1);

        *value.lock().unwrap() = " \t".into();
        assert!(matches!(
            auth.resolve().await,
            Err(ProviderError::CredentialNeeded { provider_id }) if provider_id == PROVIDER_ID
        ));
    }

    struct ProtectedEntryUnavailable;

    impl KeyringBackend for ProtectedEntryUnavailable {
        fn get(&self, service: &str, _: &str) -> Result<Option<String>, BackendError> {
            if service == KEYCHAIN_PRESENCE_SERVICE {
                Ok(Some("oauth_token".into()))
            } else {
                Err(BackendError::BackendUnavailable(
                    "protected entry unavailable".into(),
                ))
            }
        }

        fn set(&self, _: &str, _: &str, _: &str) -> Result<(), BackendError> {
            panic!("Copilot must not write with an inaccessible account");
        }

        fn delete(&self, _: &str, _: &str) -> Result<(), BackendError> {
            panic!("Copilot must not delete with an inaccessible account");
        }
    }

    #[tokio::test]
    async fn copilot_environment_requires_absence_or_unavailable_marker_backend() {
        let directory = tempfile::tempdir().unwrap();
        let unavailable = FakeKeyringBackend::new().with_unavailable();
        let store = Arc::new(KeychainCredentialStore::new(
            Box::new(unavailable),
            directory.path().to_owned(),
        ));
        let env: EnvLookup = Arc::new(|_| Some("synthetic-fallback".into()));
        assert_eq!(
            auth(store.clone(), env.clone())
                .resolve()
                .await
                .unwrap()
                .secret
                .expose_secret(),
            "synthetic-fallback"
        );
        assert!(store.read_copilot_account().await.unwrap().is_none());
        let pi = directory.path().join("pi");
        std::fs::create_dir(&pi).unwrap();
        std::fs::write(pi.join("auth.json"), "{}").unwrap();
        store
            .adopt_pi_account(
                &crate::pi_profile::PiProfile { directory: pi },
                crate::pi_profile::PiAccount::Copilot,
            )
            .await
            .unwrap();
        let protected = Arc::new(KeychainCredentialStore::new(
            Box::new(ProtectedEntryUnavailable),
            directory.path().to_owned(),
        ));
        assert!(matches!(
            auth(protected.clone(), env.clone()).resolve().await,
            Err(ProviderError::Config(_))
        ));
        assert!(matches!(
            ModelAvailability::read(&protected).await,
            Err(CredentialStoreError::BackendUnavailable { .. })
        ));
        let corrupt = FakeKeyringBackend::new();
        let store = Arc::new(KeychainCredentialStore::new(
            Box::new(corrupt.clone()),
            directory.path().to_owned(),
        ));
        corrupt.seed_raw(KEYCHAIN_PRESENCE_SERVICE, PROVIDER_ID, "unknown marker");
        assert!(matches!(
            auth(store.clone(), env.clone()).resolve().await,
            Err(ProviderError::Config(_))
        ));
        assert!(matches!(
            ModelAvailability::read(&store).await,
            Err(CredentialStoreError::CorruptMarker { .. })
        ));
        store
            .write(
                PROVIDER_ID,
                &Credential::ApiKey(secrecy::SecretString::from("synthetic-stored-key").into()),
            )
            .await
            .unwrap();
        assert!(matches!(
            auth(store, env).resolve().await,
            Err(ProviderError::Config(_))
        ));
    }
}
