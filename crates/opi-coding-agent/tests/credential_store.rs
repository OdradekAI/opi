//! Phase 14.1 credential store integration tests.
//!
//! Covers the versioned envelope codec (round-trip + malformed/unknown
//! distinct errors), the cross-process mutation lock (serialization + bounded
//! timeout under contention), the credential resolver (keychain-first with
//! headless env fallback), and the redaction invariant (only the secret-free
//! lock may exist on disk; secrets never reach error output). All tests use
//! the injected [`FakeKeyringBackend`] and a temp user-config root; none touch
//! the OS keychain.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_ai::auth::{LoginPresenter, OAuthCredential, OAuthProvider};
use opi_ai::credential::{
    BoxAuthFuture, Credential, CredentialSource, CredentialStore, CredentialStoreError,
    UnknownEnvelopeField,
};
use opi_ai::provider::{ProviderError, ProviderErrorSummary};
use opi_coding_agent::credential_store::{
    ApiKeySource, BackendError, CredentialResolver, EnvLookup, FakeKeyringBackend,
    KEYCHAIN_PRESENCE_SERVICE, KEYCHAIN_SERVICE, KeychainCredentialStore, KeyringBackend,
};
use secrecy::{ExposeSecret, SecretString};
use tempfile::TempDir;

const API_KEY: &str = "sk-test-api-key-DO-NOT-LEAK";
const ACCESS: &str = "atk-test-access-DO-NOT-LEAK";
const REFRESH: &str = "rtk-test-refresh-DO-NOT-LEAK";
const COPILOT_BASE_URL: &str = "https://copilot.enterprise.example/api";

#[derive(Clone, Copy)]
enum PresenceReply {
    Present,
    Absent,
    BackendUnavailable,
}

struct PresenceOnlyBackend {
    reply: PresenceReply,
    secret_get_calls: Arc<AtomicUsize>,
    presence_calls: Arc<AtomicUsize>,
}

impl KeyringBackend for PresenceOnlyBackend {
    fn get(&self, service: &str, _provider_id: &str) -> Result<Option<String>, BackendError> {
        if service == "opi.presence" {
            self.presence_calls.fetch_add(1, Ordering::SeqCst);
            match self.reply {
                PresenceReply::Present => Ok(Some("api_key".to_owned())),
                PresenceReply::Absent => Ok(None),
                PresenceReply::BackendUnavailable => Err(BackendError::BackendUnavailable(
                    "no keychain daemon".to_owned(),
                )),
            }
        } else {
            self.secret_get_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Other("secret get forbidden".to_owned()))
        }
    }

    fn set(&self, _service: &str, _provider_id: &str, _value: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unused set".to_owned()))
    }

    fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unused delete".to_owned()))
    }
}

struct BlockingRuntimeBackend(FakeKeyringBackend);

impl BlockingRuntimeBackend {
    fn call<T>(operation: impl FnOnce() -> T) -> T {
        static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        let runtime = RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
        });
        runtime.block_on(async { operation() })
    }
}

impl KeyringBackend for BlockingRuntimeBackend {
    fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
        Self::call(|| self.0.get(service, provider_id))
    }

    fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError> {
        Self::call(|| self.0.set(service, provider_id, value))
    }

    fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError> {
        Self::call(|| self.0.delete(service, provider_id))
    }
}

struct OperationalErrorBackend;

impl KeyringBackend for OperationalErrorBackend {
    fn get(&self, _service: &str, _provider_id: &str) -> Result<Option<String>, BackendError> {
        Err(BackendError::Other(
            "org.freedesktop.secrets access denied".to_owned(),
        ))
    }

    fn set(&self, _service: &str, _provider_id: &str, _value: &str) -> Result<(), BackendError> {
        Err(BackendError::Other(
            "org.freedesktop.secrets access denied".to_owned(),
        ))
    }

    fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Other(
            "org.freedesktop.secrets access denied".to_owned(),
        ))
    }
}

struct ScriptedOAuthRereadBackend {
    expired_raw: String,
    fresh_raw: String,
    protected_get_calls: Arc<AtomicUsize>,
}

impl KeyringBackend for ScriptedOAuthRereadBackend {
    fn get(&self, service: &str, _provider_id: &str) -> Result<Option<String>, BackendError> {
        match service {
            KEYCHAIN_PRESENCE_SERVICE => Ok(Some("oauth_token".to_owned())),
            KEYCHAIN_SERVICE => {
                let call = self.protected_get_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(if call < 1 {
                    self.expired_raw.clone()
                } else {
                    self.fresh_raw.clone()
                }))
            }
            _ => Ok(None),
        }
    }

    fn set(&self, _service: &str, _provider_id: &str, _value: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unexpected scripted write".to_owned()))
    }

    fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unexpected scripted delete".to_owned()))
    }
}

struct FailingOAuthRereadBackend {
    expired_raw: String,
    protected_get_calls: Arc<AtomicUsize>,
}

impl KeyringBackend for FailingOAuthRereadBackend {
    fn get(&self, service: &str, _provider_id: &str) -> Result<Option<String>, BackendError> {
        match service {
            KEYCHAIN_PRESENCE_SERVICE => Ok(Some("oauth_token".to_owned())),
            KEYCHAIN_SERVICE => {
                let call = self.protected_get_calls.fetch_add(1, Ordering::SeqCst);
                if call < 1 {
                    Ok(Some(self.expired_raw.clone()))
                } else {
                    Err(BackendError::Other("post-failure reread broke".to_owned()))
                }
            }
            _ => Ok(None),
        }
    }

    fn set(&self, _service: &str, _provider_id: &str, _value: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unexpected scripted write".to_owned()))
    }

    fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unexpected scripted delete".to_owned()))
    }
}

struct HangingOAuthProvider;

impl OAuthProvider for HangingOAuthProvider {
    fn id(&self) -> &str {
        "scripted-oauth"
    }

    fn login<'a>(
        &'a self,
        _presenter: &'a dyn LoginPresenter,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::Config(ProviderErrorSummary::from_untrusted(
                "unused login",
            )))
        })
    }

    fn refresh<'a>(
        &'a self,
        _cred: &'a OAuthCredential,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(std::future::pending())
    }
}

struct FailingRefreshProvider;

impl OAuthProvider for FailingRefreshProvider {
    fn id(&self) -> &str {
        "scripted-oauth"
    }

    fn login<'a>(
        &'a self,
        _presenter: &'a dyn LoginPresenter,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::Config(ProviderErrorSummary::from_untrusted(
                "unused login",
            )))
        })
    }

    fn refresh<'a>(
        &'a self,
        _cred: &'a OAuthCredential,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::Network(
                ProviderErrorSummary::from_untrusted("original refresh failure"),
            ))
        })
    }
}

struct BlockingRefreshProvider {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl OAuthProvider for BlockingRefreshProvider {
    fn id(&self) -> &str {
        "scripted-oauth"
    }

    fn login<'a>(
        &'a self,
        _presenter: &'a dyn LoginPresenter,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::Config(ProviderErrorSummary::from_untrusted(
                "unused login",
            )))
        })
    }

    fn refresh<'a>(
        &'a self,
        _cred: &'a OAuthCredential,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async move {
            self.started.notify_one();
            self.release.notified().await;
            Ok(OAuthCredential {
                access: secret("refreshed-access"),
                refresh: secret("refreshed-refresh"),
                expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(3600)),
                base_url: None,
                account_id: None,
                client_id: None,
                enterprise_domain: None,
                available_model_ids: None,
                available_classifier_model_ids: None,
                scopes: None,
            })
        })
    }
}

/// Native-adapter-shaped boundary: metadata reads are allowed, while any
/// attempt to inspect the protected entry fails loudly.
struct MarkerOnlyBackend {
    marker: Option<&'static str>,
    protected_get_calls: Arc<AtomicUsize>,
}

impl KeyringBackend for MarkerOnlyBackend {
    fn get(&self, service: &str, _provider_id: &str) -> Result<Option<String>, BackendError> {
        if service == "opi.presence" {
            Ok(self.marker.map(str::to_owned))
        } else {
            self.protected_get_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Other(
                "protected credential read forbidden".to_owned(),
            ))
        }
    }

    fn set(&self, _service: &str, _provider_id: &str, _value: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unused set".to_owned()))
    }

    fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Other("unused delete".to_owned()))
    }
}

#[derive(Clone)]
struct StepFailureBackend {
    inner: FakeKeyringBackend,
    fail_set: Arc<Mutex<VecDeque<&'static str>>>,
    fail_delete: Arc<Mutex<VecDeque<&'static str>>>,
}

#[derive(Clone)]
struct PauseAfterMarkerBackend {
    inner: FakeKeyringBackend,
    marker_written: Arc<tokio::sync::Notify>,
    release: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl PauseAfterMarkerBackend {
    fn release(&self) {
        let (released, wake) = &*self.release;
        *released.lock().expect("release state") = true;
        wake.notify_one();
    }
}

impl KeyringBackend for PauseAfterMarkerBackend {
    fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
        self.inner.get(service, provider_id)
    }

    fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError> {
        self.inner.set(service, provider_id, value)?;
        if service == KEYCHAIN_PRESENCE_SERVICE {
            self.marker_written.notify_one();
            let (released, wake) = &*self.release;
            let mut released = released.lock().expect("release state");
            while !*released {
                released = wake.wait(released).expect("release wait");
            }
        }
        Ok(())
    }

    fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError> {
        self.inner.delete(service, provider_id)
    }
}

struct UnusedOAuthProvider;

impl OAuthProvider for UnusedOAuthProvider {
    fn id(&self) -> &str {
        "unused"
    }

    fn login<'a>(
        &'a self,
        _presenter: &'a dyn LoginPresenter,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::Config(ProviderErrorSummary::from_untrusted(
                "unused login",
            )))
        })
    }

    fn refresh<'a>(
        &'a self,
        _cred: &'a OAuthCredential,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::Config(ProviderErrorSummary::from_untrusted(
                "unused refresh",
            )))
        })
    }
}

impl StepFailureBackend {
    fn new(inner: FakeKeyringBackend) -> Self {
        Self {
            inner,
            fail_set: Arc::new(Mutex::new(VecDeque::new())),
            fail_delete: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn fail_next_set(&self, service: &'static str) {
        self.fail_set
            .lock()
            .expect("set failures")
            .push_back(service);
    }

    fn fail_next_delete(&self, service: &'static str) {
        self.fail_delete
            .lock()
            .expect("delete failures")
            .push_back(service);
    }

    fn take_failure(queue: &Mutex<VecDeque<&'static str>>, service: &str) -> bool {
        let mut queue = queue.lock().expect("failure queue");
        if queue.front().is_some_and(|expected| *expected == service) {
            queue.pop_front();
            true
        } else {
            false
        }
    }
}

impl KeyringBackend for StepFailureBackend {
    fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
        self.inner.get(service, provider_id)
    }

    fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError> {
        if Self::take_failure(&self.fail_set, service) {
            Err(BackendError::Other(format!(
                "deterministic set failure for {service}"
            )))
        } else {
            self.inner.set(service, provider_id, value)
        }
    }

    fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError> {
        if Self::take_failure(&self.fail_delete, service) {
            Err(BackendError::Other(format!(
                "deterministic delete failure for {service}"
            )))
        } else {
            self.inner.delete(service, provider_id)
        }
    }
}

fn secret(value: &str) -> SecretString {
    SecretString::new(value.to_owned().into_boxed_str())
}

/// A store over a fresh temp user-config root + the given fake backend, with a
/// short lock timeout suitable for contention tests.
fn store_with(backend: FakeKeyringBackend) -> (TempDir, KeychainCredentialStore) {
    let dir = TempDir::new().expect("temp dir");
    let store = KeychainCredentialStore::with_lock_timeout(
        Box::new(backend),
        dir.path().to_path_buf(),
        Duration::from_millis(80),
    );
    (dir, store)
}

fn api_key_credential() -> Credential {
    Credential::ApiKey(secret(API_KEY).into())
}

fn oauth_credential() -> Credential {
    Credential::OAuthToken {
        access: secret(ACCESS),
        refresh: secret(REFRESH),
        expires_at: None,
        base_url: Some(COPILOT_BASE_URL.to_owned()),
        account_id: None,
        client_id: None,
        enterprise_domain: None,
        available_model_ids: None,
        available_classifier_model_ids: None,
        scopes: None,
    }
}

#[tokio::test]
async fn credential_store_allows_a_blocking_backend_runtime() {
    let dir = TempDir::new().unwrap();
    let store = KeychainCredentialStore::new(
        Box::new(BlockingRuntimeBackend(FakeKeyringBackend::new())),
        dir.path().to_owned(),
    );
    store.write("anthropic", &oauth_credential()).await.unwrap();
    assert!(matches!(
        store.probe("anthropic").await,
        CredentialSource::Present { .. }
    ));
    let Some(Credential::OAuthToken { refresh, .. }) = store.read("anthropic").await.unwrap()
    else {
        panic!("expected a stored OAuth credential");
    };
    assert_eq!(refresh.expose_secret(), REFRESH);
    store.delete("anthropic").await.unwrap();
    assert!(store.read("anthropic").await.unwrap().is_none());
}

#[tokio::test]
async fn scoped_api_key_envelope_persists_reopens_and_preserves_missing_and_empty_fields() {
    const SCOPED_SECRET: &str = "scoped-env-canary-never-in-diagnostics";
    for key in [None, Some(""), Some(API_KEY)] {
        let backend = FakeKeyringBackend::new();
        let mut expected = serde_json::json!({
            "version": 2,
            "kind": "api_key",
            "env": {
                "CLOUDFLARE_ACCOUNT_ID": SCOPED_SECRET,
                "CLOUDFLARE_GATEWAY_ID": "",
            },
        });
        if let Some(key) = key {
            expected["api_key"] = serde_json::json!(key);
        }
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "source", "api_key");
        backend.seed_raw(KEYCHAIN_SERVICE, "source", &expected.to_string());
        let (dir, store) = store_with(backend.clone());
        let credential = store.read("source").await.unwrap().unwrap();
        let debug = format!("{credential:?}");
        assert!(!debug.contains(API_KEY));
        assert!(!debug.contains(SCOPED_SECRET));
        store.write("saved", &credential).await.unwrap();
        drop(credential);
        drop(store);

        let reopened = KeychainCredentialStore::with_lock_timeout(
            Box::new(backend.clone()),
            dir.path().to_path_buf(),
            Duration::from_millis(80),
        );
        let credential = reopened.read("saved").await.unwrap().unwrap();
        reopened.write("saved-again", &credential).await.unwrap();
        for id in ["saved", "saved-again"] {
            let raw = backend.raw_entry(KEYCHAIN_SERVICE, id).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
                expected
            );
            assert_eq!(
                backend.raw_entry(KEYCHAIN_PRESENCE_SERVICE, id).as_deref(),
                Some("api_key")
            );
        }
        assert!(matches!(
            reopened.probe("saved").await,
            CredentialSource::Present { .. }
        ));
    }
}

#[tokio::test]
async fn scoped_api_key_envelope_rejects_malformed_fields_without_weakening_v1() {
    const CANARY: &str = "invalid-scoped-secret-never-in-diagnostics";
    let payloads = [
        serde_json::json!({"version":1,"kind":"api_key"}),
        serde_json::json!({"version":1,"kind":"api_key","api_key":"key","env":{"SECRET":CANARY}}),
        serde_json::json!({"version":2,"kind":"api_key","api_key":null,"env":{"SECRET":CANARY}}),
        serde_json::json!({"version":2,"kind":"api_key","api_key":42,"env":{"SECRET":CANARY}}),
        serde_json::json!({"version":2,"kind":"api_key","env":null}),
        serde_json::json!({"version":2,"kind":"api_key","env":{"SECRET":[CANARY]}}),
        serde_json::json!({"version":2,"kind":"api_key","env":{"SECRET":CANARY},"access":CANARY}),
        serde_json::json!({"version":2,"kind":"api_key","env":{"SECRET":CANARY},"unexpected":true}),
    ];
    for payload in payloads {
        let backend = FakeKeyringBackend::new();
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "provider", "api_key");
        backend.seed_raw(KEYCHAIN_SERVICE, "provider", &payload.to_string());
        let (_dir, store) = store_with(backend);
        let error = store
            .read("provider")
            .await
            .expect_err("malformed envelope");
        assert!(matches!(
            error,
            CredentialStoreError::MalformedEnvelope { .. }
        ));
        assert!(!format!("{error}").contains(CANARY));
        assert!(!format!("{error:?}").contains(CANARY));
    }
}

#[tokio::test]
async fn scoped_api_key_resolver_merges_only_missing_fields() {
    for (key, scoped, expected, expected_env_reads) in [
        (Some("stored-key"), Some("scoped-key"), "stored-key", 0),
        (Some(""), Some("scoped-key"), "", 0),
        (None, Some("scoped-key"), "scoped-key", 0),
        (None, Some(""), "", 0),
        (None, None, "ambient-key", 1),
    ] {
        let backend = FakeKeyringBackend::new();
        let (_dir, store) = store_with(backend);
        let env = scoped
            .map(|value| ("PROVIDER_KEY".to_owned(), secret(value)))
            .into_iter()
            .collect();
        let credential = Credential::ApiKey(opi_ai::ApiKeyCredential::new(key.map(secret), env));
        store.write("provider", &credential).await.unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let env_reads = reads.clone();
        let resolver = CredentialResolver::new(
            Arc::new(store),
            Arc::new(move |name| {
                assert_eq!(name, "PROVIDER_KEY");
                env_reads.fetch_add(1, Ordering::SeqCst);
                Some("ambient-key".into())
            }),
        );
        let resolved = resolver
            .resolve_api_key("provider", "PROVIDER_KEY")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.value.expose_secret(), expected);
        assert_eq!(reads.load(Ordering::SeqCst), expected_env_reads);
    }
}

#[tokio::test]
async fn scoped_api_key_envelope_reads_legacy_v1_and_keeps_oauth_at_v1() {
    let backend = FakeKeyringBackend::new();
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "legacy", "api_key");
    backend.seed_raw(
        KEYCHAIN_SERVICE,
        "legacy",
        r#"{"version":1,"kind":"api_key","api_key":""}"#,
    );
    let (_dir, store) = store_with(backend.clone());
    let credential = store.read("legacy").await.unwrap().unwrap();
    let Credential::ApiKey(key) = &credential else {
        panic!("API key")
    };
    assert_eq!(key.key().unwrap().expose_secret(), "");
    assert!(key.env().is_empty());
    store.write("legacy", &credential).await.unwrap();
    let raw = backend.raw_entry(KEYCHAIN_SERVICE, "legacy").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
        serde_json::json!({
            "version":2,"kind":"api_key","api_key":"","env":{},
        })
    );
    store.write("oauth", &oauth_credential()).await.unwrap();
    let raw = backend.raw_entry(KEYCHAIN_SERVICE, "oauth").unwrap();
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(value["version"], 1);
    assert!(value.get("env").is_none());
}

#[tokio::test]
async fn oauth_envelope_preserves_issued_client_and_catalog_identity() {
    const ID: &str = "github-copilot";
    for ids in [
        None,
        Some(vec![]),
        Some(vec!["gpt-6-luna-decisions".into()]),
    ] {
        let backend = FakeKeyringBackend::new();
        let (dir, store) = store_with(backend.clone());
        let mut credential = oauth_credential();
        if let Credential::OAuthToken {
            client_id,
            enterprise_domain,
            available_model_ids,
            available_classifier_model_ids,
            ..
        } = &mut credential
        {
            *client_id = Some("issued-client".into());
            *enterprise_domain = Some("enterprise.example".into());
            *available_model_ids = Some(vec!["gpt-6-luna".into()]);
            *available_classifier_model_ids = ids.clone().map(Arc::new);
        }
        store.write(ID, &credential).await.unwrap();
        let raw = backend.raw_entry(KEYCHAIN_SERVICE, ID).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(
            value.get("available_classifier_model_ids").cloned(),
            ids.as_ref().map(|ids| serde_json::json!(ids))
        );

        drop(store);
        let reopened = KeychainCredentialStore::new(Box::new(backend), dir.path().to_path_buf());
        let Credential::OAuthToken {
            client_id,
            enterprise_domain,
            available_model_ids,
            available_classifier_model_ids,
            ..
        } = reopened.read(ID).await.unwrap().unwrap()
        else {
            panic!("OAuth credential")
        };
        assert_eq!(client_id.as_deref(), Some("issued-client"));
        assert_eq!(enterprise_domain.as_deref(), Some("enterprise.example"));
        assert_eq!(available_model_ids, Some(vec!["gpt-6-luna".into()]));
        assert_eq!(available_classifier_model_ids.as_deref(), ids.as_ref());

        let mut models = opi_ai::Models::new();
        models.set_credential_store(Arc::new(reopened));
        opi_ai::providers::collection::register_builtin(
            &mut models,
            Arc::new(opi_ai::auth::AmbientAuthContext),
            Arc::new(opi_ai::http::HttpClient::new()),
            &Default::default(),
        )
        .unwrap();
        let mut visible = models
            .get_available_classifiers(Some(ID))
            .await
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect::<Vec<_>>();
        visible.sort_unstable();
        let expected = ids
            .unwrap_or_else(|| vec!["gpt-6-luna-decisions".into(), "microsoft-decision-1".into()]);
        assert_eq!(visible, expected);
    }
}

#[tokio::test]
async fn api_key_envelope_round_trips_and_probes_present() {
    let backend = FakeKeyringBackend::new();
    let (_dir, store) = store_with(backend.clone());

    assert_eq!(store.probe("anthropic").await, CredentialSource::Absent);
    assert!(store.read("anthropic").await.unwrap().is_none());

    store
        .write("anthropic", &api_key_credential())
        .await
        .unwrap();

    assert_eq!(
        backend.raw_entry("opi.presence", "anthropic").as_deref(),
        Some("api_key"),
        "the closed non-secret marker is the presence/kind source"
    );

    let probed = store.probe("anthropic").await;
    assert!(
        matches!(probed, CredentialSource::Present { .. }),
        "expected Present, got {probed:?}"
    );
    // Probe label is non-secret.
    assert!(!format!("{probed:?}").contains(API_KEY));

    let read_back = store
        .read("anthropic")
        .await
        .unwrap()
        .expect("entry present after write");
    match read_back {
        Credential::ApiKey(key) => {
            assert_eq!(key.key().unwrap().expose_secret(), API_KEY);
        }
        other => panic!("expected ApiKey, got {other:?}"),
    }
}

#[tokio::test]
async fn oauth_envelope_round_trips_and_preserves_base_url() {
    let backend = FakeKeyringBackend::new();
    let (_dir, store) = store_with(backend.clone());

    store
        .write("github-copilot", &oauth_credential())
        .await
        .unwrap();

    assert_eq!(
        backend
            .raw_entry("opi.presence", "github-copilot")
            .as_deref(),
        Some("oauth_token")
    );

    let read_back = store
        .read("github-copilot")
        .await
        .unwrap()
        .expect("oauth entry present");
    match read_back {
        Credential::OAuthToken {
            access,
            refresh,
            base_url,
            expires_at,
            account_id,
            client_id: _,
            enterprise_domain: None,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        } => {
            assert_eq!(access.expose_secret(), ACCESS);
            assert_eq!(refresh.expose_secret(), REFRESH);
            assert_eq!(base_url.as_deref(), Some(COPILOT_BASE_URL));
            assert!(account_id.is_none());
            assert!(expires_at.is_none());
        }
        other => panic!("expected OAuthToken, got {other:?}"),
    }
}

#[tokio::test]
async fn oauth_envelope_round_trips_optional_account_id() {
    let backend = FakeKeyringBackend::new();
    let (_dir, store) = store_with(backend.clone());
    store
        .write(
            "openai-codex",
            &Credential::OAuthToken {
                access: secret(ACCESS),
                refresh: secret(REFRESH),
                expires_at: None,
                base_url: None,
                account_id: Some("account-123".into()),
                client_id: None,
                enterprise_domain: None,
                available_model_ids: None,
                available_classifier_model_ids: None,
                scopes: None,
            },
        )
        .await
        .unwrap();
    let raw = backend
        .raw_entry(KEYCHAIN_SERVICE, "openai-codex")
        .expect("persisted envelope");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["version"],
        1
    );
    let read = store.read("openai-codex").await.unwrap().unwrap();
    match read {
        Credential::OAuthToken { account_id, .. } => {
            assert_eq!(account_id.as_deref(), Some("account-123"));
        }
        other => panic!("expected OAuthToken, got {other:?}"),
    }
}

#[tokio::test]
async fn oauth_envelope_legacy_without_account_id_still_decodes() {
    let backend = FakeKeyringBackend::new();
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "openai-codex", "oauth_token");
    backend.seed_raw(
        KEYCHAIN_SERVICE,
        "openai-codex",
        r#"{"version":1,"kind":"oauth","access":"synthetic-access","refresh":"synthetic-refresh"}"#,
    );
    let (_dir, store) = store_with(backend);
    match store.read("openai-codex").await.unwrap().unwrap() {
        Credential::OAuthToken { account_id, .. } => assert!(account_id.is_none()),
        other => panic!("expected OAuthToken, got {other:?}"),
    }
}

#[tokio::test]
async fn delete_removes_entry() {
    let (_dir, store) = store_with(FakeKeyringBackend::new());
    store.write("openai", &api_key_credential()).await.unwrap();
    assert!(matches!(
        store.probe("openai").await,
        CredentialSource::Present { .. }
    ));
    store.delete("openai").await.unwrap();
    assert_eq!(store.probe("openai").await, CredentialSource::Absent);
    assert!(store.read("openai").await.unwrap().is_none());
}

#[tokio::test]
async fn malformed_envelope_surfaces_distinct_error() {
    let backend = FakeKeyringBackend::new();
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
    backend.seed_raw(KEYCHAIN_SERVICE, "anthropic", "{ this is not json");
    let (_dir, store) = store_with(backend);

    match store.read("anthropic").await {
        Err(CredentialStoreError::MalformedEnvelope { provider, .. }) => {
            assert_eq!(provider, "anthropic");
        }
        other => panic!("expected MalformedEnvelope, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_envelope_version_surfaces_distinct_error() {
    // Valid JSON + valid kind, but a version newer than either supported codec.
    let payload = r#"{"version":3,"kind":"api_key","api_key":"x"}"#;
    let backend = FakeKeyringBackend::new();
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
    backend.seed_raw(KEYCHAIN_SERVICE, "anthropic", payload);
    let (_dir, store) = store_with(backend);

    match store.read("anthropic").await {
        Err(CredentialStoreError::UnknownEnvelope {
            version: Some(3),
            field: UnknownEnvelopeField::Version,
            ..
        }) => {}
        other => panic!("expected UnknownEnvelope version=3, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_envelope_kind_surfaces_distinct_error() {
    // version 1 but unknown kind.
    let payload = r#"{"version":1,"kind":"bogus","api_key":"x"}"#;
    let backend = FakeKeyringBackend::new();
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
    backend.seed_raw(KEYCHAIN_SERVICE, "anthropic", payload);
    let (_dir, store) = store_with(backend);

    match store.read("anthropic").await {
        Err(CredentialStoreError::UnknownEnvelope {
            version: Some(1),
            field: UnknownEnvelopeField::Kind,
            ..
        }) => {}
        other => panic!("expected UnknownEnvelope kind=bogus, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_envelope_kind_never_appears_in_display_or_debug() {
    let raw_kind = format!("{API_KEY}:{ACCESS}:{REFRESH}");
    let payload = format!(r#"{{"version":1,"kind":"{raw_kind}","api_key":"x"}}"#);
    let backend = FakeKeyringBackend::new();
    backend.seed_raw("opi.presence", "anthropic", "api_key");
    backend.seed_raw(KEYCHAIN_SERVICE, "anthropic", &payload);
    let (_dir, store) = store_with(backend);
    let store = Arc::new(store);

    let error = store.read("anthropic").await.unwrap_err();
    for canary in [API_KEY, ACCESS, REFRESH] {
        assert!(!format!("{error}").contains(canary));
        assert!(!format!("{error:?}").contains(canary));
    }

    let resolver = CredentialResolver::new(
        store,
        Arc::new(|_name: &str| Some("env-must-not-hide-corruption".to_owned())),
    );
    let resolver_error = match resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("unknown envelope kind must block env fallback"),
    };
    let mut config = opi_coding_agent::config::OpiConfig::default();
    config.defaults.model = "anthropic:claude-unknown-kind".to_owned();
    // Phase 17.5: provider construction is lazy and no longer touches the
    // credential at build time, so the typed corruption error surfaces from the
    // resolver at prepare_call (asserted above), not from construction.
    opi_coding_agent::provider_factory::build_provider_with_resolver(&config, &resolver)
        .await
        .expect("lazy provider construction must not touch the corrupt credential");
    for canary in [API_KEY, ACCESS, REFRESH] {
        for rendered in [format!("{resolver_error}"), format!("{resolver_error:?}")] {
            assert!(
                !rendered.contains(canary),
                "error leaked {canary}: {rendered}"
            );
        }
    }
}

#[tokio::test]
async fn valid_json_wrong_type_never_leaks_or_falls_back_to_env() {
    const VERSION_CANARY: &str = "malformed-version-canary-DO-NOT-LEAK";
    const EXPIRY_CANARY: &str = "malformed-expiry-canary-DO-NOT-LEAK";

    for (payload, canary) in [
        (
            format!(r#"{{"version":"{VERSION_CANARY}","kind":"api_key","api_key":"stored"}}"#),
            VERSION_CANARY,
        ),
        (
            format!(
                r#"{{"version":1,"kind":"oauth","access":"stored","refresh":"stored","expires_at":"{EXPIRY_CANARY}"}}"#
            ),
            EXPIRY_CANARY,
        ),
    ] {
        let backend = FakeKeyringBackend::new();
        backend.seed_raw("opi.presence", "anthropic", "api_key");
        backend.seed_raw(KEYCHAIN_SERVICE, "anthropic", &payload);
        let (_dir, store) = store_with(backend);
        let store = Arc::new(store);

        let store_error = store.read("anthropic").await.unwrap_err();
        assert!(matches!(
            store_error,
            CredentialStoreError::MalformedEnvelope { .. }
        ));
        for rendered in [format!("{store_error}"), format!("{store_error:?}")] {
            assert!(
                !rendered.contains(canary),
                "store error leaked wrong-type canary: {rendered}"
            );
        }

        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&fallback_calls);
        let resolver = CredentialResolver::new(
            store,
            Arc::new(move |_name: &str| {
                observed_calls.fetch_add(1, Ordering::SeqCst);
                Some(API_KEY.to_owned())
            }),
        );
        let resolver_error = match resolver
            .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("wrong-type envelope must block env fallback"),
        };
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        let mut config = opi_coding_agent::config::OpiConfig::default();
        config.defaults.model = "anthropic:claude-malformed-envelope".to_owned();
        // Phase 17.5: provider construction is lazy and no longer touches the
        // credential at build time; the malformed-envelope failure surfaces from
        // the resolver at prepare_call (asserted above), not from construction.
        opi_coding_agent::provider_factory::build_provider_with_resolver(&config, &resolver)
            .await
            .expect("lazy provider construction must not touch the malformed envelope");
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
        for rendered in [format!("{resolver_error}"), format!("{resolver_error:?}")] {
            assert!(
                !rendered.contains(canary),
                "resolver surface leaked wrong-type canary: {rendered}"
            );
        }
    }
}

#[tokio::test]
async fn protected_entry_without_marker_is_absent_and_never_read_for_kind() {
    let protected_get_calls = Arc::new(AtomicUsize::new(0));
    let dir = TempDir::new().expect("temp dir");
    let store = KeychainCredentialStore::new(
        Box::new(MarkerOnlyBackend {
            marker: None,
            protected_get_calls: Arc::clone(&protected_get_calls),
        }),
        dir.path().to_path_buf(),
    );

    assert_eq!(store.probe("anthropic").await, CredentialSource::Absent);
    assert!(store.read("anthropic").await.unwrap().is_none());
    assert_eq!(protected_get_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn marker_reports_present_without_reading_protected_entry() {
    let protected_get_calls = Arc::new(AtomicUsize::new(0));
    let dir = TempDir::new().expect("temp dir");
    let store = KeychainCredentialStore::new(
        Box::new(MarkerOnlyBackend {
            marker: Some("api_key"),
            protected_get_calls: Arc::clone(&protected_get_calls),
        }),
        dir.path().to_path_buf(),
    );

    assert!(matches!(
        store.probe("anthropic").await,
        CredentialSource::Present { .. }
    ));
    assert_eq!(protected_get_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn corrupt_marker_is_redacted_and_blocks_env_fallback() {
    let marker = "sk-marker-DO-NOT-LEAK";
    let backend = FakeKeyringBackend::new();
    backend.seed_raw("opi.presence", "anthropic", marker);
    backend.seed_raw(
        KEYCHAIN_SERVICE,
        "anthropic",
        r#"{"version":1,"kind":"api_key","api_key":"stored"}"#,
    );
    let (_dir, store) = store_with(backend);
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some("env-canary".to_owned())),
    );

    let error = match resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("corrupt marker must not use the protected entry or env"),
    };
    assert!(!format!("{error}").contains(marker));
    assert!(!format!("{error:?}").contains(marker));

    let oauth_error = resolver
        .has_oauth_credential("anthropic")
        .await
        .expect_err("corrupt marker must be an operational error");
    assert!(!format!("{oauth_error}").contains(marker));
    assert!(!format!("{oauth_error:?}").contains(marker));
}

#[tokio::test]
async fn marker_first_step_failure_writes_nothing() {
    let inner = FakeKeyringBackend::new();
    let backend = StepFailureBackend::new(inner.clone());
    backend.fail_next_set(KEYCHAIN_PRESENCE_SERVICE);
    let dir = TempDir::new().expect("temp dir");
    let store = KeychainCredentialStore::new(Box::new(backend), dir.path().to_path_buf());

    let error = store
        .write("anthropic", &api_key_credential())
        .await
        .expect_err("marker failure must fail the write");
    assert!(format!("{error}").contains("deterministic set failure"));
    assert_eq!(inner.raw_entry(KEYCHAIN_SERVICE, "anthropic"), None);
    assert_eq!(
        inner.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "anthropic"),
        None
    );
}

#[tokio::test]
async fn marker_only_state_is_typed_and_never_falls_back_to_env() {
    let inner = FakeKeyringBackend::new();
    inner.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
    let (_dir, store) = store_with(inner);
    assert!(matches!(
        store.read("anthropic").await,
        Err(CredentialStoreError::CorruptMarker { .. })
    ));
    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&fallback_calls);
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(move |_name: &str| {
            observed_calls.fetch_add(1, Ordering::SeqCst);
            Some(API_KEY.to_owned())
        }),
    );

    assert!(matches!(
        resolver
            .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
            .await,
        Err(CredentialStoreError::CorruptMarker { .. })
    ));
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn public_read_rejects_marker_and_envelope_kind_mismatches() {
    for (marker, credential, expected, actual) in [
        ("api_key", oauth_credential(), "api_key", "oauth_token"),
        (
            "oauth_token",
            api_key_credential(),
            "oauth_token",
            "api_key",
        ),
    ] {
        let backend = FakeKeyringBackend::new();
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", marker);
        backend.seed_credential(KEYCHAIN_SERVICE, "anthropic", &credential);
        let (_dir, store) = store_with(backend);

        assert!(matches!(
            store.read("anthropic").await,
            Err(CredentialStoreError::UnexpectedCredentialKind {
                expected: found_expected,
                actual: found_actual,
                ..
            }) if found_expected == expected && found_actual == actual
        ));
    }
}

#[tokio::test]
async fn oauth_marker_only_state_is_typed_and_never_leaks_secrets() {
    let inner = FakeKeyringBackend::new();
    inner.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "github-copilot", "oauth_token");
    let (_dir, store) = store_with(inner);
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );

    let error = resolver
        .read_oauth_base_url("github-copilot")
        .await
        .expect_err("marker-only OAuth must remain a typed store error");
    assert!(matches!(error, ProviderError::Config(_)));
    let rendered = format!("{error:?} {error}");
    assert!(rendered.contains("[REDACTED]"));
    for canary in [API_KEY, ACCESS, REFRESH] {
        assert!(!rendered.contains(canary), "OAuth error leaked {canary}");
    }
}

#[tokio::test]
async fn protected_write_failure_leaves_marker_and_blocks_env_fallback() {
    let inner = FakeKeyringBackend::new();
    let backend = StepFailureBackend::new(inner.clone());
    backend.fail_next_set(KEYCHAIN_SERVICE);
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(backend),
        dir.path().to_path_buf(),
    ));

    let error = store
        .write("anthropic", &api_key_credential())
        .await
        .expect_err("protected second-step failure must fail write");
    assert!(format!("{error}").contains("deterministic set failure"));
    assert_eq!(
        inner
            .raw_entry(KEYCHAIN_PRESENCE_SERVICE, "anthropic")
            .as_deref(),
        Some("api_key")
    );
    assert_eq!(inner.raw_entry(KEYCHAIN_SERVICE, "anthropic"), None);

    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&fallback_calls);
    let resolver = CredentialResolver::new(
        store,
        Arc::new(move |_name: &str| {
            observed_calls.fetch_add(1, Ordering::SeqCst);
            Some(API_KEY.to_owned())
        }),
    );
    assert!(matches!(
        resolver
            .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
            .await,
        Err(CredentialStoreError::CorruptMarker { .. })
    ));
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kind_change_is_fail_closed_between_marker_and_protected_writes() {
    let dir = TempDir::new().unwrap();
    let inner = FakeKeyringBackend::new();
    let seed_store =
        KeychainCredentialStore::new(Box::new(inner.clone()), dir.path().to_path_buf());
    seed_store
        .write("anthropic", &api_key_credential())
        .await
        .unwrap();

    let backend = PauseAfterMarkerBackend {
        inner: inner.clone(),
        marker_written: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
    };
    let writer_store =
        KeychainCredentialStore::new(Box::new(backend.clone()), dir.path().to_path_buf());
    let observer_store = Arc::new(KeychainCredentialStore::new(
        Box::new(inner),
        dir.path().to_path_buf(),
    ));
    let marker_written = Arc::clone(&backend.marker_written);
    let writer =
        tokio::spawn(async move { writer_store.write("anthropic", &oauth_credential()).await });
    marker_written.notified().await;

    let public_read = observer_store.read("anthropic").await;

    let resolver = CredentialResolver::new(
        observer_store,
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );
    let transitional = resolver
        .read_oauth_base_url("anthropic")
        .await
        .expect_err("mixed marker/envelope state must fail closed");

    backend.release();
    writer.await.unwrap().unwrap();
    assert!(matches!(
        public_read,
        Err(CredentialStoreError::UnexpectedCredentialKind {
            expected: "oauth_token",
            actual: "api_key",
            ..
        })
    ));
    assert!(
        matches!(transitional, ProviderError::Config(ref reason)
            if reason.as_str() == "[REDACTED]"),
        "unexpected transitional error: {transitional:?}"
    );

    assert_eq!(
        resolver.read_oauth_base_url("anthropic").await.unwrap(),
        Some(COPILOT_BASE_URL.to_owned())
    );
}

#[tokio::test]
async fn protected_delete_failure_preserves_both_entries() {
    let inner = FakeKeyringBackend::new();
    inner.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
    inner.seed_credential(KEYCHAIN_SERVICE, "anthropic", &api_key_credential());
    let backend = StepFailureBackend::new(inner.clone());
    backend.fail_next_delete(KEYCHAIN_SERVICE);
    let dir = TempDir::new().expect("temp dir");
    let store = KeychainCredentialStore::new(Box::new(backend), dir.path().to_path_buf());

    store
        .delete("anthropic")
        .await
        .expect_err("protected first-step failure must fail delete");
    assert!(
        inner
            .raw_entry(KEYCHAIN_PRESENCE_SERVICE, "anthropic")
            .is_some()
    );
    assert!(inner.raw_entry(KEYCHAIN_SERVICE, "anthropic").is_some());
}

#[tokio::test]
async fn marker_delete_failure_leaves_typed_marker_only_state_and_retry_completes() {
    let inner = FakeKeyringBackend::new();
    inner.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
    inner.seed_credential(KEYCHAIN_SERVICE, "anthropic", &api_key_credential());
    let backend = StepFailureBackend::new(inner.clone());
    backend.fail_next_delete(KEYCHAIN_PRESENCE_SERVICE);
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(backend),
        dir.path().to_path_buf(),
    ));

    store
        .delete("anthropic")
        .await
        .expect_err("marker second-step failure must fail delete");
    assert_eq!(inner.raw_entry(KEYCHAIN_SERVICE, "anthropic"), None);
    assert!(
        inner
            .raw_entry(KEYCHAIN_PRESENCE_SERVICE, "anthropic")
            .is_some()
    );

    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&fallback_calls);
    let resolver = CredentialResolver::new(
        Arc::clone(&store),
        Arc::new(move |_name: &str| {
            observed_calls.fetch_add(1, Ordering::SeqCst);
            Some(API_KEY.to_owned())
        }),
    );
    assert!(matches!(
        resolver
            .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
            .await,
        Err(CredentialStoreError::CorruptMarker { .. })
    ));
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

    store.delete("anthropic").await.expect("retry delete");
    assert_eq!(inner.raw_entry(KEYCHAIN_SERVICE, "anthropic"), None);
    assert_eq!(
        inner.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "anthropic"),
        None
    );
}

#[tokio::test]
async fn api_key_marker_is_not_oauth_and_resolve_oauth_returns_safe_wrong_kind() {
    let api_key = "sk-kind-api-DO-NOT-LEAK";
    let (_dir, store) = store_with(FakeKeyringBackend::new());
    store
        .write("anthropic", &Credential::ApiKey(secret(api_key).into()))
        .await
        .unwrap();
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| -> Option<String> { None }),
    );

    assert!(!resolver.has_oauth_credential("anthropic").await.unwrap());
    let error = resolver
        .resolve_oauth("anthropic", Arc::new(UnusedOAuthProvider))
        .await
        .expect_err("API key must return wrong-kind, not CredentialNeeded");
    assert!(matches!(error, ProviderError::Config(_)), "{error:?}");
    assert!(format!("{error}").contains("[REDACTED]"));
    assert!(!format!("{error}").contains(api_key));
    assert!(!format!("{error:?}").contains(api_key));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutation_lock_serializes_concurrent_writers() {
    // Two stores over CLONED (Arc-shared) backends + the same lock file: both
    // writes target genuinely shared state. The proof the lock serializes them
    // is that the two `set` critical-section windows do NOT overlap (without
    // the lock, two 120ms sets launched 20ms apart would overlap heavily).
    let dir = TempDir::new().unwrap();
    let backend = FakeKeyringBackend::new().with_set_delay(Duration::from_millis(120));
    let store_a = KeychainCredentialStore::with_lock_timeout(
        Box::new(backend.clone()),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    );
    let store_b = KeychainCredentialStore::with_lock_timeout(
        Box::new(backend.clone()),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    );

    let a = tokio::spawn(async move { store_a.write("anthropic", &api_key_credential()).await });
    // Give writer A a head start so it holds the lock first.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let b = tokio::spawn(async move {
        store_b
            .write("anthropic", &Credential::ApiKey(secret("sk-other").into()))
            .await
    });
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();

    // (1) Serialization proof: the two set windows do not overlap. If the lock
    // were removed from KeychainCredentialStore::write, both 120ms sets would
    // run concurrently and these windows would overlap.
    let mut windows = backend.set_windows();
    windows.sort_by_key(|(start, _)| *start);
    assert_eq!(
        windows.len(),
        2,
        "expected exactly two recorded set windows, got {windows:?}"
    );
    let (a_start, a_end) = windows[0];
    let (b_start, b_end) = windows[1];
    assert!(
        b_start >= a_end,
        "writers overlapped (not serialized): A={a_start:?}..{a_end:?}, B={b_start:?}..{b_end:?}"
    );

    // (2) No corruption: the persisted value is exactly one of the two written
    // secrets (the locked overwrite is atomic, never torn).
    let persisted = backend
        .raw_entry(KEYCHAIN_SERVICE, "anthropic")
        .expect("entry present after both writes");
    let valid = persisted.contains(API_KEY) ^ persisted.contains("sk-other");
    assert!(
        valid,
        "persisted envelope should contain exactly one written secret: {persisted:?}"
    );
    // The OTHER writer's secret must not be in the final envelope.
    if persisted.contains(API_KEY) {
        assert!(!persisted.contains("sk-other"));
    } else {
        assert!(!persisted.contains(API_KEY));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_refresh_serializes_against_public_write_on_the_same_lock_path() {
    let dir = TempDir::new().unwrap();
    let backend = FakeKeyringBackend::new();
    let refresh_store = Arc::new(KeychainCredentialStore::with_lock_timeout(
        Box::new(backend.clone()),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    ));
    let writer_store = KeychainCredentialStore::with_lock_timeout(
        Box::new(backend),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    );
    refresh_store
        .write(
            "scripted-oauth",
            &Credential::OAuthToken {
                access: secret("expired-access"),
                refresh: secret("expired-refresh"),
                expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(60)),
                base_url: None,
                account_id: None,
                client_id: None,
                enterprise_domain: None,
                available_model_ids: None,
                available_classifier_model_ids: None,
                scopes: None,
            },
        )
        .await
        .unwrap();

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let resolver = CredentialResolver::new(refresh_store, Arc::new(|_: &str| None));
    let refresh_provider = BlockingRefreshProvider {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    };
    let refresh = tokio::spawn(async move {
        resolver
            .resolve_oauth("scripted-oauth", Arc::new(refresh_provider))
            .await
    });
    started.notified().await;

    let mut writer = tokio::spawn(async move {
        writer_store
            .write(
                "scripted-oauth",
                &Credential::ApiKey(secret("replacement-api-key").into()),
            )
            .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut writer)
            .await
            .is_err(),
        "public write completed while refresh held the shared mutation lock"
    );

    release.notify_one();
    refresh.await.unwrap().unwrap();
    writer.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutation_lock_times_out_under_contention() {
    // Writer A holds the lock for ~150ms (slow backend). Writer B has an 80ms
    // lock timeout and must time out with a redacted Backend error.
    let dir = TempDir::new().unwrap();
    let store_a = KeychainCredentialStore::with_lock_timeout(
        Box::new(FakeKeyringBackend::new().with_set_delay(Duration::from_millis(150))),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    );
    let store_b = KeychainCredentialStore::with_lock_timeout(
        Box::new(FakeKeyringBackend::new()),
        dir.path().to_path_buf(),
        Duration::from_millis(80),
    );

    let a = tokio::spawn(async move { store_a.write("anthropic", &api_key_credential()).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let b_err = store_b
        .write("anthropic", &api_key_credential())
        .await
        .unwrap_err();
    // Let A finish so the temp dir cleanup is clean.
    a.await.unwrap().unwrap();

    match b_err {
        CredentialStoreError::Backend { reason, .. } => {
            assert!(
                reason.contains("timeout"),
                "expected timeout reason, got {reason:?}"
            );
            // Reason is coordination-only: never a secret.
            assert!(!reason.contains(API_KEY));
        }
        other => panic!("expected Backend(timeout), got {other:?}"),
    }
}

#[tokio::test]
async fn losing_lock_contender_does_not_mutate_existing_lock_file() {
    let dir = TempDir::new().unwrap();
    let lock_path = dir.path().join("credential.lock");
    let sentinel = b"lock-owner-sentinel";
    std::fs::write(&lock_path, sentinel).unwrap();
    let owner = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    fs4::FileExt::lock(&owner).unwrap();

    let contender = KeychainCredentialStore::with_lock_timeout(
        Box::new(FakeKeyringBackend::new()),
        dir.path().to_path_buf(),
        Duration::from_millis(40),
    );
    let error = contender
        .write("anthropic", &api_key_credential())
        .await
        .expect_err("losing contender must time out");
    assert!(
        matches!(
            error,
            CredentialStoreError::Backend { ref reason, .. } if reason.contains("timeout")
        ),
        "{error:?}"
    );
    fs4::FileExt::unlock(&owner).unwrap();
    assert_eq!(
        std::fs::read(&lock_path).unwrap(),
        sentinel,
        "opening or contending for the lock must not change owner bytes"
    );
}

#[tokio::test]
async fn refresh_timeout_rereads_a_proven_same_account_credential() {
    let dir = TempDir::new().unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let expired_raw = serde_json::json!({
        "version": 1,
        "kind": "oauth",
        "account_id": "same-selected-account",
        "access": "expired-access",
        "refresh": "expired-refresh",
        "expires_at": now + 60,
    })
    .to_string();
    let fresh_raw = serde_json::json!({
        "version": 1,
        "kind": "oauth",
        "account_id": "same-selected-account",
        "access": "newer-access",
        "refresh": "newer-refresh",
        "expires_at": now + 3600,
    })
    .to_string();
    let protected_get_calls = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(ScriptedOAuthRereadBackend {
            expired_raw,
            fresh_raw,
            protected_get_calls: Arc::clone(&protected_get_calls),
        }),
        dir.path().to_path_buf(),
    ));
    let resolver = CredentialResolver::with_refresh_timeout(
        store,
        Arc::new(|_: &str| None),
        Duration::from_millis(20),
    );

    let resolved = resolver
        .resolve_oauth("scripted-oauth", Arc::new(HangingOAuthProvider))
        .await
        .expect("post-timeout reread returns the newer credential");
    assert_eq!(resolved.secret.expose_secret(), "newer-access");
    assert_eq!(
        protected_get_calls.load(Ordering::SeqCst),
        2,
        "locked identity selection and same-account post-timeout reread"
    );
}

fn resolver_with_failing_post_refresh_reread(
    refresh_timeout: Duration,
) -> (TempDir, CredentialResolver, Arc<AtomicUsize>) {
    let dir = TempDir::new().unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let expired_raw = serde_json::json!({
        "version": 1,
        "kind": "oauth",
        "access": "expired-access",
        "refresh": "expired-refresh",
        "expires_at": now + 60,
    })
    .to_string();
    let protected_get_calls = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(FailingOAuthRereadBackend {
            expired_raw,
            protected_get_calls: Arc::clone(&protected_get_calls),
        }),
        dir.path().to_path_buf(),
    ));
    let resolver =
        CredentialResolver::with_refresh_timeout(store, Arc::new(|_: &str| None), refresh_timeout);
    (dir, resolver, protected_get_calls)
}

#[tokio::test]
async fn refresh_timeout_survives_failed_post_failure_reread() {
    let (_dir, resolver, protected_get_calls) =
        resolver_with_failing_post_refresh_reread(Duration::from_millis(20));

    let error = resolver
        .resolve_oauth("scripted-oauth", Arc::new(HangingOAuthProvider))
        .await
        .expect_err("timeout remains the primary failure");
    assert!(
        matches!(error, ProviderError::Timeout),
        "post-failure reread must not replace the typed timeout: {error:?}"
    );
    // Locked identity selection and the post-failure re-read. The ACK
    // returns the captured result without rediscovering a later credential.
    assert_eq!(protected_get_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn provider_refresh_error_survives_failed_post_failure_reread() {
    let (_dir, resolver, protected_get_calls) =
        resolver_with_failing_post_refresh_reread(Duration::from_secs(1));

    let error = resolver
        .resolve_oauth("scripted-oauth", Arc::new(FailingRefreshProvider))
        .await
        .expect_err("provider refresh failure remains primary");
    assert!(
        matches!(
            error,
            ProviderError::Network(ref reason) if reason.as_str() == "[REDACTED]"
        ),
        "post-failure reread must not replace the provider error: {error:?}"
    );
    // No post-ACK read can switch the acknowledged identity.
    assert_eq!(protected_get_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resolver_reads_api_key_from_store_when_present() {
    let (_dir, store) = store_with(FakeKeyringBackend::new());
    store
        .write("anthropic", &api_key_credential())
        .await
        .unwrap();
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| -> Option<String> { None }),
    );

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await
        .expect("store read succeeds")
        .expect("resolved");
    assert_eq!(resolved.value.expose_secret(), API_KEY);
    assert!(matches!(resolved.source, ApiKeySource::Store));
}

#[tokio::test]
async fn resolver_falls_back_to_env_when_store_absent() {
    let (_dir, store) = store_with(FakeKeyringBackend::new());
    // Store is empty; env has the key.
    let env_lookup: EnvLookup = {
        let env_value = API_KEY.to_owned();
        Arc::new(move |_name: &str| Some(env_value.clone()))
    };
    let resolver = CredentialResolver::new(Arc::new(store), env_lookup);

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await
        .expect("store read succeeds")
        .expect("resolved from env");
    assert_eq!(resolved.value.expose_secret(), API_KEY);
    match resolved.source {
        ApiKeySource::Env {
            env_var,
            backend_unavailable,
        } => {
            assert_eq!(env_var, "ANTHROPIC_API_KEY");
            assert!(
                !backend_unavailable,
                "absent store must not set backend_unavailable"
            );
        }
        other => panic!("expected Env source, got {other:?}"),
    }
}

#[tokio::test]
async fn keychain_probe_uses_presence_without_reading_secret() {
    for reply in [
        PresenceReply::Present,
        PresenceReply::Absent,
        PresenceReply::BackendUnavailable,
    ] {
        let secret_get_calls = Arc::new(AtomicUsize::new(0));
        let presence_calls = Arc::new(AtomicUsize::new(0));
        let dir = TempDir::new().expect("temp dir");
        let store = KeychainCredentialStore::new(
            Box::new(PresenceOnlyBackend {
                reply,
                secret_get_calls: Arc::clone(&secret_get_calls),
                presence_calls: Arc::clone(&presence_calls),
            }),
            dir.path().to_path_buf(),
        );

        let source = store.probe("anthropic").await;
        match reply {
            PresenceReply::Present => {
                assert!(matches!(source, CredentialSource::Present { .. }))
            }
            PresenceReply::Absent => assert_eq!(source, CredentialSource::Absent),
            PresenceReply::BackendUnavailable => assert!(matches!(
                source,
                CredentialSource::BackendUnavailable { .. }
            )),
        }
        assert_eq!(secret_get_calls.load(Ordering::SeqCst), 0);
        assert_eq!(presence_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn resolver_operational_backend_error_never_falls_back_to_env() {
    let dir = TempDir::new().expect("temp dir");
    let store =
        KeychainCredentialStore::new(Box::new(OperationalErrorBackend), dir.path().to_path_buf());
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );

    let result = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await;
    assert!(matches!(
        result,
        Err(CredentialStoreError::Backend { ref reason, .. })
            if reason.contains("access denied")
    ));
}

#[tokio::test]
async fn resolver_corrupt_envelope_never_falls_back_to_env() {
    let backend = FakeKeyringBackend::new();
    backend.seed_raw("opi.presence", "anthropic", "api_key");
    backend.seed_raw(KEYCHAIN_SERVICE, "anthropic", "{ malformed");
    let (_dir, store) = store_with(backend);
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await;

    assert!(matches!(
        resolved,
        Err(CredentialStoreError::MalformedEnvelope { .. })
    ));
}

#[tokio::test]
async fn resolver_unknown_envelope_never_falls_back_to_env() {
    let backend = FakeKeyringBackend::new();
    backend.seed_raw("opi.presence", "anthropic", "api_key");
    backend.seed_raw(
        KEYCHAIN_SERVICE,
        "anthropic",
        r#"{"version":999,"kind":"api_key","api_key":"stored"}"#,
    );
    let (_dir, store) = store_with(backend);
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await;

    assert!(matches!(
        resolved,
        Err(CredentialStoreError::UnknownEnvelope {
            version: Some(999),
            ..
        })
    ));
}

#[tokio::test]
async fn resolver_wrong_credential_kind_never_falls_back_to_env() {
    let (_dir, store) = store_with(FakeKeyringBackend::new());
    store.write("anthropic", &oauth_credential()).await.unwrap();
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await;

    assert!(matches!(
        resolved,
        Err(CredentialStoreError::UnexpectedCredentialKind {
            expected: "api_key",
            actual: "oauth_token",
            ..
        })
    ));
}

#[tokio::test]
async fn resolver_backend_unavailable_falls_back_to_env_with_diagnostic_bit() {
    let (_dir, store) = store_with(FakeKeyringBackend::new().with_unavailable());
    let resolver = CredentialResolver::new(
        Arc::new(store),
        Arc::new(|_name: &str| Some(API_KEY.to_owned())),
    );

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await
        .expect("store read succeeds")
        .expect("backend unavailability should fall back to env");

    assert!(matches!(
        resolved.source,
        ApiKeySource::Env {
            backend_unavailable: true,
            ..
        }
    ));
}

#[tokio::test]
async fn headless_api_key_env_fallback() {
    // Acceptance scenario: keychain backend unavailable -> resolver resolves
    // the API key from the configured env source, records the
    // backend-unavailable fallback flag, and exposes no plaintext artifact.
    let (_dir, store) = store_with(FakeKeyringBackend::new().with_unavailable());
    // Probe of an unavailable backend surfaces BackendUnavailable.
    assert!(matches!(
        store.probe("anthropic").await,
        CredentialSource::BackendUnavailable { .. }
    ));

    let env_lookup: EnvLookup = {
        let env_value = API_KEY.to_owned();
        Arc::new(move |_name: &str| Some(env_value.clone()))
    };
    let resolver = CredentialResolver::new(Arc::new(store), env_lookup);

    let resolved = resolver
        .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
        .await
        .expect("store read succeeds")
        .expect("resolved from env on headless host");
    assert_eq!(resolved.value.expose_secret(), API_KEY);
    match resolved.source {
        ApiKeySource::Env {
            ref env_var,
            backend_unavailable,
        } => {
            assert_eq!(env_var, "ANTHROPIC_API_KEY");
            assert!(
                backend_unavailable,
                "headless fallback must report backend_unavailable"
            );
        }
        other => panic!("expected Env source, got {other:?}"),
    }

    // No plaintext artifact: the resolved key never appears in the source
    // debug, and the resolver holds the value only behind SecretString.
    let source_debug = format!("{:?}", resolved.source);
    assert!(
        !source_debug.contains(API_KEY),
        "source leaked key: {source_debug}"
    );
}

#[tokio::test]
async fn redaction_only_secret_free_lock_exists_outside_fake_keyring() {
    // After persisting a credential, the temp user-config root must contain
    // only the secret-free credential.lock — never a plaintext credential
    // artifact. The FakeKeyringBackend is in-memory, so no envelope is written
    // to disk at all. The scan also covers the read-back Credential Debug and
    // the formatted MalformedEnvelope error channel (spec lines 263-267).
    let backend = FakeKeyringBackend::new();
    // Seed a malformed payload that embeds the API-key secret, so the
    // formatted-error redaction check below is non-vacuous (a regression that
    // echoed the raw payload into the error would leak it).
    let malformed_with_secret = format!(r#"{{ "version": 1, "api_key": "{API_KEY}" "#);
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "malformed-provider", "api_key");
    backend.seed_raw(
        KEYCHAIN_SERVICE,
        "malformed-provider",
        &malformed_with_secret,
    );
    let (dir, store) = store_with(backend);
    store
        .write("anthropic", &api_key_credential())
        .await
        .unwrap();
    store
        .write("github-copilot", &oauth_credential())
        .await
        .unwrap();

    let mut entries: Vec<std::ffi::OsString> = std::fs::read_dir(dir.path())
        .expect("read temp dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from("credential.lock")],
        "only the secret-free lock may exist outside the fake keyring"
    );

    // The lock file itself holds no secret.
    let lock_contents =
        std::fs::read_to_string(dir.path().join("credential.lock")).unwrap_or_default();
    for secret in [API_KEY, ACCESS, REFRESH] {
        assert!(
            !lock_contents.contains(secret),
            "lock file leaked secret {secret:?}"
        );
    }

    // Read-back credential Debug never leaks access/refresh (the serialized
    // envelope leaves the secret only behind SecretString's redacting Debug).
    let read_back = store
        .read("github-copilot")
        .await
        .unwrap()
        .expect("oauth entry present");
    let cred_debug = format!("{read_back:?}");
    for secret in [API_KEY, ACCESS, REFRESH] {
        assert!(
            !cred_debug.contains(secret),
            "Credential Debug leaked secret {secret:?}: {cred_debug}"
        );
    }

    // Formatted-error channel: a malformed envelope error never echoes the
    // secret-bearing payload (seeded above with an embedded API-key secret).
    let err = store.read("malformed-provider").await.unwrap_err();
    let err_display = format!("{err}");
    let err_debug = format!("{err:?}");
    for text in [&err_display, &err_debug] {
        assert!(
            !text.contains(API_KEY),
            "malformed-envelope error leaked the payload secret: {text}"
        );
        assert!(
            !text.contains(ACCESS) && !text.contains(REFRESH),
            "error leaked access/refresh: {text}"
        );
    }
}

#[tokio::test]
async fn keychain_store_reaches_production_construction() {
    // Acceptance scenario `phase14-keychain-backend-production-construction`:
    // instantiate KeychainCredentialStore over an injected fake keyring,
    // round-trip the envelope, compose the store with CredentialResolver, and
    // reach provider construction without touching the user keychain or writing
    // plaintext credential material.
    use opi_coding_agent::credential_store::{CredentialResolver, KeychainCredentialStore};

    let dir = TempDir::new().unwrap();
    let store: Arc<KeychainCredentialStore> = Arc::new(KeychainCredentialStore::new(
        Box::new(FakeKeyringBackend::new()),
        dir.path().to_path_buf(),
    ));

    // Round-trip a stored API-key envelope (the resolver's keychain source).
    store
        .write("anthropic", &api_key_credential())
        .await
        .unwrap();
    assert!(matches!(
        store.probe("anthropic").await,
        CredentialSource::Present { .. }
    ));

    // Compose with a resolver whose env lookup is empty, so the key must come
    // from the store.
    let resolver = CredentialResolver::new(Arc::clone(&store), {
        let lookup: EnvLookup = Arc::new(|_name: &str| -> Option<String> { None });
        lookup
    });

    let mut config = opi_coding_agent::config::OpiConfig::default();
    config.defaults.model = "anthropic:claude-store-construction".to_owned();
    let provider =
        opi_coding_agent::provider_factory::build_provider_with_resolver(&config, &resolver)
            .await
            .expect("provider constructs from the resolved key");
    assert_eq!(provider.id(), "anthropic");

    // No plaintext credential artifact on disk: only the secret-free lock.
    let mut entries: Vec<std::ffi::OsString> = std::fs::read_dir(dir.path())
        .expect("read temp dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from("credential.lock")],
        "only the secret-free lock may exist outside the fake keyring"
    );
    let lock_contents =
        std::fs::read_to_string(dir.path().join("credential.lock")).unwrap_or_default();
    assert!(!lock_contents.contains(API_KEY));
}

// ---------------------------------------------------------------------------
// P20-STORE (task 20.22) — store-owned rotation, serialization, and barrier
// on the production keychain bridge.
// ---------------------------------------------------------------------------

use opi_ai::mutation::{BarrierEntry, MutationOutcome};

type CorruptEntryCase = (&'static str, Option<&'static str>, Option<&'static str>);

fn corrupt_entry_cases() -> [CorruptEntryCase; 4] {
    [
        ("malformed", Some("api_key"), Some("{ invalid")),
        (
            "unknown",
            Some("api_key"),
            Some(r#"{"version":999,"kind":"api_key","api_key":"old"}"#),
        ),
        ("marker-only", Some("api_key"), None),
        ("corrupt-marker", Some("unrecognized"), Some("{ invalid")),
    ]
}

#[tokio::test]
async fn logout_unconditionally_removes_corrupt_entries() {
    for (provider, marker, protected) in corrupt_entry_cases() {
        let backend = FakeKeyringBackend::new();
        if let Some(marker) = marker {
            backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, provider, marker);
        }
        if let Some(protected) = protected {
            backend.seed_raw(KEYCHAIN_SERVICE, provider, protected);
        }
        let (_dir, store) = store_with(backend.clone());
        assert!(
            store.read(provider).await.is_err(),
            "fixture must be corrupt: {provider}"
        );
        opi_ai::Models::new()
            .logout(&store, provider)
            .await
            .unwrap_or_else(|error| panic!("logout must delete {provider}: {error}"));
        assert!(backend.raw_entry(KEYCHAIN_SERVICE, provider).is_none());
        assert!(
            backend
                .raw_entry(KEYCHAIN_PRESENCE_SERVICE, provider)
                .is_none()
        );
        assert!(
            matches!(store.mutation_barrier().report().captured.as_slice(),
            [BarrierEntry::Settled(receipt)] if matches!(receipt.outcome, MutationOutcome::Deleted { revision: 1 }))
        );
    }
}

#[tokio::test]
async fn replacement_mutation_unconditionally_repairs_corrupt_entries() {
    for (provider, marker, protected) in corrupt_entry_cases() {
        let backend = FakeKeyringBackend::new();
        if let Some(marker) = marker {
            backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, provider, marker);
        }
        if let Some(protected) = protected {
            backend.seed_raw(KEYCHAIN_SERVICE, provider, protected);
        }
        let (_dir, store) = store_with(backend);
        assert!(
            store.read(provider).await.is_err(),
            "fixture must be corrupt: {provider}"
        );
        let receipt = store
            .modify(provider, opi_ai::write_mutation(api_key_credential()))
            .await
            .unwrap();
        assert!(
            matches!(receipt.outcome, MutationOutcome::Written { revision: 1 }),
            "replacement must repair {provider}: {receipt:?}"
        );
        assert!(
            matches!(store.read(provider).await.unwrap(), Some(Credential::ApiKey(key)) if key.key().unwrap().expose_secret() == API_KEY)
        );
    }
}

#[tokio::test]
async fn update_mutation_rejects_corrupt_entry_before_invoking_callback() {
    for (provider, marker, protected) in corrupt_entry_cases() {
        let backend = FakeKeyringBackend::new();
        if let Some(marker) = marker {
            backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, provider, marker);
        }
        if let Some(protected) = protected {
            backend.seed_raw(KEYCHAIN_SERVICE, provider, protected);
        }
        let (_dir, store) = store_with(backend.clone());
        let expected = store.read(provider).await.unwrap_err();
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let receipt = store
            .modify(
                provider,
                opi_ai::CredentialMutationOp::Update(Box::new(move |_view, _current| {
                    callback_calls.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { Ok(opi_ai::MutationDecision::Delete) })
                })),
            )
            .await
            .unwrap();
        assert!(matches!(receipt.outcome, MutationOutcome::Failed { error }
            if matches!(&*error, opi_ai::MutationError::Store(actual) if actual.to_string() == expected.to_string())));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            backend.raw_entry(KEYCHAIN_SERVICE, provider).as_deref(),
            protected
        );
        assert_eq!(
            backend
                .raw_entry(KEYCHAIN_PRESENCE_SERVICE, provider)
                .as_deref(),
            marker
        );
    }
}

#[tokio::test]
async fn unconditional_mutation_preserves_typed_backend_failures() {
    let dir = TempDir::new().unwrap();
    let store =
        KeychainCredentialStore::new(Box::new(OperationalErrorBackend), dir.path().to_owned());
    for op in [
        opi_ai::delete_mutation(),
        opi_ai::write_mutation(api_key_credential()),
    ] {
        let receipt = store.modify("provider", op).await.unwrap();
        assert!(matches!(receipt.outcome, MutationOutcome::Failed { error }
            if matches!(&*error, opi_ai::MutationError::Store(CredentialStoreError::Backend { provider, .. }) if provider == "provider")));
    }
}

fn near_expiry_oauth() -> Credential {
    Credential::OAuthToken {
        access: secret("stale-access"),
        refresh: secret("stale-refresh"),
        expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(60)),
        base_url: None,
        account_id: None,
        client_id: None,
        enterprise_domain: None,
        available_model_ids: None,
        available_classifier_model_ids: None,
        scopes: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn started_rotation_survives_waiter_cancellation_and_commits() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(KeychainCredentialStore::with_lock_timeout(
        Box::new(FakeKeyringBackend::new()),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    ));
    store
        .write("scripted-oauth", &near_expiry_oauth())
        .await
        .unwrap();
    let resolver = CredentialResolver::with_refresh_timeout(
        store.clone(),
        Arc::new(|_: &str| None),
        Duration::from_secs(10),
    );
    let provider = BlockingRefreshProvider {
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let started = provider.started.clone();
    let release = provider.release.clone();

    let resolver = Arc::new(resolver);
    let rotation = {
        let resolver = resolver.clone();
        let oauth: Arc<dyn OAuthProvider> = Arc::new(provider);
        tokio::spawn(async move {
            resolver
                .resolve_oauth("scripted-oauth", oauth)
                .await
                .map(|_| ())
        })
    };
    started.notified().await;

    // Cancel the waiter while the refresh exchange is blocked: only the wait
    // stops; the store-owned rotation keeps running.
    rotation.abort();
    let _ = rotation.await;

    // Releasing the gate lets the detached rotation commit atomically even
    // though no waiter remains.
    release.notify_one();
    let barrier = store.mutation_barrier();
    let report = barrier.wait().await;
    assert!(report.is_complete());
    assert!(
        report.captured.iter().any(|entry| matches!(
            entry,
            BarrierEntry::Settled(receipt)
                if receipt.provider_id == "scripted-oauth"
                    && matches!(receipt.outcome, MutationOutcome::Written { .. })
        )),
        "rotation must commit after waiter cancellation: {report:?}"
    );
    let committed = store.read("scripted-oauth").await.unwrap().unwrap();
    match committed {
        Credential::OAuthToken { access, .. } => {
            assert_eq!(access.expose_secret(), "refreshed-access");
        }
        other => panic!("expected committed OAuth token, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logout_after_rotation_serializes_and_does_not_resurrect_the_identity() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(KeychainCredentialStore::with_lock_timeout(
        Box::new(FakeKeyringBackend::new()),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    ));
    store
        .write("scripted-oauth", &near_expiry_oauth())
        .await
        .unwrap();
    let resolver = CredentialResolver::with_refresh_timeout(
        store.clone(),
        Arc::new(|_: &str| None),
        Duration::from_secs(10),
    );
    let provider = BlockingRefreshProvider {
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let started = provider.started.clone();
    let release = provider.release.clone();
    let resolver = Arc::new(resolver);

    // The rotation occupies the serialized slot for this provider; logout is
    // admitted behind it in the same store queue.
    let rotation = {
        let resolver = resolver.clone();
        let oauth: Arc<dyn OAuthProvider> = Arc::new(provider);
        tokio::spawn(async move { resolver.resolve_oauth("scripted-oauth", oauth).await })
    };
    started.notified().await;
    let logout = {
        let store = store.clone();
        tokio::spawn(async move {
            opi_ai::Models::new()
                .logout(&*store, "scripted-oauth")
                .await
        })
    };
    tokio::task::yield_now().await;

    release.notify_one();
    let rotation_result = rotation.await.unwrap();
    logout.await.unwrap().unwrap();

    // The rotation committed and returned its ACK; the serialized logout then
    // deleted the entry. Final state: no identity — the late rotation did not
    // resurrect it.
    assert!(rotation_result.is_ok(), "{rotation_result:?}");
    assert!(store.read("scripted-oauth").await.unwrap().is_none());
    match resolver
        .resolve_oauth(
            "scripted-oauth",
            Arc::new(HangingOAuthProvider) as Arc<dyn OAuthProvider>,
        )
        .await
    {
        Err(ProviderError::CredentialNeeded { provider_id }) => {
            assert_eq!(provider_id, "scripted-oauth");
        }
        other => panic!("expected CredentialNeeded after logout, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_barrier_reports_rotation_pending_and_late_writes() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(KeychainCredentialStore::with_lock_timeout(
        Box::new(FakeKeyringBackend::new()),
        dir.path().to_path_buf(),
        Duration::from_secs(2),
    ));
    store
        .write("scripted-oauth", &near_expiry_oauth())
        .await
        .unwrap();
    // The barrier sees the initial serialized write as settled history.
    let baseline = store.mutation_barrier();
    assert!(baseline.report().is_complete());

    let resolver = CredentialResolver::with_refresh_timeout(
        store.clone(),
        Arc::new(|_: &str| None),
        Duration::from_secs(10),
    );
    let provider = BlockingRefreshProvider {
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let started = provider.started.clone();
    let release = provider.release.clone();
    let resolver = Arc::new(resolver);
    let rotation = {
        let resolver = resolver.clone();
        let oauth: Arc<dyn OAuthProvider> = Arc::new(provider);
        tokio::spawn(async move { resolver.resolve_oauth("scripted-oauth", oauth).await })
    };
    started.notified().await;

    let barrier = store.mutation_barrier();
    let report = barrier.report();
    assert!(
        report.captured.iter().any(|entry| matches!(
            entry,
            BarrierEntry::Pending { provider_id, .. } if provider_id == "scripted-oauth"
        )),
        "running rotation must be captured as pending: {report:?}"
    );
    assert!(!report.is_complete());

    // A late write admitted after the barrier is fenced: reported, never
    // aborted. Admission is eager, so the barrier sees it (pending behind
    // the lock) before the gated rotation releases.
    let late_cred = api_key_credential();
    let late_write = store.write("other-provider", &late_cred);
    let late_report = barrier.report();
    assert!(
        late_report
            .late
            .iter()
            .any(|entry| entry.provider_id() == "other-provider"),
        "post-cutoff write must be reported as fenced late: {late_report:?}"
    );

    release.notify_one();
    late_write.await.unwrap();
    rotation.await.unwrap().unwrap();
    let final_report = barrier.wait().await;
    assert!(final_report.is_complete());
    assert!(
        store.probe("other-provider").await.is_present(),
        "fenced late write completed (never aborted by the barrier)"
    );
}

#[tokio::test]
async fn github_copilot_resolves_request_base_from_token_proxy_endpoint() {
    // pi `toAuth`: the Copilot token's proxy endpoint wins, then the stored
    // enterprise domain, then the individual default; a legacy stored
    // `base_url` still wins over derivation so pre-cutover credentials never
    // change endpoints.
    let (_dir, store) = store_with(FakeKeyringBackend::new());
    let store = Arc::new(store);
    let resolver = CredentialResolver::new(store.clone(), Arc::new(|_: &str| None));
    let registry = opi_coding_agent::oauth::OAuthProviderRegistry::registry_with_builtins();
    let oauth = registry.lookup("github-copilot").expect("copilot provider");
    let cred = |access: &str, base_url: Option<String>, enterprise: Option<String>| {
        Credential::OAuthToken {
            access: SecretString::new(access.to_owned().into_boxed_str()),
            refresh: SecretString::new("offline-refresh".to_owned().into_boxed_str()),
            expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
            base_url,
            account_id: None,
            client_id: None,
            enterprise_domain: enterprise,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        }
    };

    // Token proxy endpoint: `proxy.<host>` becomes `https://api.<host>`.
    store
        .write(
            "github-copilot",
            &cred(
                "tid=1;exp=2;proxy-ep=proxy.individual.githubcopilot.com",
                None,
                None,
            ),
        )
        .await
        .unwrap();
    let resolved = resolver
        .resolve_oauth("github-copilot", oauth.clone())
        .await
        .expect("resolved");
    assert_eq!(
        resolved.base_url.as_deref(),
        Some("https://api.individual.githubcopilot.com")
    );

    // (The enterprise-domain fallback and the token-wins-over-enterprise
    // precedence are unit-pinned in opi-ai's oauth_flows: the host v1
    // envelope deliberately does not persist `enterprise_domain` yet, so
    // it cannot survive this store round-trip.)

    // Legacy stored base URL wins over derivation.
    store
        .write(
            "github-copilot",
            &cred(
                "tid=1;exp=2;proxy-ep=proxy.individual.githubcopilot.com",
                Some("https://legacy.example".into()),
                None,
            ),
        )
        .await
        .unwrap();
    let resolved = resolver
        .resolve_oauth("github-copilot", oauth)
        .await
        .expect("resolved");
    assert_eq!(resolved.base_url.as_deref(), Some("https://legacy.example"));
}

// ---------------------------------------------------------------------------
// Canonical account reference migration (task 20.34)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn account_reference_resolution_matrix() {
    let backend = FakeKeyringBackend::new();
    // Legacy-only: gemini has an account, google does not.
    backend.seed_credential(
        KEYCHAIN_SERVICE,
        "gemini",
        &Credential::ApiKey(secret("k").into()),
    );
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "gemini", "api_key");
    let (_dir, store) = store_with(backend.clone());

    let reference = store.resolve_account_reference("google").await.unwrap();
    assert_eq!(
        reference,
        opi_coding_agent::credential_store::AccountReference::Legacy {
            key: "gemini".into()
        }
    );
    // Non-migrating providers resolve canonically without probing.
    assert_eq!(
        store.resolve_account_reference("anthropic").await.unwrap(),
        opi_coding_agent::credential_store::AccountReference::Canonical
    );
    // Absent pair.
    assert_eq!(
        store
            .resolve_account_reference("google-vertex")
            .await
            .unwrap(),
        opi_coding_agent::credential_store::AccountReference::Absent
    );
}

#[tokio::test]
async fn account_reference_conflict_is_detected_before_copy() {
    let backend = FakeKeyringBackend::new();
    for key in ["gemini", "google"] {
        backend.seed_credential(
            KEYCHAIN_SERVICE,
            key,
            &Credential::ApiKey(secret(key).into()),
        );
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, key, "api_key");
    }
    let (_dir, store) = store_with(backend.clone());

    assert_eq!(
        store.resolve_account_reference("google").await.unwrap(),
        opi_coding_agent::credential_store::AccountReference::Conflict {
            canonical: "google".into(),
            legacy: "gemini".into()
        }
    );
    // A switch on the conflict never overwrites the canonical account.
    match store.switch_provider_account("gemini", "google").await {
        Err(opi_coding_agent::credential_store::AccountReferenceError::Conflict {
            canonical,
            legacy,
        }) => {
            assert_eq!(canonical, "google");
            assert_eq!(legacy, "gemini");
        }
        other => panic!("expected conflict, got {other:?}"),
    }
    // Both accounts survive untouched.
    assert!(backend.raw_entry(KEYCHAIN_SERVICE, "google").is_some());
    assert!(backend.raw_entry(KEYCHAIN_SERVICE, "gemini").is_some());
}

#[tokio::test]
async fn account_switch_copies_then_removes_and_is_reentrant() {
    let backend = FakeKeyringBackend::new();
    backend.seed_credential(
        KEYCHAIN_SERVICE,
        "vertex",
        &Credential::ApiKey(secret("k").into()),
    );
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "vertex", "api_key");
    let (_dir, store) = store_with(backend.clone());

    let outcome = store
        .switch_provider_account("vertex", "google-vertex")
        .await
        .unwrap();
    assert_eq!(
        outcome,
        opi_coding_agent::credential_store::AccountSwitchOutcome::Switched
    );
    assert!(backend.raw_entry(KEYCHAIN_SERVICE, "vertex").is_none());
    assert!(
        backend
            .raw_entry(KEYCHAIN_PRESENCE_SERVICE, "vertex")
            .is_none()
    );
    assert!(
        backend
            .raw_entry(KEYCHAIN_SERVICE, "google-vertex")
            .is_some()
    );
    assert!(
        backend
            .raw_entry(KEYCHAIN_PRESENCE_SERVICE, "google-vertex")
            .is_some()
    );

    // Reentrant: nothing left to switch.
    let second = store
        .switch_provider_account("vertex", "google-vertex")
        .await
        .unwrap();
    assert_eq!(
        second,
        opi_coding_agent::credential_store::AccountSwitchOutcome::NothingToSwitch
    );
}

#[tokio::test]
async fn account_switch_recovers_each_copy_and_finalization_failure() {
    for (write, service) in [
        (true, KEYCHAIN_SERVICE),
        (true, KEYCHAIN_PRESENCE_SERVICE),
        (false, KEYCHAIN_SERVICE),
        (false, KEYCHAIN_PRESENCE_SERVICE),
    ] {
        let fake = FakeKeyringBackend::new();
        fake.seed_credential(
            KEYCHAIN_SERVICE,
            "gemini",
            &Credential::ApiKey(secret("legacy-fixture-key").into()),
        );
        fake.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "gemini", "api_key");
        let expected = fake.raw_entry(KEYCHAIN_SERVICE, "gemini").unwrap();
        let backend = StepFailureBackend::new(fake.clone());
        if write {
            backend.fail_next_set(service);
        } else {
            backend.fail_next_delete(service);
        }
        let dir = TempDir::new().unwrap();
        let store = KeychainCredentialStore::new(Box::new(backend), dir.path().to_path_buf());
        assert!(
            store
                .switch_provider_account("gemini", "google")
                .await
                .is_err()
        );
        if write {
            assert_eq!(
                fake.raw_entry(KEYCHAIN_SERVICE, "gemini").as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(
                fake.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "gemini")
                    .as_deref(),
                Some("api_key")
            );
        }
        store
            .switch_provider_account("gemini", "google")
            .await
            .expect("the interrupted switch must be resumable");
        assert_eq!(
            fake.raw_entry(KEYCHAIN_SERVICE, "google").as_deref(),
            Some(expected.as_str())
        );
        assert!(fake.raw_entry(KEYCHAIN_SERVICE, "gemini").is_none());
        assert!(
            fake.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "gemini")
                .is_none()
        );
        assert!(store.read("google").await.unwrap().is_some());
    }
}

#[tokio::test]
async fn account_switch_waits_for_target_mutation_and_keeps_different_accounts() {
    let backend = FakeKeyringBackend::new();
    backend.seed_credential(
        KEYCHAIN_SERVICE,
        "gemini",
        &Credential::ApiKey(secret("legacy-fixture-key").into()),
    );
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "gemini", "api_key");
    let expected_legacy = backend.raw_entry(KEYCHAIN_SERVICE, "gemini");
    let (_dir, store) = store_with(backend.clone());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let writer = store.modify(
        "google",
        opi_ai::mutation::CredentialMutationOp::Update(Box::new(move |_, _| {
            Box::pin(async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                Ok(opi_ai::mutation::MutationDecision::Write(
                    Credential::ApiKey(secret("different-canonical-key").into()),
                ))
            })
        })),
    );
    started_rx.await.unwrap();
    let switch = store.switch_provider_account("gemini", "google");
    tokio::pin!(switch);
    let first_poll = futures_util::poll!(&mut switch);
    release_tx.send(()).unwrap();
    writer.await.unwrap();
    assert!(
        first_poll.is_pending(),
        "migration must wait for the existing serialized mutation"
    );
    assert!(matches!(
        switch.await,
        Err(opi_coding_agent::credential_store::AccountReferenceError::Conflict { .. })
    ));
    assert_eq!(
        backend.raw_entry(KEYCHAIN_SERVICE, "gemini"),
        expected_legacy
    );
    let canonical = store.read("google").await.unwrap().unwrap();
    match canonical {
        Credential::ApiKey(key) => assert_eq!(
            key.key().unwrap().expose_secret(),
            "different-canonical-key"
        ),
        _ => panic!("expected fixture API key"),
    }
}

#[tokio::test]
async fn account_switch_never_claims_unowned_or_different_target_parts() {
    for (marker, payload) in [(true, false), (false, true), (true, true)] {
        let backend = FakeKeyringBackend::new();
        backend.seed_credential(
            KEYCHAIN_SERVICE,
            "gemini",
            &Credential::ApiKey(secret("legacy-fixture-key").into()),
        );
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "gemini", "api_key");
        if marker {
            backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "google", "api_key");
        }
        if payload {
            backend.seed_credential(
                KEYCHAIN_SERVICE,
                "google",
                &Credential::ApiKey(secret("different-canonical-key").into()),
            );
        }
        let before = [
            backend.raw_entry(KEYCHAIN_SERVICE, "gemini"),
            backend.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "gemini"),
            backend.raw_entry(KEYCHAIN_SERVICE, "google"),
            backend.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "google"),
        ];
        let (_dir, store) = store_with(backend.clone());
        assert!(matches!(
            store.switch_provider_account("gemini", "google").await,
            Err(opi_coding_agent::credential_store::AccountReferenceError::Conflict { .. })
        ));
        assert_eq!(
            before,
            [
                backend.raw_entry(KEYCHAIN_SERVICE, "gemini"),
                backend.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "gemini"),
                backend.raw_entry(KEYCHAIN_SERVICE, "google"),
                backend.raw_entry(KEYCHAIN_PRESENCE_SERVICE, "google"),
            ]
        );
    }
}
