//! Concrete credential store, resolver, and cross-process lock.
//!
//! This module owns all IO and env access for persisted credentials. The
//! abstract [`opi_ai::CredentialStore`] trait lives in `opi-ai`; here we
//! provide the concrete [`KeychainCredentialStore`] (an OS-keychain backend
//! behind an injectable [`KeyringBackend`] seam), the [`CredentialResolver`]
//! (keychain-first with env fallback for API keys), and a single `fs4` advisory
//! lock that coordinates cross-process mutation.
//!
//! # Locking
//!
//! A single exclusive `fs4` lock at `<user_config_dir>/credential.lock` wraps
//! every store mutation (`write`, `delete`, and T2 OAuth refresh). The lock
//! file holds no secret; it is pure coordination, because the OS keychain has
//! no read-refresh-write transaction. Acquire-then-re-read is honored by T2
//! refresh holding one external lock across read/HTTP/write via the
//! package-private unlocked backend operations, so the public locked `write`
//! is never re-entered.
//! Keychain I/O runs on blocking workers. A mutation retains the lock until
//! its worker has finished, including when its asynchronous waiter is dropped.
//!
//! # Persistence protocol
//!
//! A credential write updates the non-secret kind marker first and the
//! protected envelope second. These are two keychain entries, not an atomic
//! transaction. A reader observing a kind-change transition receives a typed
//! wrong-kind/corrupt-store error and never falls back to the environment. If
//! the protected write fails, the marker-only state remains fail-closed; a
//! later successful write retries both steps and recovers it.
//!
//! # Secret exposure
//!
//! Encoding necessarily exposes `SecretString` values at this protected
//! keychain-serialization boundary. The JSON string and intermediate envelope
//! fields are zeroized after the backend call. The other intentional exposure
//! boundary is concrete provider HTTP request construction.
//!
//! Tests inject a [`FakeKeyringBackend`] (or any `KeyringBackend`) and never
//! touch the user keychain.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{Shared, join_all};
use opi_ai::auth::{
    ApiKeyCredential, AuthEnv, AuthFallback, AuthProvenance, AuthProvenanceSource, AuthResolver,
    AuthScheme, ChatAuthOptions, OAuthCredential, OAuthProvider, ResolvedAuth, ResolvedChatAuth,
};
use opi_ai::credential::{
    BoxAuthFuture, Credential, CredentialSource, CredentialStore, CredentialStoreError,
    UnknownEnvelopeField,
};
use opi_ai::mutation::{
    CredentialMutationOp, MutationApplied, MutationDecision, MutationError, MutationHandle,
    MutationOutcome, MutationQueue, MutationSlotView,
};
use opi_ai::provider::{ModelInfo, ProviderError};
use secrecy::{ExposeSecret, SecretString};
use zeroize::{Zeroize, Zeroizing};

use crate::github_copilot::PROVIDER_ID as COPILOT;
use crate::pi_profile::{Adoption, PiAccount, PiProfile};

pub(crate) const ANTHROPIC_AUTH_TOKEN_ENV: &str = "ANTHROPIC_AUTH_TOKEN";

/// Non-secret stored credential kind discovered from the presence marker.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredCredentialKind {
    ApiKey,
    OAuthToken,
}

/// Non-secret classification for a failed metadata probe.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialProbeFailure {
    /// The credential backend is genuinely unavailable, so runtime API-key
    /// resolution permits environment fallback.
    BackendUnavailable,
    /// The backend returned an operational error; runtime fails closed.
    Operational,
    /// The non-secret credential-kind marker is corrupt; runtime fails closed.
    CorruptMarker,
}

/// Redacted credential-store probe plus the optional stored credential kind.
///
/// `kind` is populated only by stores that can inspect non-secret metadata.
/// It never requires reading the protected credential entry.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMetadataProbe {
    pub source: CredentialSource,
    pub kind: Option<StoredCredentialKind>,
    pub failure: Option<CredentialProbeFailure>,
}

impl From<CredentialSource> for CredentialMetadataProbe {
    fn from(source: CredentialSource) -> Self {
        let failure = matches!(source, CredentialSource::BackendUnavailable { .. })
            .then_some(CredentialProbeFailure::BackendUnavailable);
        Self {
            source,
            kind: None,
            failure,
        }
    }
}

/// Credential store capable of a secret-free presence-and-kind probe.
#[doc(hidden)]
pub trait CredentialMetadataStore: CredentialStore {
    fn probe_metadata<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, CredentialMetadataProbe>;
}

/// Collect redacted credential metadata without reading protected credentials.
pub async fn collect_credential_probes(
    store: &dyn CredentialMetadataStore,
    provider_ids: impl IntoIterator<Item = String>,
) -> HashMap<String, CredentialMetadataProbe> {
    let mut probes = HashMap::new();
    for provider_id in provider_ids {
        probes.insert(
            provider_id.clone(),
            store.probe_metadata(&provider_id).await,
        );
    }
    probes
}

/// Keychain service name. Every opi entry is stored under service `opi` with
/// the provider id as the account key.
pub const KEYCHAIN_SERVICE: &str = "opi";

/// Collision-free service containing only closed, non-secret credential-kind
/// markers. Protected credential envelopes remain under [`KEYCHAIN_SERVICE`].
pub const KEYCHAIN_PRESENCE_SERVICE: &str = "opi.presence";

/// Versioned envelope marker. Unknown versions decode to an explicit
/// [`CredentialStoreError::UnknownEnvelope`].
const ENVELOPE_VERSION: u32 = 1;

/// Refresh network bound (AIR-063/V-12, task 20.22): applies to the OAuth
/// refresh HTTP exchange only. Store lock acquisition and the mutation ACK
/// are deliberately outside this timer, and there is no default wait or
/// receipt cap around the mutation itself.
const OAUTH_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Backend injection seam
// ---------------------------------------------------------------------------

/// Errors from a [`KeyringBackend`] operation.
#[derive(Clone, Debug, thiserror::Error)]
pub enum BackendError {
    /// The configured credential backend is explicitly unreachable. On Linux,
    /// this is limited to narrow Secret Service daemon-absence signatures.
    /// API keys may fall back to env.
    #[error("credential backend unavailable: {0}")]
    BackendUnavailable(String),
    /// Any other backend failure.
    #[error("credential backend error: {0}")]
    Other(String),
}

/// Injectable OS-keychain backend. Production uses [`KeyringCoreBackend`]
/// (wrapping `keyring-core`); tests inject [`FakeKeyringBackend`]. The seam
/// keeps tests off the user keychain and off `keyring-core`'s process-global
/// default store (which would race under parallel tests).
pub trait KeyringBackend: Send + Sync {
    /// Read the raw stored payload for `(service, provider_id)`, or `Ok(None)`
    /// when no entry exists. `Err(BackendUnavailable)` means the backend could
    /// not be reached.
    fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError>;
    /// Persist `value` under `(service, provider_id)`, replacing any entry.
    fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError>;
    /// Delete the entry for `(service, provider_id)`, if present.
    fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError>;
}

/// One-shot backend factory used by production command/startup orchestration.
///
/// The factory is invoked inside the command core, so native installation
/// cannot be performed early by a caller and then bypassed with an already
/// constructed backend.
#[doc(hidden)]
pub type KeyringBackendFactory = Box<dyn FnOnce() -> Box<dyn KeyringBackend> + Send + 'static>;

/// Factory for the target-native production backend.
#[doc(hidden)]
pub fn native_keyring_backend_factory() -> KeyringBackendFactory {
    Box::new(|| Box::new(KeyringCoreBackend::new()))
}

/// Production backend wrapping `keyring-core` and owning the installed native
/// store for its full lifetime.
pub struct KeyringCoreBackend {
    _native: Option<crate::native_keyring::NativeKeyringGuard>,
    initialization_error: Option<BackendError>,
}

impl KeyringCoreBackend {
    pub fn new() -> Self {
        match crate::native_keyring::install_native_keyring() {
            Ok(guard) => Self {
                _native: Some(guard),
                initialization_error: None,
            },
            Err(error) => Self {
                _native: None,
                initialization_error: Some(error),
            },
        }
    }

    fn ensure_available(&self) -> Result<(), BackendError> {
        match &self.initialization_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

impl Default for KeyringCoreBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyringBackend for KeyringCoreBackend {
    fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
        self.ensure_available()?;
        let entry = keyring_core::Entry::new(service, provider_id).map_err(map_keyring_error)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_keyring_error(error)),
        }
    }

    fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError> {
        self.ensure_available()?;
        let entry = keyring_core::Entry::new(service, provider_id).map_err(map_keyring_error)?;
        entry.set_password(value).map_err(map_keyring_error)
    }

    fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError> {
        self.ensure_available()?;
        let entry = keyring_core::Entry::new(service, provider_id).map_err(map_keyring_error)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_keyring_error(error)),
        }
    }
}

fn map_keyring_error(error: keyring_core::Error) -> BackendError {
    map_keyring_error_for_platform(std::env::consts::OS, error)
}

fn map_keyring_error_for_platform(target_os: &str, error: keyring_core::Error) -> BackendError {
    match error {
        error @ keyring_core::Error::NoDefaultStore => BackendError::Other(error.to_string()),
        keyring_core::Error::NoStorageAccess(reason)
            if target_os == "linux" && secret_service_is_unavailable(&reason.to_string()) =>
        {
            BackendError::BackendUnavailable(reason.to_string())
        }
        keyring_core::Error::NoStorageAccess(reason)
            if target_os == "macos" && macos_keychain_is_unavailable(&reason.to_string()) =>
        {
            BackendError::BackendUnavailable(reason.to_string())
        }
        keyring_core::Error::NoStorageAccess(reason) => BackendError::Other(reason.to_string()),
        keyring_core::Error::PlatformFailure(reason)
            if target_os == "linux" && secret_service_is_unavailable(&reason.to_string()) =>
        {
            BackendError::BackendUnavailable(reason.to_string())
        }
        keyring_core::Error::PlatformFailure(reason)
            if target_os == "macos" && macos_keychain_is_unavailable(&reason.to_string()) =>
        {
            BackendError::BackendUnavailable(reason.to_string())
        }
        other => BackendError::Other(other.to_string()),
    }
}

pub(crate) fn secret_service_is_unavailable(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("serviceunknown")
        || reason.contains("namehasnoowner")
        || reason.contains("connection refused")
        // The native constructor wraps Secret Service's Unavailable error
        // when the session bus has no socket or address.
        || matches!(
            reason.trim(),
            "no secret service provider or dbus session found"
                | "platform failure: no secret service provider or dbus session found"
        )
}

/// macOS hosts without a login keychain (headless CI runners, SSH sessions
/// without an unlocked keychain) report `errSecNotAvailable` (-25291),
/// `errSecNoSuchKeychain` (-25294), or `errSecNoDefaultKeychain` (-25307)
/// from Security.framework. Those mean "no keychain exists in this context",
/// the macOS counterpart of a missing Secret Service, so API-key environment
/// fallback stays permitted. Read-only, permission, and corrupt-keychain
/// failures remain hard errors. The numeric forms match security-framework's
/// Display fallback when the system does not supply a localized message.
pub(crate) fn macos_keychain_is_unavailable(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("no keychain is available")
        || reason.contains("keychain could not be found")
        || reason.contains("default keychain could not be found")
        || reason.contains("error code -25291")
        || reason.contains("error code -25294")
        || reason.contains("error code -25307")
}

/// In-memory keychain backend for tests. Never touches the OS keychain.
/// In-memory keychain backend for tests. Never touches the OS keychain.
///
/// `Clone` shares the underlying entry map (via `Arc`), so two
/// [`KeychainCredentialStore`] instances built over cloned backends share
/// mutable state — used to prove the cross-process mutation lock serializes
/// writers against genuinely shared state.
#[derive(Clone)]
pub struct FakeKeyringBackend {
    entries: Arc<Mutex<HashMap<(String, String), String>>>,
    /// Recorded `(start, end)` critical-section windows of each `set` call, so
    /// a test can assert two writers did not overlap (i.e. the lock serialized
    /// them). Shared across clones.
    set_windows: Arc<Mutex<Vec<(Instant, Instant)>>>,
    /// When true, every operation reports `BackendUnavailable` (simulates a
    /// headless host with no keychain daemon).
    unavailable: bool,
    /// When non-zero, `set` blocks for this long (simulates a slow keychain so
    /// the mutation lock is held long enough to test contention).
    set_delay: Duration,
}

impl FakeKeyringBackend {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            set_windows: Arc::new(Mutex::new(Vec::new())),
            unavailable: false,
            set_delay: Duration::ZERO,
        }
    }

    /// Configure the backend to behave as if no keychain daemon is present.
    pub fn with_unavailable(mut self) -> Self {
        self.unavailable = true;
        self
    }

    /// Hold each `set` call for `delay` so concurrent writers contend on the
    /// mutation lock.
    pub fn with_set_delay(mut self, delay: Duration) -> Self {
        self.set_delay = delay;
        self
    }

    /// Seed a raw (already-encoded or deliberately malformed) payload for
    /// `(service, provider_id)`. Used to inject corrupt/unknown envelopes so
    /// error-handling paths can be exercised without going through the encoder.
    pub fn seed_raw(&self, service: &str, provider_id: &str, raw: &str) {
        self.entries
            .lock()
            .unwrap()
            .insert((service.to_owned(), provider_id.to_owned()), raw.to_owned());
    }

    /// Snapshot of the recorded `set` critical-section windows (start, end),
    /// in call order. Used to assert writers were serialized (no overlap).
    pub fn set_windows(&self) -> Vec<(Instant, Instant)> {
        self.set_windows.lock().unwrap().clone()
    }

    /// Read the raw stored payload for `(service, provider_id)`, for tests that
    /// inspect the persisted envelope without going through the codec.
    pub fn raw_entry(&self, service: &str, provider_id: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .get(&(service.to_owned(), provider_id.to_owned()))
            .cloned()
    }

    /// Seed an already-decoded credential for `(service, provider_id)` by
    /// encoding it through the versioned envelope. Lets a test inject a
    /// concurrent writer's fresh credential into shared backend state without
    /// going through the (locked) store write.
    pub fn seed_credential(&self, service: &str, provider_id: &str, cred: &Credential) {
        self.seed_raw(service, provider_id, &encode_credential(cred));
    }
}

impl Default for FakeKeyringBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyringBackend for FakeKeyringBackend {
    fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
        if self.unavailable {
            return Err(BackendError::BackendUnavailable(
                "no keychain daemon".to_owned(),
            ));
        }
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(service.to_owned(), provider_id.to_owned()))
            .cloned())
    }
    fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError> {
        if self.unavailable {
            return Err(BackendError::BackendUnavailable(
                "no keychain daemon".to_owned(),
            ));
        }
        // Mutation-window tests measure only the protected entry. Marker
        // writes are non-secret metadata and intentionally remain immediate.
        let track_window = service == KEYCHAIN_SERVICE;
        let start = track_window.then(Instant::now);
        if track_window && !self.set_delay.is_zero() {
            std::thread::sleep(self.set_delay);
        }
        self.entries.lock().unwrap().insert(
            (service.to_owned(), provider_id.to_owned()),
            value.to_owned(),
        );
        if let Some(start) = start {
            self.set_windows
                .lock()
                .unwrap()
                .push((start, Instant::now()));
        }
        Ok(())
    }
    fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError> {
        if self.unavailable {
            return Err(BackendError::BackendUnavailable(
                "no keychain daemon".to_owned(),
            ));
        }
        self.entries
            .lock()
            .unwrap()
            .remove(&(service.to_owned(), provider_id.to_owned()));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Versioned envelope codec
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
struct Envelope {
    version: u32,
    kind: String,
    #[serde(flatten)]
    fields: EnvelopeFields,
}

#[derive(serde::Serialize, Default)]
struct EnvelopeFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh: Option<String>,
    /// Unix seconds. Non-secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enterprise_domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_model_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_classifier_model_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scopes: Option<Vec<String>>,
}

impl Zeroize for EnvelopeFields {
    fn zeroize(&mut self) {
        self.api_key.zeroize();
        if let Some(env) = &mut self.env {
            for value in env.values_mut() {
                value.zeroize();
            }
        }
        self.access.zeroize();
        self.refresh.zeroize();
    }
}

impl Drop for EnvelopeFields {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(serde::Deserialize)]
struct EnvelopeHeader {
    version: u32,
    kind: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiKeyEnvelopeV1 {
    version: u32,
    kind: String,
    api_key: String,
}

impl Zeroize for ApiKeyEnvelopeV1 {
    fn zeroize(&mut self) {
        self.api_key.zeroize();
    }
}

impl Drop for ApiKeyEnvelopeV1 {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiKeyEnvelopeV2 {
    version: u32,
    kind: String,
    #[serde(default, deserialize_with = "optional_present_string")]
    api_key: Option<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
}

fn optional_present_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    <String as serde::Deserialize>::deserialize(deserializer).map(Some)
}

impl Zeroize for ApiKeyEnvelopeV2 {
    fn zeroize(&mut self) {
        self.api_key.zeroize();
        for value in self.env.values_mut() {
            value.zeroize();
        }
    }
}

impl Drop for ApiKeyEnvelopeV2 {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthEnvelopeV1 {
    version: u32,
    kind: String,
    access: String,
    refresh: String,
    expires_at: Option<i64>,
    base_url: Option<String>,
    account_id: Option<String>,
    client_id: Option<String>,
    enterprise_domain: Option<String>,
    available_model_ids: Option<Vec<String>>,
    available_classifier_model_ids: Option<Vec<String>>,
    scopes: Option<Vec<String>>,
}

impl Zeroize for OAuthEnvelopeV1 {
    fn zeroize(&mut self) {
        self.access.zeroize();
        self.refresh.zeroize();
    }
}

impl Drop for OAuthEnvelopeV1 {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialKind {
    ApiKey,
    OAuthToken,
}

impl From<CredentialKind> for StoredCredentialKind {
    fn from(kind: CredentialKind) -> Self {
        match kind {
            CredentialKind::ApiKey => Self::ApiKey,
            CredentialKind::OAuthToken => Self::OAuthToken,
        }
    }
}

impl CredentialKind {
    fn for_credential(credential: &Credential) -> Self {
        match credential {
            Credential::ApiKey(_) => Self::ApiKey,
            Credential::OAuthToken { .. } => Self::OAuthToken,
        }
    }

    fn marker(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::OAuthToken => "oauth_token",
        }
    }

    fn parse_marker(marker: &str, provider_id: &str) -> Result<Self, CredentialStoreError> {
        match marker {
            "api_key" => Ok(Self::ApiKey),
            "oauth_token" => Ok(Self::OAuthToken),
            _ => Err(CredentialStoreError::CorruptMarker {
                provider: provider_id.to_owned(),
            }),
        }
    }
}

fn secret_string(value: impl Into<String>) -> SecretString {
    // secrecy 0.10 SecretString::new takes `Box<str>`.
    SecretString::new(value.into().into_boxed_str())
}

/// Encode API-key credentials as v2 and OAuth credentials as v1 envelopes.
///
/// The serialized envelope contains live access/refresh tokens, so it is
/// returned in a [`Zeroizing`] buffer that wipes its bytes on drop
/// (defense-in-depth: the `secrecy::SecretString` fields on [`Credential`]
/// already zeroize, but this derived JSON `String` otherwise would not).
fn encode_credential(cred: &Credential) -> Zeroizing<String> {
    let (version, kind, fields) = match cred {
        Credential::ApiKey(key) => (
            2,
            "api_key",
            EnvelopeFields {
                api_key: key.key().map(|key| key.expose_secret().to_owned()),
                env: Some(
                    key.env()
                        .iter()
                        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
                        .collect(),
                ),
                access: None,
                refresh: None,
                expires_at: None,
                base_url: None,
                account_id: None,
                client_id: None,
                enterprise_domain: None,
                available_model_ids: None,
                available_classifier_model_ids: None,
                scopes: None,
            },
        ),
        Credential::OAuthToken {
            access,
            refresh,
            expires_at,
            base_url,
            account_id,
            client_id,
            enterprise_domain,
            available_model_ids,
            available_classifier_model_ids,
            scopes,
        } => (
            ENVELOPE_VERSION,
            "oauth",
            EnvelopeFields {
                api_key: None,
                env: None,
                access: Some(access.expose_secret().to_owned()),
                refresh: Some(refresh.expose_secret().to_owned()),
                expires_at: expires_at.map(|t| t.unix_timestamp()),
                base_url: base_url.clone(),
                account_id: account_id.clone(),
                client_id: client_id.clone(),
                enterprise_domain: enterprise_domain.clone(),
                available_model_ids: available_model_ids.clone(),
                available_classifier_model_ids: available_classifier_model_ids.as_deref().cloned(),
                scopes: scopes.clone(),
            },
        ),
    };
    let envelope = Envelope {
        version,
        kind: kind.to_owned(),
        fields,
    };
    Zeroizing::new(serde_json::to_string(&envelope).expect("credential envelope serializes"))
}

/// Decode strict legacy v1 or scoped API-key v2 envelopes into a [`Credential`].
///
/// Malformed JSON, an unknown version, or an unknown kind each yield a distinct
/// [`CredentialStoreError`] and are never collapsed into absence or env
/// fallback.
fn decode_credential(raw: &str, provider_id: &str) -> Result<Credential, CredentialStoreError> {
    let header: EnvelopeHeader =
        serde_json::from_str(raw).map_err(|_| CredentialStoreError::MalformedEnvelope {
            provider: provider_id.to_owned(),
            reason: "credential envelope does not match the expected schema".to_owned(),
        })?;
    if header.version != ENVELOPE_VERSION && header.version != 2 {
        return Err(CredentialStoreError::UnknownEnvelope {
            provider: provider_id.to_owned(),
            version: Some(header.version),
            field: UnknownEnvelopeField::Version,
        });
    }
    match header.kind.as_str() {
        "api_key" if header.version == 2 => {
            let mut envelope: ApiKeyEnvelopeV2 =
                serde_json::from_str(raw).map_err(|_| CredentialStoreError::MalformedEnvelope {
                    provider: provider_id.to_owned(),
                    reason: "api_key credential envelope does not match the expected schema"
                        .to_owned(),
                })?;
            debug_assert_eq!(envelope.version, 2);
            debug_assert_eq!(envelope.kind, "api_key");
            let key = envelope.api_key.take().map(secret_string);
            let env = std::mem::take(&mut envelope.env)
                .into_iter()
                .map(|(name, value)| (name, secret_string(value)))
                .collect();
            Ok(Credential::ApiKey(opi_ai::ApiKeyCredential::new(key, env)))
        }
        "api_key" => {
            let mut envelope: ApiKeyEnvelopeV1 =
                serde_json::from_str(raw).map_err(|_| CredentialStoreError::MalformedEnvelope {
                    provider: provider_id.to_owned(),
                    reason: "api_key credential envelope does not match the expected schema"
                        .to_owned(),
                })?;
            debug_assert_eq!(envelope.version, ENVELOPE_VERSION);
            debug_assert_eq!(envelope.kind, "api_key");
            let api_key = std::mem::take(&mut envelope.api_key);
            Ok(Credential::ApiKey(secret_string(api_key).into()))
        }
        "oauth" if header.version == ENVELOPE_VERSION => {
            let mut envelope: OAuthEnvelopeV1 =
                serde_json::from_str(raw).map_err(|_| CredentialStoreError::MalformedEnvelope {
                    provider: provider_id.to_owned(),
                    reason: "oauth credential envelope does not match the expected schema"
                        .to_owned(),
                })?;
            debug_assert_eq!(envelope.version, ENVELOPE_VERSION);
            debug_assert_eq!(envelope.kind, "oauth");
            let expires_at = match envelope.expires_at {
                Some(secs) => Some(time::OffsetDateTime::from_unix_timestamp(secs).map_err(
                    |error| CredentialStoreError::MalformedEnvelope {
                        provider: provider_id.to_owned(),
                        reason: format!("invalid expires_at: {error}"),
                    },
                )?),
                None => None,
            };
            let access = std::mem::take(&mut envelope.access);
            let refresh = std::mem::take(&mut envelope.refresh);
            let base_url = envelope.base_url.take();
            let account_id = envelope.account_id.take();
            Ok(Credential::OAuthToken {
                access: secret_string(access),
                refresh: secret_string(refresh),
                expires_at,
                base_url,
                account_id,
                client_id: envelope.client_id.take(),
                enterprise_domain: envelope.enterprise_domain.take(),
                available_model_ids: envelope.available_model_ids.take(),
                available_classifier_model_ids: envelope
                    .available_classifier_model_ids
                    .take()
                    .map(Arc::new),
                scopes: envelope.scopes.take(),
            })
        }
        "oauth" => Err(CredentialStoreError::UnknownEnvelope {
            provider: provider_id.to_owned(),
            version: Some(header.version),
            field: UnknownEnvelopeField::Version,
        }),
        _ => Err(CredentialStoreError::UnknownEnvelope {
            provider: provider_id.to_owned(),
            version: Some(header.version),
            field: UnknownEnvelopeField::Kind,
        }),
    }
}

// ---------------------------------------------------------------------------
// Cross-process mutation lock
// ---------------------------------------------------------------------------

/// `fs4` advisory lock coordinator. The lock file holds no secret.
pub(crate) struct LockCoordinator {
    lock_path: PathBuf,
    timeout: Duration,
    poll_interval: Duration,
}

/// RAII guard: dropping releases the lock (the OS releases when the file
/// handle closes; `unlock` is best-effort and immediate).
pub(crate) struct LockGuard {
    _file: tokio::fs::File,
}

impl LockCoordinator {
    pub(crate) fn with_timeout(user_config_dir: PathBuf, timeout: Duration) -> Self {
        Self {
            // user_config_dir already ends in `opi`; the spec's literal
            // "<user_config_dir>/opi/credential.lock" would double the `opi`
            // segment. The single-segment path matches the redaction-test
            // language ("opi/credential.lock").
            lock_path: user_config_dir.join("credential.lock"),
            timeout,
            poll_interval: Duration::from_millis(25),
        }
    }

    fn directory(&self) -> &Path {
        self.lock_path.parent().expect("credential lock directory")
    }

    /// Acquire the exclusive lock, bounding the wait by `timeout`. On
    /// contention past the timeout, returns a backend error carrying a
    /// redacted reason (no secret).
    pub(crate) async fn acquire(&self) -> Result<LockGuard, CredentialStoreError> {
        if let Some(parent) = self.lock_path.parent() {
            // Best-effort: the user config dir usually exists already.
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)
            .await
            .map_err(|error| CredentialStoreError::Backend {
                provider: "*".to_owned(),
                reason: format!("credential lock open failed: {error}"),
            })?;
        use fs4::tokio::AsyncFileExt;
        // fs4's tokio `lock` is a blocking syscall (not a future), so a bounded
        // wait uses non-blocking `try_lock` plus sleep.
        let deadline = Instant::now() + self.timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(LockGuard { _file: file }),
                Err(fs4::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(CredentialStoreError::Backend {
                            provider: "*".to_owned(),
                            reason: "credential lock contention timeout".to_owned(),
                        });
                    }
                    tokio::time::sleep(self.poll_interval).await;
                }
                Err(error) => {
                    return Err(CredentialStoreError::Backend {
                        provider: "*".to_owned(),
                        reason: format!("credential lock acquire failed: {error}"),
                    });
                }
            }
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        use fs4::tokio::AsyncFileExt;
        // Best-effort immediate release; the OS also releases on handle close.
        let _ = self._file.unlock();
    }
}

// ---------------------------------------------------------------------------
// KeychainCredentialStore — concrete CredentialStore
// ---------------------------------------------------------------------------

/// Backend+service core shared by detached mutation slots. Owns the
/// marker/protected-entry invariants; all methods run without the mutation
/// lock (callers provide exclusion through the store's lock and queue).
struct KeychainCore {
    backend: std::sync::Arc<dyn KeyringBackend>,
    service: String,
    radius_entry: Option<String>,
}

impl KeychainCore {
    fn entry_id<'a>(&'a self, provider_id: &'a str) -> &'a str {
        if provider_id == "radius" {
            self.radius_entry.as_deref().unwrap_or(provider_id)
        } else {
            provider_id
        }
    }

    async fn on_io_thread<T: Send + 'static>(
        self: &Arc<Self>,
        operation: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> T {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return operation(self);
        };
        let core = Arc::clone(self);
        runtime
            .spawn_blocking(move || operation(&core))
            .await
            .unwrap_or_else(|_| panic!("credential keychain worker did not finish"))
    }

    fn backend_err(&self, provider_id: &str, error: BackendError) -> CredentialStoreError {
        match error {
            BackendError::BackendUnavailable(reason) => CredentialStoreError::BackendUnavailable {
                provider: provider_id.to_owned(),
                reason,
            },
            BackendError::Other(reason) => CredentialStoreError::Backend {
                provider: provider_id.to_owned(),
                reason,
            },
        }
    }

    /// Read the sole credential presence/kind metadata source. The marker is
    /// non-secret, but its raw value is still never retained in an error.
    fn read_marker_kind(
        &self,
        provider_id: &str,
    ) -> Result<Option<CredentialKind>, CredentialStoreError> {
        match self
            .backend
            .get(KEYCHAIN_PRESENCE_SERVICE, self.entry_id(provider_id))
        {
            Ok(Some(marker)) => Ok(Some(CredentialKind::parse_marker(&marker, provider_id)?)),
            Ok(None) => Ok(None),
            Err(error) => Err(self.backend_err(provider_id, error)),
        }
    }

    async fn probe_kind(
        self: &Arc<Self>,
        provider_id: &str,
    ) -> Result<Option<CredentialKind>, CredentialStoreError> {
        let provider_id = provider_id.to_owned();
        self.on_io_thread(move |core| core.read_marker_kind(&provider_id))
            .await
    }

    /// Read the protected entry without any lock.
    fn read_unlocked(&self, provider_id: &str) -> Result<Option<Credential>, CredentialStoreError> {
        match self.backend.get(&self.service, self.entry_id(provider_id)) {
            Ok(Some(raw)) => Ok(Some(decode_credential(&raw, provider_id)?)),
            Ok(None) => Ok(None),
            Err(error) => Err(self.backend_err(provider_id, error)),
        }
    }

    /// Read marker then protected entry and require both entries to describe
    /// the same credential kind. Marker absence is authoritative absence;
    /// marker-only and mixed-kind transitions fail closed.
    fn read_consistent_unlocked(
        &self,
        provider_id: &str,
    ) -> Result<Option<Credential>, CredentialStoreError> {
        self.read_marked_unlocked(provider_id, self.read_marker_kind(provider_id)?)
    }

    fn read_marked_unlocked(
        &self,
        provider_id: &str,
        expected_kind: Option<CredentialKind>,
    ) -> Result<Option<Credential>, CredentialStoreError> {
        let Some(expected_kind) = expected_kind else {
            return Ok(None);
        };
        let Some(credential) = self.read_unlocked(provider_id)? else {
            return Err(CredentialStoreError::CorruptMarker {
                provider: provider_id.to_owned(),
            });
        };
        let actual_kind = CredentialKind::for_credential(&credential);
        if actual_kind != expected_kind {
            return Err(CredentialStoreError::UnexpectedCredentialKind {
                provider: provider_id.to_owned(),
                expected: expected_kind.marker(),
                actual: actual_kind.marker(),
            });
        }
        Ok(Some(credential))
    }

    /// Write marker then protected entry without any lock.
    fn write_unlocked(
        &self,
        provider_id: &str,
        cred: &Credential,
    ) -> Result<(), CredentialStoreError> {
        self.write_marker_unlocked(provider_id, cred)?;
        self.write_protected_unlocked(provider_id, cred)
    }

    fn write_marker_unlocked(
        &self,
        provider_id: &str,
        cred: &Credential,
    ) -> Result<(), CredentialStoreError> {
        let marker = CredentialKind::for_credential(cred).marker();
        self.backend
            .set(
                KEYCHAIN_PRESENCE_SERVICE,
                self.entry_id(provider_id),
                marker,
            )
            .map_err(|error| self.backend_err(provider_id, error))
    }

    fn write_protected_unlocked(
        &self,
        provider_id: &str,
        cred: &Credential,
    ) -> Result<(), CredentialStoreError> {
        let raw = encode_credential(cred);
        self.backend
            .set(&self.service, self.entry_id(provider_id), &raw)
            .map_err(|error| self.backend_err(provider_id, error))
    }

    fn adopt_pi_account_unlocked(
        &self,
        directory: &Path,
        profile: &PiProfile,
        account: PiAccount,
    ) -> Result<MutationApplied, CredentialStoreError> {
        let provider = account.provider();
        let state_error = |error| pi_account_state_error(account, error);
        if Adoption::read(directory, account)
            .map_err(state_error)?
            .is_some()
        {
            return Ok(MutationApplied::Keep);
        }
        let backend_unavailable = match self.read_marker_kind(provider) {
            Ok(Some(_)) => return Ok(MutationApplied::Keep),
            Ok(None) => None,
            Err(error @ CredentialStoreError::BackendUnavailable { .. }) => Some(error),
            Err(error) => return Err(error),
        };
        let Some(credential) = profile.credential(account).map_err(state_error)? else {
            return Ok(MutationApplied::Keep);
        };
        if let Some(error) = backend_unavailable {
            return Err(error);
        }
        let adoption = Adoption::imported(profile, account);
        // An import starts from an absent entry. Publish its presence only
        // after the protected write so a failed first import can be retried.
        self.write_protected_unlocked(provider, &credential)?;
        self.write_marker_unlocked(provider, &credential)?;
        adoption.write(directory, account).map_err(state_error)?;
        Ok(MutationApplied::Write)
    }

    /// Delete protected entry then marker without any lock.
    fn delete_unlocked(&self, provider_id: &str) -> Result<(), CredentialStoreError> {
        let entry = self.entry_id(provider_id);
        self.backend
            .delete(&self.service, entry)
            .map_err(|error| self.backend_err(provider_id, error))?;
        self.backend
            .delete(KEYCHAIN_PRESENCE_SERVICE, entry)
            .map_err(|error| self.backend_err(provider_id, error))
    }

    /// Secret-free presence/kind probe from the marker alone.
    fn probe_metadata<'a>(
        self: &'a Arc<Self>,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, CredentialMetadataProbe> {
        let label = format!("keychain {}:{}", self.service, provider_id);
        Box::pin(async move {
            match self.probe_kind(provider_id).await {
                Ok(Some(kind)) => CredentialMetadataProbe {
                    source: CredentialSource::Present { label },
                    kind: Some(kind.into()),
                    failure: None,
                },
                Ok(None) => CredentialMetadataProbe {
                    source: CredentialSource::Absent,
                    kind: None,
                    failure: None,
                },
                Err(CredentialStoreError::BackendUnavailable { reason, .. }) => {
                    CredentialMetadataProbe {
                        source: CredentialSource::BackendUnavailable { reason },
                        kind: None,
                        failure: Some(CredentialProbeFailure::BackendUnavailable),
                    }
                }
                Err(CredentialStoreError::Backend { reason, .. }) => CredentialMetadataProbe {
                    source: CredentialSource::BackendUnavailable { reason },
                    kind: None,
                    failure: Some(CredentialProbeFailure::Operational),
                },
                Err(CredentialStoreError::CorruptMarker { .. }) => CredentialMetadataProbe {
                    source: CredentialSource::BackendUnavailable {
                        reason: "credential marker is corrupt".to_owned(),
                    },
                    kind: None,
                    failure: Some(CredentialProbeFailure::CorruptMarker),
                },
                Err(_) => CredentialMetadataProbe {
                    source: CredentialSource::BackendUnavailable {
                        reason: "credential marker probe failed".to_owned(),
                    },
                    kind: None,
                    failure: Some(CredentialProbeFailure::Operational),
                },
            }
        })
    }
}

/// Slot view over the shared core: re-reads the current entry under the
/// slot's held lock.
struct KeychainSlotView {
    core: std::sync::Arc<KeychainCore>,
    provider_id: String,
    lock: Arc<LockGuard>,
}

impl MutationSlotView for KeychainSlotView {
    fn read_current<'a>(
        &'a self,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        Box::pin(async move {
            let provider_id = self.provider_id.clone();
            let lock = Arc::clone(&self.lock);
            self.core
                .on_io_thread(move |core| {
                    let _lock = lock;
                    core.read_consistent_unlocked(&provider_id)
                })
                .await
        })
    }
}

/// OS-keychain-backed [`CredentialStore`] (P20-STORE / task 20.22). Wraps an
/// injected [`KeyringBackend`] (production: [`KeyringCoreBackend`]; tests:
/// [`FakeKeyringBackend`]), serializes entries as a versioned JSON envelope
/// keyed by provider id under service [`KEYCHAIN_SERVICE`], and owns every
/// mutation through an [`MutationQueue`]: login/logout/replace/refresh
/// serialize in per-provider FIFO order, a started mutation survives waiter
/// cancellation while the host runtime lives, and each mutation settles into
/// a non-secret receipt. Slots hold the cross-process `fs4` lock across
/// their full read-modify-write, preserving the host locking policy.
pub struct KeychainCredentialStore {
    core: std::sync::Arc<KeychainCore>,
    lock: std::sync::Arc<LockCoordinator>,
    queue: Arc<MutationQueue>,
}

/// Credential modifications admitted by one active product runtime.
#[derive(Clone)]
pub(crate) struct CredentialWriteScope {
    queue: Arc<MutationQueue>,
    pending: Arc<Mutex<Vec<Shared<MutationHandle>>>>,
}

impl CredentialWriteScope {
    pub(crate) async fn settle(self) {
        let pending = self.pending.lock().unwrap().clone();
        // The store records each outcome. Exit only waits for settlement.
        join_all(pending).await;
    }
}

tokio::task_local! {
    static CREDENTIAL_WRITES: CredentialWriteScope;
}

/// Product routes stay installed across TUI replacement. Each auth call
/// captures the active scope before resolving, even when the store is shared.
#[derive(Clone)]
pub(crate) struct SessionCredentialWrites(Arc<Mutex<CredentialWriteScope>>);

impl SessionCredentialWrites {
    pub(crate) fn new(store: &KeychainCredentialStore) -> Self {
        Self(Arc::new(Mutex::new(CredentialWriteScope {
            queue: store.queue.clone(),
            pending: Arc::default(),
        })))
    }

    pub(crate) fn current(&self) -> CredentialWriteScope {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn replace(&self) {
        self.0.lock().unwrap().pending = Arc::default();
    }

    pub(crate) fn wrap(&self, inner: Arc<dyn AuthResolver>) -> Arc<dyn AuthResolver> {
        Arc::new(SessionAuthResolver {
            inner,
            writes: self.clone(),
        })
    }
}

struct SessionAuthResolver {
    inner: Arc<dyn AuthResolver>,
    writes: SessionCredentialWrites,
}

impl AuthResolver for SessionAuthResolver {
    fn check_configuration(&self) -> Option<BoxAuthFuture<'_, Result<bool, ProviderError>>> {
        self.inner.check_configuration()
    }

    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(
            CREDENTIAL_WRITES.scope(self.writes.current(), async { self.inner.resolve().await }),
        )
    }

    fn resolve_for_endpoint<'a>(
        &'a self,
        model_base_url: Option<&'a str>,
    ) -> BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        Box::pin(CREDENTIAL_WRITES.scope(self.writes.current(), async move {
            self.inner.resolve_for_endpoint(model_base_url).await
        }))
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        env: &'a AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(CREDENTIAL_WRITES.scope(self.writes.current(), async move {
            self.inner.resolve_scoped_chat(model, env).await
        }))
    }

    fn resolve_chat_lookup<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        options: ChatAuthOptions<'a>,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(CREDENTIAL_WRITES.scope(self.writes.current(), async move {
            self.inner.resolve_chat_lookup(model, options).await
        }))
    }
}

/// Map a primitive write/delete receipt back to the original result shape:
/// applied outcomes succeed, failures propagate their typed store error,
/// unknown outcomes surface as typed backend errors (never silent success).
fn receipt_to_store_result(
    receipt: opi_ai::mutation::MutationReceipt,
) -> Result<(), CredentialStoreError> {
    match receipt.outcome {
        MutationOutcome::Written { .. }
        | MutationOutcome::Deleted { .. }
        | MutationOutcome::Unchanged { .. } => Ok(()),
        MutationOutcome::Failed { ref error } => match &**error {
            MutationError::Store(store_error) => Err(store_error.clone()),
            _ => Err(CredentialStoreError::Backend {
                provider: receipt.provider_id,
                reason: "mutation failed".to_owned(),
            }),
        },
        MutationOutcome::Unknown { detail } => Err(CredentialStoreError::Backend {
            provider: receipt.provider_id,
            reason: format!("mutation outcome unknown: {detail}"),
        }),
    }
}

fn mutation_lost_error(provider_id: &str) -> CredentialStoreError {
    CredentialStoreError::Backend {
        provider: provider_id.to_owned(),
        reason: "mutation worker lost before ACK".to_owned(),
    }
}

fn pi_account_state_error(account: PiAccount, _: std::io::Error) -> CredentialStoreError {
    CredentialStoreError::Backend {
        provider: account.provider().to_owned(),
        reason: "could not read or save the Pi account adoption state".into(),
    }
}

impl KeychainCredentialStore {
    /// Construct a store over `backend`, coordinating mutations with a lock at
    /// `user_config_dir/credential.lock`.
    pub fn new(backend: Box<dyn KeyringBackend>, user_config_dir: PathBuf) -> Self {
        Self::with_lock_timeout(backend, user_config_dir, Duration::from_secs(5))
    }

    /// Same as [`Self::new`] but with a custom mutation-lock timeout. Tests use
    /// a short timeout to exercise contention deterministically.
    pub fn with_lock_timeout(
        backend: Box<dyn KeyringBackend>,
        user_config_dir: PathBuf,
        lock_timeout: Duration,
    ) -> Self {
        Self {
            core: std::sync::Arc::new(KeychainCore {
                backend: std::sync::Arc::from(backend),
                service: KEYCHAIN_SERVICE.to_owned(),
                radius_entry: None,
            }),
            lock: std::sync::Arc::new(LockCoordinator::with_timeout(user_config_dir, lock_timeout)),
            queue: Arc::new(MutationQueue::new()),
        }
    }

    pub(crate) fn with_radius_entry(mut self, radius_entry: String) -> Self {
        Arc::get_mut(&mut self.core)
            .expect("configure the Radius keychain entry before sharing the store")
            .radius_entry = Some(radius_entry);
        self
    }

    /// Permit env-only discovery when no keychain backend can read the marker.
    /// If the marker was found, an unreadable protected entry remains an error.
    pub(crate) async fn read_copilot_account(
        &self,
    ) -> Result<Option<Credential>, CredentialStoreError> {
        self.core
            .on_io_thread(|core| match core.read_marker_kind(COPILOT) {
                Ok(kind) => core.read_marked_unlocked(COPILOT, kind),
                Err(CredentialStoreError::BackendUnavailable { .. }) => Ok(None),
                Err(error) => Err(error),
            })
            .await
    }

    /// Adopt one Pi account with the same ownership as other keychain
    /// writes. Existing opi entries, including marker-only failures, win.
    pub(crate) async fn adopt_pi_account(
        &self,
        profile: &PiProfile,
        account: PiAccount,
    ) -> Result<(), CredentialStoreError> {
        if !profile.directory.is_dir() {
            return Ok(());
        }
        let provider = account.provider();
        let core = self.core.clone();
        let lock = self.lock.clone();
        let profile = profile.clone();
        let handle = self.queue.submit(
            provider,
            Box::new(move || {
                Box::pin(async move {
                    let guard = lock.acquire().await.map_err(MutationError::from)?;
                    core.on_io_thread(move |core| {
                        let _guard = guard;
                        core.adopt_pi_account_unlocked(lock.directory(), &profile, account)
                    })
                    .await
                    .map_err(MutationError::from)
                })
            }),
        );
        receipt_to_store_result(handle.await.map_err(|_| mutation_lost_error(provider))?)
    }

    /// Enqueue one serialized mutation under the cross-process lock.
    /// Updates strictly read the current entry before invoking the callback;
    /// unconditional replacements/deletions bypass that read so corrupt
    /// entries remain repairable. Apply the decision under the same lock.
    /// Detached — dropping the returned
    /// handle cancels only the wait, never a started mutation.
    fn submit_mutation(&self, provider_id: &str, op: CredentialMutationOp) -> MutationHandle {
        let core = self.core.clone();
        let lock = self.lock.clone();
        let provider = provider_id.to_owned();
        self.queue.submit(
            provider_id,
            Box::new(move || {
                let core = core;
                let lock = lock;
                let provider = provider;
                let op = op;
                Box::pin(async move {
                    let guard = Arc::new(lock.acquire().await.map_err(MutationError::from)?);
                    let decision = match op {
                        CredentialMutationOp::Write(cred) => MutationDecision::Write(cred),
                        CredentialMutationOp::Delete => MutationDecision::Delete,
                        CredentialMutationOp::Update(op) => {
                            let view = KeychainSlotView {
                                core: core.clone(),
                                provider_id: provider.clone(),
                                lock: Arc::clone(&guard),
                            };
                            let current = view.read_current().await.map_err(MutationError::from)?;
                            op(&view, current.as_ref()).await?
                        }
                    };
                    match decision {
                        MutationDecision::Write(cred) => {
                            core.on_io_thread(move |core| {
                                let _guard = guard;
                                core.write_unlocked(&provider, &cred)
                            })
                            .await
                            .map_err(MutationError::from)?;
                            Ok(MutationApplied::Write)
                        }
                        MutationDecision::Keep => Ok(MutationApplied::Keep),
                        MutationDecision::Delete => {
                            core.on_io_thread(move |core| {
                                let _guard = guard;
                                // Record explicit logout while holding
                                // the same lock as Pi account adoption.
                                if let Some(account) = PiAccount::for_provider(&provider) {
                                    Adoption::LoggedOut
                                        .write(lock.directory(), account)
                                        .map_err(|error| pi_account_state_error(account, error))?;
                                }
                                core.delete_unlocked(&provider)
                            })
                            .await
                            .map_err(MutationError::from)?;
                            Ok(MutationApplied::Delete)
                        }
                    }
                })
            }),
        )
    }

    /// Enqueue one unconditional serialized write (the public
    /// `CredentialStore::write` primitive).
    fn submit_write(&self, provider_id: &str, cred: &Credential) -> MutationHandle {
        self.submit_mutation(provider_id, CredentialMutationOp::Write(cred.clone()))
    }

    /// Enqueue one unconditional serialized delete (the public
    /// `CredentialStore::delete` primitive).
    fn submit_delete(&self, provider_id: &str) -> MutationHandle {
        self.submit_mutation(provider_id, CredentialMutationOp::Delete)
    }
}

pub(crate) async fn keychain_store_from_factory(
    user_config_dir: PathBuf,
    backend_factory: KeyringBackendFactory,
) -> KeychainCredentialStore {
    // The native keyring backend eagerly connects to the platform secret store.
    // On Linux that is the Secret Service via zbus, whose blocking adapter
    // (`zbus::utils::block_on`) spins up a nested tokio runtime to drive the
    // D-Bus connection. Constructing it from a runtime worker would nest
    // runtimes and panic ("Cannot start a runtime from within a runtime"), so
    // build the store on a `spawn_blocking` thread, which carries no runtime
    // context. The blocking-pool thread is the established tokio pattern for a
    // sync backend that itself owns a runtime.
    tokio::task::spawn_blocking(move || {
        KeychainCredentialStore::new(backend_factory(), user_config_dir)
    })
    .await
    .expect("keyring store construction thread")
}

impl CredentialStore for KeychainCredentialStore {
    fn read<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        let provider_id = provider_id.to_owned();
        Box::pin(async move {
            self.core
                .on_io_thread(move |core| core.read_consistent_unlocked(&provider_id))
                .await
        })
    }

    fn write<'a>(
        &'a self,
        provider_id: &'a str,
        cred: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        // Eager admission: serialized with every other mutation on this
        // store (including rotations) at call time, acquiring the
        // cross-process lock inside the slot. The returned future is only
        // the wait for the ACK.
        let handle = self.submit_write(provider_id, cred);
        Box::pin(async move {
            let receipt = handle.await.map_err(|_| mutation_lost_error(provider_id))?;
            receipt_to_store_result(receipt)
        })
    }

    fn delete<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        let handle = self.submit_delete(provider_id);
        Box::pin(async move {
            let receipt = handle.await.map_err(|_| mutation_lost_error(provider_id))?;
            receipt_to_store_result(receipt)
        })
    }

    fn probe<'a>(&'a self, provider_id: &'a str) -> BoxAuthFuture<'a, CredentialSource> {
        Box::pin(async move { self.core.probe_metadata(provider_id).await.source })
    }

    fn modify<'a>(
        &'a self,
        provider_id: &'a str,
        op: CredentialMutationOp,
    ) -> BoxAuthFuture<'a, Result<opi_ai::mutation::MutationReceipt, CredentialStoreError>> {
        // Eager admission (synchronous at call time).
        let scope = CREDENTIAL_WRITES
            .try_with(|scope| Arc::ptr_eq(&self.queue, &scope.queue).then(|| scope.clone()))
            .ok()
            .flatten();
        if let Some(scope) = scope {
            let mut pending = scope.pending.lock().unwrap();
            // An ACK can be ready even if its original waiter was cancelled.
            pending.retain(|write| write.clone().now_or_never().is_none());
            // Keep an ACK observer after the auth caller is cancelled. The
            // shared store still owns execution and serialization.
            let write = self.submit_mutation(provider_id, op).shared();
            pending.push(write.clone());
            return Box::pin(
                async move { write.await.map_err(|_| mutation_lost_error(provider_id)) },
            );
        }
        let handle = self.submit_mutation(provider_id, op);
        Box::pin(async move { handle.await.map_err(|_| mutation_lost_error(provider_id)) })
    }

    fn mutation_barrier(&self) -> opi_ai::mutation::MutationBarrier {
        self.queue.barrier()
    }

    fn mutation_queue(&self) -> Option<Arc<MutationQueue>> {
        Some(self.queue.clone())
    }
}

impl CredentialMetadataStore for KeychainCredentialStore {
    fn probe_metadata<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, CredentialMetadataProbe> {
        self.core.probe_metadata(provider_id)
    }
}

// ---------------------------------------------------------------------------
// Credential resolver (keychain-first, env fallback for API keys)
// ---------------------------------------------------------------------------

/// Environment-variable lookup closure. Production reads `std::env::var`;
/// tests inject a controlled map so they never race on process env.
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Where a resolved API key came from.
#[derive(Debug, Clone)]
pub enum ApiKeySource {
    /// Read from the OS keychain.
    Store,
    /// Read from an environment variable. `backend_unavailable` records that
    /// the keychain backend was unreachable (headless / no daemon), so callers
    /// can emit the backend-unavailable fallback diagnostic.
    Env {
        env_var: String,
        backend_unavailable: bool,
    },
}

/// A resolved API key + its non-secret source.
pub struct ResolvedApiKey {
    /// The secret key value. Expose only at the concrete-provider HTTP
    /// boundary.
    pub value: SecretString,
    /// Non-secret source label for diagnostics.
    pub source: ApiKeySource,
}

impl ResolvedApiKey {
    /// Non-secret source and allowed-fallback facts for evidence and route
    /// preparation. The credential value is never included.
    pub fn provenance(&self) -> AuthProvenance {
        match &self.source {
            ApiKeySource::Store => AuthProvenance {
                source: AuthProvenanceSource::CredentialStore {
                    kind: "os-keychain".to_owned(),
                },
                fallback: AuthFallback::NotAttempted,
            },
            ApiKeySource::Env {
                env_var,
                backend_unavailable,
            } => {
                let environment = AuthProvenanceSource::Environment {
                    name: env_var.clone(),
                };
                AuthProvenance {
                    source: environment.clone(),
                    fallback: AuthFallback::Used {
                        from: AuthProvenanceSource::CredentialStore {
                            kind: "os-keychain".to_owned(),
                        },
                        to: environment,
                        reason: if *backend_unavailable {
                            "credential_store_unavailable"
                        } else {
                            "credential_absent"
                        }
                        .to_owned(),
                    },
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Canonical account reference migration (task 20.34)
// ---------------------------------------------------------------------------

/// Legacy credential account keys and their canonical provider ids.
pub const LEGACY_ACCOUNT_REFS: [(&str, &str); 3] = [
    ("gemini", "google"),
    ("vertex", "google-vertex"),
    ("bedrock", "amazon-bedrock"),
];

/// Where a canonical provider id's stored account reference resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountReference {
    /// The canonical key is the only relevant answer: no migration pair, or
    /// only the canonical entry exists.
    Canonical,
    /// Only the legacy key holds an entry; lookups fall back to it without
    /// copying anything.
    Legacy { key: String },
    /// Both keys hold entries: switching requires an explicit decision.
    Conflict { canonical: String, legacy: String },
    /// Neither key holds an entry (migration pair only).
    Absent,
}

/// Typed failure of an explicit account switch.
#[derive(Debug, thiserror::Error)]
pub enum AccountReferenceError {
    /// Both keys hold entries; the switch never overwrites an account.
    #[error(
        "both `{canonical}` and `{legacy}` have stored accounts; resolve the conflict manually (a switch never overwrites)"
    )]
    Conflict { canonical: String, legacy: String },
    /// A store probe or copy failed.
    #[error(transparent)]
    Store(#[from] CredentialStoreError),
}

/// Outcome of an explicit legacy→canonical account switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountSwitchOutcome {
    /// The legacy entry moved to the canonical key.
    Switched,
    /// Nothing to switch (already migrated or never stored): a reentrant
    /// no-op.
    NothingToSwitch,
}

struct CopiedAccount {
    marker: String,
    payload: Zeroizing<String>,
}

impl AccountReferenceError {
    fn mutation_error(&self) -> MutationError {
        match self {
            Self::Store(error) => MutationError::Store(error.clone()),
            Self::Conflict { .. } => MutationError::Operation(ProviderError::Config(
                opi_ai::provider::ProviderErrorSummary::sanitized(
                    "credential account migration conflict",
                ),
            )),
        }
    }
}

impl KeychainCore {
    fn account_parts(
        &self,
        provider: &str,
    ) -> Result<(Option<String>, Option<Zeroizing<String>>), CredentialStoreError> {
        let marker = self
            .backend
            .get(KEYCHAIN_PRESENCE_SERVICE, provider)
            .map_err(|error| self.backend_err(provider, error))?;
        let payload = self
            .backend
            .get(&self.service, provider)
            .map_err(|error| self.backend_err(provider, error))?
            .map(Zeroizing::new);
        Ok((marker, payload))
    }

    fn copy_account_unlocked(
        &self,
        from: &str,
        to: &str,
    ) -> Result<(Option<CopiedAccount>, MutationApplied), AccountReferenceError> {
        let conflict = || AccountReferenceError::Conflict {
            canonical: to.to_owned(),
            legacy: from.to_owned(),
        };
        let (source_marker, source_payload) = self.account_parts(from)?;
        let (target_marker, target_payload) = self.account_parts(to)?;
        let Some(payload) = source_payload else {
            return if source_marker.is_none() {
                Ok((None, MutationApplied::Keep))
            } else {
                Err(conflict())
            };
        };
        let marker = match source_marker {
            Some(marker) => marker,
            // A completed copy whose source-marker deletion succeeded can
            // resume only when the canonical entry proves the same payload.
            None if target_payload.as_deref() == Some(&*payload) => {
                target_marker.clone().ok_or_else(conflict)?
            }
            None => return Err(conflict()),
        };
        if target_payload
            .as_deref()
            .is_some_and(|existing| existing != &*payload)
            || target_marker
                .as_deref()
                .is_some_and(|existing| existing != marker)
            || (target_marker.is_some() && target_payload.is_none())
        {
            return Err(conflict());
        }
        // Unlike a normal replacement, a migration copies the payload first.
        // A failed marker write is resumable by comparing the exact copied
        // payload; an unrelated marker-only slot is never taken over.
        let mut applied = MutationApplied::Keep;
        if target_payload.is_none() {
            self.backend
                .set(&self.service, to, &payload)
                .map_err(|error| self.backend_err(to, error))?;
            applied = MutationApplied::Write;
        }
        if target_marker.is_none() {
            self.backend
                .set(KEYCHAIN_PRESENCE_SERVICE, to, &marker)
                .map_err(|error| self.backend_err(to, error))?;
            applied = MutationApplied::Write;
        }
        Ok((Some(CopiedAccount { marker, payload }), applied))
    }

    fn remove_copied_account_unlocked(
        &self,
        from: &str,
        to: &str,
        copied: &CopiedAccount,
    ) -> Result<MutationApplied, AccountReferenceError> {
        let conflict = || AccountReferenceError::Conflict {
            canonical: to.to_owned(),
            legacy: from.to_owned(),
        };
        let (target_marker, target_payload) = self.account_parts(to)?;
        if target_marker.as_deref() != Some(copied.marker.as_str())
            || target_payload.as_deref() != Some(&*copied.payload)
        {
            return Err(conflict());
        }
        let (source_marker, source_payload) = self.account_parts(from)?;
        if source_marker.is_none() && source_payload.is_none() {
            return Ok(MutationApplied::Keep);
        }
        if source_payload.as_deref() != Some(&*copied.payload)
            || source_marker
                .as_deref()
                .is_some_and(|marker| marker != copied.marker)
        {
            return Err(conflict());
        }
        // Keep the payload until the marker is removed: an interrupted
        // cleanup retains the bytes needed to prove ownership on reentry.
        if source_marker.is_some() {
            self.backend
                .delete(KEYCHAIN_PRESENCE_SERVICE, from)
                .map_err(|error| self.backend_err(from, error))?;
        }
        self.backend
            .delete(&self.service, from)
            .map_err(|error| self.backend_err(from, error))?;
        Ok(MutationApplied::Delete)
    }
}

impl KeychainCredentialStore {
    /// Resolve where `provider_id`'s stored account lives (task 20.34).
    ///
    /// Probes only the non-secret presence markers: the canonical key first,
    /// the mapped legacy key second; both present is the conflict detected
    /// before any copy/ACK/switch. Never reads credential payloads, never
    /// writes.
    pub async fn resolve_account_reference(
        &self,
        provider_id: &str,
    ) -> Result<AccountReference, CredentialStoreError> {
        let Some(&(legacy, canonical)) = LEGACY_ACCOUNT_REFS
            .iter()
            .find(|(_, canonical)| *canonical == provider_id)
        else {
            return Ok(AccountReference::Canonical);
        };
        let (canonical_present, legacy_present) = self
            .core
            .on_io_thread(move |core| {
                Ok::<_, CredentialStoreError>((
                    core.read_marker_kind(canonical)?.is_some(),
                    core.read_marker_kind(legacy)?.is_some(),
                ))
            })
            .await?;
        match (canonical_present, legacy_present) {
            (true, true) => Ok(AccountReference::Conflict {
                canonical: canonical.to_owned(),
                legacy: legacy.to_owned(),
            }),
            (true, false) => Ok(AccountReference::Canonical),
            (false, true) => Ok(AccountReference::Legacy {
                key: legacy.to_owned(),
            }),
            (false, false) => Ok(AccountReference::Absent),
        }
    }

    /// Explicitly switch one legacy account key to its canonical id.
    ///
    /// Both copy and cleanup use the store's mutation queue and exclusion
    /// lock. A different canonical account is never overwritten. An exact
    /// copied payload can resume an interrupted switch; a marker without a
    /// payload cannot establish ownership. Cleanup is admitted only after
    /// the canonical copy's ACK and rechecks both accounts under the lock.
    /// Dropping the wait leaves any admitted mutation owned by the store.
    pub async fn switch_provider_account(
        &self,
        from: &str,
        to: &str,
    ) -> Result<AccountSwitchOutcome, AccountReferenceError> {
        if from == to {
            return Err(AccountReferenceError::Conflict {
                canonical: to.to_owned(),
                legacy: from.to_owned(),
            });
        }
        let (copy_tx, copy_rx) = tokio::sync::oneshot::channel();
        let core = self.core.clone();
        let lock = self.lock.clone();
        let source = from.to_owned();
        let target = to.to_owned();
        let copy = self.queue.submit(
            to,
            Box::new(move || {
                Box::pin(async move {
                    let result = async {
                        let guard = lock.acquire().await?;
                        core.on_io_thread(move |core| {
                            let _guard = guard;
                            core.copy_account_unlocked(&source, &target)
                        })
                        .await
                    }
                    .await;
                    let applied = match &result {
                        Ok((_, applied)) => Ok(*applied),
                        Err(error) => Err(error.mutation_error()),
                    };
                    let _ = copy_tx.send(result.map(|(copied, _)| copied));
                    applied
                })
            }),
        );
        let receipt = copy.await.map_err(|_| mutation_lost_error(to))?;
        let copied = copy_rx.await.map_err(|_| mutation_lost_error(to))??;
        receipt_to_store_result(receipt)?;
        let Some(copied) = copied else {
            return Ok(AccountSwitchOutcome::NothingToSwitch);
        };

        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let core = self.core.clone();
        let lock = self.lock.clone();
        let source = from.to_owned();
        let target = to.to_owned();
        let cleanup = self.queue.submit(
            from,
            Box::new(move || {
                Box::pin(async move {
                    let result = async {
                        let guard = lock.acquire().await?;
                        core.on_io_thread(move |core| {
                            let _guard = guard;
                            core.remove_copied_account_unlocked(&source, &target, &copied)
                        })
                        .await
                    }
                    .await;
                    let applied = result
                        .as_ref()
                        .copied()
                        .map_err(AccountReferenceError::mutation_error);
                    let _ = cleanup_tx.send(result.map(|_| ()));
                    applied
                })
            }),
        );
        let receipt = cleanup.await.map_err(|_| mutation_lost_error(from))?;
        cleanup_rx.await.map_err(|_| mutation_lost_error(from))??;
        receipt_to_store_result(receipt)?;
        Ok(AccountSwitchOutcome::Switched)
    }
}

/// Composes a [`CredentialStore`] with environment fallback. For API keys the
/// keychain is primary; on `Absent` or `BackendUnavailable` the resolver falls
/// back to the configured env var. Persisted OAuth owns its refresh and storage.
#[derive(Clone)]
pub struct CredentialResolver {
    store: Arc<KeychainCredentialStore>,
    env_lookup: EnvLookup,
    refresh_timeout: Duration,
}

impl CredentialResolver {
    pub fn new(store: Arc<KeychainCredentialStore>, env_lookup: EnvLookup) -> Self {
        Self::with_refresh_timeout(store, env_lookup, OAUTH_REFRESH_TIMEOUT)
    }

    /// Construct a resolver with an explicit refresh timeout. Production uses
    /// 30 seconds; tests inject a shorter bound without contacting a provider.
    #[doc(hidden)]
    pub fn with_refresh_timeout(
        store: Arc<KeychainCredentialStore>,
        env_lookup: EnvLookup,
        refresh_timeout: Duration,
    ) -> Self {
        Self {
            store,
            env_lookup,
            refresh_timeout,
        }
    }

    /// Production resolver: env access via `std::env::var`.
    pub fn production(store: Arc<KeychainCredentialStore>) -> Self {
        Self::new(store, Arc::new(|name: &str| std::env::var(name).ok()))
    }

    /// Share the existing store owner with the route's rotating source caches.
    pub(crate) fn mutation_queue(&self) -> Arc<MutationQueue> {
        self.store.queue.clone()
    }

    /// Resolve an API key for `provider_id`, keychain-first with env fallback.
    /// OpenRouter's stored OAuth access value is itself a permanent API key.
    /// Returns `None` if neither keychain nor env has a non-empty key.
    pub async fn resolve_api_key(
        &self,
        provider_id: &str,
        env_var: &str,
    ) -> Result<Option<ResolvedApiKey>, CredentialStoreError> {
        Ok(self
            .resolve_api_key_with_env(provider_id, env_var, &AuthEnv::new())
            .await?
            .map(|(key, _)| key))
    }

    /// Read the credential and its scoped values with one store operation.
    /// Request environment overrides are used for the environment fallback.
    pub(crate) async fn resolve_api_key_with_env(
        &self,
        provider_id: &str,
        env_var: &str,
        env: &AuthEnv,
    ) -> Result<Option<(ResolvedApiKey, Option<ApiKeyCredential>)>, CredentialStoreError> {
        match self.store.read(provider_id).await {
            Ok(Some(Credential::ApiKey(value))) => Ok(value
                .key()
                .or_else(|| value.env().get(env_var))
                .cloned()
                .map(|key| ResolvedApiKey {
                    value: key,
                    source: ApiKeySource::Store,
                })
                .or_else(|| self.env_fallback(env_var, env, false))
                .map(|key| (key, Some(value)))),
            Ok(Some(Credential::OAuthToken { access, .. })) if provider_id == "openrouter" => {
                let key = (!access.expose_secret().trim().is_empty()).then_some(ResolvedApiKey {
                    value: access,
                    source: ApiKeySource::Store,
                });
                Ok(key
                    .or_else(|| self.env_fallback(env_var, env, false))
                    .map(|key| (key, None)))
            }
            Ok(Some(Credential::OAuthToken { .. })) => {
                Err(CredentialStoreError::UnexpectedCredentialKind {
                    provider: provider_id.to_owned(),
                    expected: "api_key",
                    actual: "oauth_token",
                })
            }
            Ok(None) => Ok(self
                .env_fallback(env_var, env, false)
                .map(|key| (key, None))),
            Err(CredentialStoreError::BackendUnavailable { .. }) => {
                Ok(self.env_fallback(env_var, env, true).map(|key| (key, None)))
            }
            Err(error) => Err(error),
        }
    }

    fn env_fallback(
        &self,
        env_var: &str,
        env: &AuthEnv,
        backend_unavailable: bool,
    ) -> Option<ResolvedApiKey> {
        env.get(env_var)
            .filter(|value| !value.expose_secret().trim().is_empty())
            .cloned()
            .or_else(|| self.env_value(env_var).map(secret_string))
            .map(|value| ResolvedApiKey {
                value,
                source: ApiKeySource::Env {
                    env_var: env_var.to_owned(),
                    backend_unavailable,
                },
            })
    }

    /// Resolve a stored OAuth credential for `provider_id`, rotating under a
    /// store-owned serialized mutation when the access token is near expiry
    /// (5-minute skew via [`OAuthCredential::needs_refresh`]). The mutation is
    /// serialized with login/logout/replace on the same store: the slot holds
    /// the cross-process lock across re-read + refresh-HTTP + write, a second
    /// waiter re-reads the committed token instead of double-refreshing, and a
    /// rotation that already started survives waiter cancellation while the
    /// host runtime lives. Only the refresh network exchange runs under the
    /// refresh timeout; lock waits and the ACK are outside that timer. A
    /// late rotation never resurrects a replaced identity: the slot re-reads
    /// the current entry and reports [`MutationDecision::Keep`] or
    /// [`ProviderError::CredentialNeeded`] when another writer already
    /// committed or removed it. Writes only on a successful refresh (no
    /// partial write); a post-failure re-read under the slot's exclusion
    /// reuses a concurrent writer's fresh token. Returns
    /// [`ProviderError::CredentialNeeded`] when no OAuth credential is stored.
    pub async fn resolve_oauth(
        &self,
        provider_id: &str,
        oauth: Arc<dyn OAuthProvider>,
    ) -> Result<ResolvedAuth, ProviderError> {
        opi_ai::auth::store_oauth::StoreOAuthResolver::new(self.store.clone(), provider_id, oauth)
            .with_refresh_timeout(self.refresh_timeout)
            .resolve()
            .await
    }

    /// Read the stored OAuth credential (lock-free). The marker is the sole
    /// kind source: an API-key marker returns a typed wrong-kind error without
    /// reading the protected entry.
    async fn read_oauth(
        &self,
        provider_id: &str,
    ) -> Result<Option<OAuthCredential>, CredentialStoreError> {
        match self.store.read(provider_id).await {
            Ok(Some(Credential::OAuthToken {
                access,
                refresh,
                expires_at,
                base_url,
                account_id,
                client_id,
                enterprise_domain,
                available_model_ids,
                available_classifier_model_ids,
                scopes,
            })) => Ok(Some(OAuthCredential {
                access,
                refresh,
                expires_at,
                base_url,
                account_id,
                client_id,
                enterprise_domain,
                available_model_ids,
                available_classifier_model_ids,
                scopes,
            })),
            Ok(Some(Credential::ApiKey(_))) => {
                Err(CredentialStoreError::UnexpectedCredentialKind {
                    provider: provider_id.to_owned(),
                    expected: "oauth_token",
                    actual: "api_key",
                })
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether a stored OAuth credential exists for `provider_id`. Reads only
    /// the closed non-secret marker. Backend unavailability is treated as no
    /// OAuth so Anthropic may use API-key env fallback; operational and
    /// corrupt-marker errors propagate.
    pub async fn has_oauth_credential(&self, provider_id: &str) -> Result<bool, ProviderError> {
        Ok(self.stored_kind_or_unavailable(provider_id).await?
            == Some(StoredCredentialKind::OAuthToken))
    }

    async fn stored_kind_or_unavailable(
        &self,
        provider_id: &str,
    ) -> Result<Option<StoredCredentialKind>, ProviderError> {
        match self.stored_kind(provider_id).await {
            Ok(kind) => Ok(kind),
            Err(CredentialStoreError::BackendUnavailable { .. }) => Ok(None),
            Err(error) => Err(store_err_to_provider(error)),
        }
    }

    pub(crate) async fn stored_kind(
        &self,
        provider_id: &str,
    ) -> Result<Option<StoredCredentialKind>, CredentialStoreError> {
        self.store
            .core
            .probe_kind(provider_id)
            .await
            .map(|kind| kind.map(Into::into))
    }

    /// The stored OAuth credential's non-secret `base_url` (e.g. a Copilot
    /// enterprise host), or `None` when no credential is stored OR the stored
    /// credential has no base_url (Anthropic PKCE). Returns ONLY the base_url —
    /// access/refresh secrets never leave the resolver. The `None` result is
    /// meaningful only together with [`has_oauth_credential`](Self::has_oauth_credential).
    pub async fn read_oauth_base_url(
        &self,
        provider_id: &str,
    ) -> Result<Option<String>, ProviderError> {
        Ok(self
            .read_oauth(provider_id)
            .await
            .map_err(store_err_to_provider)?
            .and_then(|c| c.base_url))
    }

    /// The injectable environment lookup, for constructing an
    /// [`AuthSource::EnvOAuthToken`] variant that shares this resolver's
    /// injected env (tests pass a controlled map; production reads the real
    /// environment).
    pub fn env_lookup(&self) -> EnvLookup {
        Arc::clone(&self.env_lookup)
    }

    /// Convenience: read `env_var` through the injected lookup (or `None` when
    /// absent/empty). Layered auth calls this for every Anthropic stream.
    pub fn env_value(&self, env_var: &str) -> Option<String> {
        (self.env_lookup)(env_var).filter(|v| !v.trim().is_empty())
    }
}

pub(crate) fn store_err_to_provider(error: CredentialStoreError) -> ProviderError {
    ProviderError::Config(opi_ai::provider::ProviderErrorSummary::from_untrusted(
        format!("credential store error: {error}"),
    ))
}

// ---------------------------------------------------------------------------
// AuthSource — how opi-coding-agent sources auth for a provider
// ---------------------------------------------------------------------------

/// How `opi-coding-agent` sources auth for a provider. Implements
/// [`AuthResolver`]: [`Baked`](Self::Baked) returns a fixed key;
/// [`Store`](Self::Store) reads/refreshes a stored OAuth credential via
/// [`CredentialResolver`]; [`EnvOAuthToken`](Self::EnvOAuthToken) reads a
/// non-refreshable OAuth access token from an environment variable; and
/// [`Layered`](Self::Layered) re-evaluates store/OAuth-env/API-key precedence
/// on every stream.
pub enum AuthSource {
    /// A fixed secret baked at construction (static API keys).
    Baked(SecretString),
    /// A stored OAuth credential refreshed near expiry via the resolver.
    Store {
        resolver: Arc<CredentialResolver>,
        provider_id: String,
        oauth: Arc<dyn OAuthProvider>,
    },
    /// A non-refreshable OAuth access token read from an environment variable
    /// (e.g. `ANTHROPIC_OAUTH_TOKEN`). Used until 401, then explicit re-login.
    EnvOAuthToken {
        provider_id: String,
        env_var: String,
        env_lookup: EnvLookup,
    },
    /// Per-stream precedence for providers that support stored OAuth, an
    /// OAuth access-token environment variable, and an API key. Anthropic
    /// also accepts a raw Bearer header when no stored credential is present.
    Layered {
        resolver: Arc<CredentialResolver>,
        provider_id: String,
        oauth: Arc<dyn OAuthProvider>,
        oauth_env_var: String,
        api_key_env_var: String,
    },
}

impl AuthResolver for AuthSource {
    fn resolve<'a>(&'a self) -> BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        match self {
            AuthSource::Baked(secret) => {
                let secret = secret.clone();
                Box::pin(async move {
                    Ok(ResolvedAuth {
                        env: Default::default(),
                        scheme: AuthScheme::ApiKey,
                        secret,
                        base_url: None,
                        account_id: None,
                        provenance: Default::default(),
                    })
                })
            }
            AuthSource::Store {
                resolver,
                provider_id,
                oauth,
            } => {
                let resolver = resolver.clone();
                let provider_id = provider_id.clone();
                let oauth = oauth.clone();
                Box::pin(async move { resolver.resolve_oauth(&provider_id, oauth.clone()).await })
            }
            AuthSource::EnvOAuthToken {
                provider_id,
                env_var,
                env_lookup,
            } => {
                let provider_id = provider_id.clone();
                let env_var = env_var.clone();
                let env_lookup = env_lookup.clone();
                Box::pin(async move {
                    match (env_lookup)(&env_var) {
                        Some(value) if !value.trim().is_empty() => Ok(ResolvedAuth {
                            env: Default::default(),
                            scheme: AuthScheme::Bearer,
                            secret: SecretString::new(value.into_boxed_str()),
                            base_url: None,
                            account_id: None,
                            provenance: AuthProvenance {
                                source: AuthProvenanceSource::Environment {
                                    name: env_var.clone(),
                                },
                                fallback: AuthFallback::NotAttempted,
                            },
                        }),
                        _ => Err(ProviderError::CredentialNeeded { provider_id }),
                    }
                })
            }
            AuthSource::Layered {
                resolver,
                provider_id,
                oauth,
                oauth_env_var,
                api_key_env_var,
            } => {
                let resolver = resolver.clone();
                let provider_id = provider_id.clone();
                let oauth = oauth.clone();
                let oauth_env_var = oauth_env_var.clone();
                let api_key_env_var = api_key_env_var.clone();
                Box::pin(async move {
                    let kind = resolver.stored_kind_or_unavailable(&provider_id).await?;
                    if kind == Some(StoredCredentialKind::OAuthToken) {
                        return resolver.resolve_oauth(&provider_id, oauth.clone()).await;
                    }
                    let raw_bearer = if provider_id == "anthropic" {
                        resolver.env_value(ANTHROPIC_AUTH_TOKEN_ENV)
                    } else {
                        None
                    };
                    let env_token = match raw_bearer {
                        Some(_) if kind == Some(StoredCredentialKind::ApiKey) => None,
                        Some(value) => Some((ANTHROPIC_AUTH_TOKEN_ENV, value)),
                        None => resolver
                            .env_value(&oauth_env_var)
                            .map(|value| (oauth_env_var.as_str(), value)),
                    };
                    if let Some((name, value)) = env_token {
                        let environment = AuthProvenanceSource::Environment {
                            name: name.to_owned(),
                        };
                        return Ok(ResolvedAuth {
                            env: Default::default(),
                            scheme: AuthScheme::Bearer,
                            secret: SecretString::new(value.into_boxed_str()),
                            base_url: None,
                            account_id: None,
                            provenance: AuthProvenance {
                                source: environment.clone(),
                                fallback: AuthFallback::Used {
                                    from: AuthProvenanceSource::OAuth {
                                        kind: provider_id.clone(),
                                    },
                                    to: environment,
                                    reason: "stored_oauth_absent".to_owned(),
                                },
                            },
                        });
                    }
                    match resolver
                        .resolve_api_key(&provider_id, &api_key_env_var)
                        .await
                        .map_err(store_err_to_provider)?
                    {
                        Some(resolved) => {
                            let api_key_provenance = resolved.provenance();
                            Ok(ResolvedAuth {
                                env: Default::default(),
                                scheme: AuthScheme::ApiKey,
                                secret: resolved.value,
                                base_url: None,
                                account_id: None,
                                provenance: AuthProvenance {
                                    source: api_key_provenance.source.clone(),
                                    fallback: AuthFallback::Used {
                                        from: AuthProvenanceSource::OAuth {
                                            kind: provider_id.clone(),
                                        },
                                        to: api_key_provenance.source,
                                        reason: "oauth_sources_unavailable".to_owned(),
                                    },
                                },
                            })
                        }
                        None => Err(ProviderError::CredentialNeeded { provider_id }),
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    struct FixedErrorBackend(super::BackendError);

    #[tokio::test]
    async fn session_resolver_forwards_chat_inputs_in_the_captured_write_scope() {
        use std::sync::Arc;
        use std::time::Duration;

        use opi_ai::{ModelCapabilities, WireApi};
        use secrecy::{ExposeSecret, SecretString};

        use super::{
            AuthEnv, AuthResolver, BoxAuthFuture, CREDENTIAL_WRITES, ChatAuthOptions,
            CredentialWriteScope, FakeKeyringBackend, KeychainCredentialStore, ModelInfo,
            ProviderError, ResolvedAuth, ResolvedChatAuth, SessionCredentialWrites,
        };

        struct ScopedResolver(CredentialWriteScope);

        impl ScopedResolver {
            fn observe(
                &self,
                model: Option<&ModelInfo>,
                env: &AuthEnv,
                hook: &str,
            ) -> ResolvedChatAuth {
                CREDENTIAL_WRITES
                    .with(|scope| assert!(Arc::ptr_eq(&scope.pending, &self.0.pending)));
                assert_eq!(env["REQUEST_VALUE"].expose_secret(), "per-call");
                let model_id = model.map(|model| {
                    assert_eq!(
                        model.base_url.as_deref(),
                        Some("https://example.invalid/v1")
                    );
                    model.id.clone()
                });
                ResolvedChatAuth::new(
                    opi_ai::test_support::resolved_bearer_auth(),
                    vec![(hook.into(), model_id)],
                )
            }
        }

        impl AuthResolver for ScopedResolver {
            fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
                panic!("chat resolution lost its scoped inputs")
            }

            fn resolve_scoped_chat<'a>(
                &'a self,
                model: Option<&'a ModelInfo>,
                env: &'a AuthEnv,
            ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
                Box::pin(async move { Ok(self.observe(model, env, "x-call")) })
            }

            fn resolve_chat_lookup<'a>(
                &'a self,
                model: Option<&'a ModelInfo>,
                options: ChatAuthOptions<'a>,
            ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
                Box::pin(async move {
                    assert_eq!(options.min_oauth_validity, Some(Duration::from_secs(900)));
                    assert_eq!(options.api_key.unwrap().expose_secret(), "explicit-key");
                    Ok(self.observe(model, options.env, "x-lookup"))
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = KeychainCredentialStore::new(
            Box::new(FakeKeyringBackend::default()),
            dir.path().into(),
        );
        let writes = SessionCredentialWrites::new(&store);
        let resolver = writes.wrap(Arc::new(ScopedResolver(writes.current())));
        let model = ModelInfo::new(
            "fixture",
            "Fixture",
            WireApi::OpenAiResponses,
            ModelCapabilities::new(4096, 1024),
        )
        .with_base_url("https://example.invalid/v1");
        let env = AuthEnv::from([("REQUEST_VALUE".into(), "per-call".into())]);
        let key: SecretString = "explicit-key".into();
        let options = ChatAuthOptions {
            env: &env,
            api_key: Some(&key),
            min_oauth_validity: Some(Duration::from_secs(900)),
        };
        let call = resolver.resolve_scoped_chat(Some(&model), &env);
        let model_lookup = resolver.resolve_chat_lookup(Some(&model), options);
        let provider_lookup = resolver.resolve_chat_lookup(None, options);
        writes.replace();

        assert_eq!(
            call.await.unwrap().headers(),
            &[("x-call".into(), Some("fixture".into()))]
        );
        assert_eq!(
            model_lookup.await.unwrap().headers(),
            &[("x-lookup".into(), Some("fixture".into()))]
        );
        assert_eq!(
            provider_lookup.await.unwrap().headers(),
            &[("x-lookup".into(), None)]
        );
        assert!(CREDENTIAL_WRITES.try_with(|_| ()).is_err());
    }

    #[test]
    fn secret_envelope_intermediates_implement_zeroize_for_raii_cleanup() {
        fn assert_zeroize<T: zeroize::Zeroize>() {}

        assert_zeroize::<super::EnvelopeFields>();
        assert_zeroize::<super::ApiKeyEnvelopeV1>();
        assert_zeroize::<super::ApiKeyEnvelopeV2>();
        assert_zeroize::<super::OAuthEnvelopeV1>();
    }

    #[test]
    fn credential_envelopes_reject_cross_kind_and_unknown_fields_without_leaks() {
        use opi_ai::credential::CredentialStoreError;

        const ACCESS: &str = "oauth-access-canary-must-not-leak";
        const REFRESH: &str = "oauth-refresh-canary-must-not-leak";
        for raw in [
            format!(r#"{{"version":1,"kind":"api_key","api_key":"key","access":"{ACCESS}"}}"#),
            format!(
                r#"{{"version":1,"kind":"oauth","access":"{ACCESS}","refresh":"{REFRESH}","api_key":"key"}}"#
            ),
            format!(
                r#"{{"version":1,"kind":"oauth","access":"{ACCESS}","refresh":"{REFRESH}","future_field":true}}"#
            ),
        ] {
            let error = super::decode_credential(&raw, "provider")
                .expect_err("mixed-kind and unknown fields must fail closed");
            assert!(matches!(
                error,
                CredentialStoreError::MalformedEnvelope { .. }
            ));
            for rendered in [format!("{error}"), format!("{error:?}")] {
                assert!(!rendered.contains(ACCESS));
                assert!(!rendered.contains(REFRESH));
            }
        }
    }

    impl super::KeyringBackend for FixedErrorBackend {
        fn get(
            &self,
            _service: &str,
            _provider_id: &str,
        ) -> Result<Option<String>, super::BackendError> {
            Err(self.0.clone())
        }

        fn set(
            &self,
            _service: &str,
            _provider_id: &str,
            _value: &str,
        ) -> Result<(), super::BackendError> {
            unreachable!("fixed-error test backend is read-only")
        }

        fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), super::BackendError> {
            unreachable!("fixed-error test backend is read-only")
        }
    }

    #[tokio::test]
    async fn initialization_error_category_controls_env_fallback() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use opi_ai::credential::CredentialStoreError;
        use secrecy::ExposeSecret;

        let unavailable_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&unavailable_calls);
        let unavailable_store = super::KeychainCredentialStore::new(
            Box::new(super::KeyringCoreBackend {
                _native: None,
                initialization_error: Some(super::BackendError::BackendUnavailable(
                    "no daemon".to_owned(),
                )),
            }),
            tempfile::tempdir().expect("temp dir").path().to_path_buf(),
        );
        let unavailable_resolver = super::CredentialResolver::new(
            Arc::new(unavailable_store),
            Arc::new(move |_name: &str| {
                observed_calls.fetch_add(1, Ordering::SeqCst);
                Some("env-fallback-canary".to_owned())
            }),
        );
        let resolved = unavailable_resolver
            .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
            .await
            .expect("backend unavailable permits env fallback")
            .expect("env fallback exists");
        assert_eq!(resolved.value.expose_secret(), "env-fallback-canary");
        let provenance = resolved.provenance();
        assert_eq!(
            provenance.source,
            opi_ai::AuthProvenanceSource::Environment {
                name: "ANTHROPIC_API_KEY".to_owned()
            }
        );
        assert!(matches!(
            provenance.fallback,
            opi_ai::AuthFallback::Used {
                from: opi_ai::AuthProvenanceSource::CredentialStore { .. },
                to: opi_ai::AuthProvenanceSource::Environment { .. },
                ref reason,
            } if reason == "credential_store_unavailable"
        ));
        assert_eq!(unavailable_calls.load(Ordering::SeqCst), 1);

        let operational_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&operational_calls);
        let operational_store = super::KeychainCredentialStore::new(
            Box::new(super::KeyringCoreBackend {
                _native: None,
                initialization_error: Some(super::BackendError::Other(
                    "credential store locked".to_owned(),
                )),
            }),
            tempfile::tempdir().expect("temp dir").path().to_path_buf(),
        );
        let operational_resolver = super::CredentialResolver::new(
            Arc::new(operational_store),
            Arc::new(move |_name: &str| {
                observed_calls.fetch_add(1, Ordering::SeqCst);
                Some("must-not-fallback".to_owned())
            }),
        );
        assert!(matches!(
            operational_resolver
                .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
                .await,
            Err(CredentialStoreError::Backend { ref reason, .. })
                if reason.contains("locked")
        ));
        assert_eq!(operational_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn no_storage_access_locked_is_operational_error() {
        let error = keyring_core::Error::NoStorageAccess(Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "credential store locked",
        )));

        match super::map_keyring_error(error) {
            super::BackendError::Other(reason) => assert!(reason.contains("locked")),
            other => panic!("expected operational backend error, got {other:?}"),
        }
    }

    #[test]
    fn keyring_error_mapping_only_allows_narrow_backend_absence() {
        use keyring_core::Error::{NoStorageAccess, PlatformFailure};

        for (target_os, storage_access, reason, unavailable) in [
            (
                "linux",
                true,
                "org.freedesktop.DBus.Error.ServiceUnknown",
                true,
            ),
            ("linux", false, "connection refused", true),
            ("linux", true, "credential store locked", false),
            ("linux", false, "permission denied", false),
            (
                "windows",
                true,
                "org.freedesktop.DBus.Error.ServiceUnknown",
                false,
            ),
            ("windows", false, "connection refused", false),
            (
                "macos",
                true,
                "No keychain is available. You may need to restart your computer.",
                true,
            ),
            ("macos", true, "error code -25291", true),
            (
                "macos",
                true,
                "The specified keychain could not be found.",
                true,
            ),
            ("macos", true, "error code -25294", true),
            (
                "macos",
                false,
                "A default keychain could not be found.",
                true,
            ),
            ("macos", false, "error code -25307", true),
            ("macos", true, "this keychain cannot be modified", false),
            (
                "macos",
                true,
                "org.freedesktop.DBus.Error.NameHasNoOwner",
                false,
            ),
            ("macos", false, "failed to connect", false),
        ] {
            let platform_error = Box::new(std::io::Error::other(reason));
            let error = if storage_access {
                NoStorageAccess(platform_error)
            } else {
                PlatformFailure(platform_error)
            };
            let classified = super::map_keyring_error_for_platform(target_os, error);
            assert_eq!(
                matches!(classified, super::BackendError::BackendUnavailable(_)),
                unavailable,
                "{target_os}: {reason}"
            );
        }
    }

    #[tokio::test]
    async fn no_default_store_is_operational_and_never_allows_env_fallback() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use opi_ai::credential::CredentialStoreError;

        let mapped =
            super::map_keyring_error_for_platform("linux", keyring_core::Error::NoDefaultStore);
        assert!(matches!(mapped, super::BackendError::Other(_)));

        let store = super::KeychainCredentialStore::new(
            Box::new(FixedErrorBackend(mapped)),
            tempfile::tempdir().expect("temp dir").path().to_path_buf(),
        );
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&fallback_calls);
        let resolver = super::CredentialResolver::new(
            Arc::new(store),
            Arc::new(move |_name: &str| {
                observed_calls.fetch_add(1, Ordering::SeqCst);
                Some("must-not-fallback".to_owned())
            }),
        );

        assert!(matches!(
            resolver
                .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
                .await,
            Err(CredentialStoreError::Backend { ref reason, .. })
                if reason.contains("No default store")
        ));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_to_connect_with_operational_reason_never_allows_env_fallback() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use keyring_core::Error::{NoStorageAccess, PlatformFailure};
        use opi_ai::credential::CredentialStoreError;

        for (reason, storage_access) in [
            (
                "failed to connect to Secret Service: permission denied",
                true,
            ),
            (
                "failed to connect to Secret Service: credential store locked",
                false,
            ),
        ] {
            let platform_error = Box::new(std::io::Error::other(reason));
            let error = if storage_access {
                NoStorageAccess(platform_error)
            } else {
                PlatformFailure(platform_error)
            };
            let mapped = super::map_keyring_error_for_platform("linux", error);
            assert!(
                matches!(mapped, super::BackendError::Other(_)),
                "operational failure was classified as unavailable: {reason}"
            );

            let store = super::KeychainCredentialStore::new(
                Box::new(FixedErrorBackend(mapped)),
                tempfile::tempdir().expect("temp dir").path().to_path_buf(),
            );
            let fallback_calls = Arc::new(AtomicUsize::new(0));
            let observed_calls = Arc::clone(&fallback_calls);
            let resolver = super::CredentialResolver::new(
                Arc::new(store),
                Arc::new(move |_name: &str| {
                    observed_calls.fetch_add(1, Ordering::SeqCst);
                    Some("must-not-fallback".to_owned())
                }),
            );

            assert!(matches!(
                resolver
                    .resolve_api_key("anthropic", "ANTHROPIC_API_KEY")
                    .await,
                Err(CredentialStoreError::Backend { ref reason, .. })
                    if reason.contains("failed to connect")
            ));
            assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn secret_service_name_alone_never_means_daemon_unavailable() {
        for reason in [
            "org.freedesktop.secrets: collection locked",
            "org.freedesktop.secrets: access denied",
            "permission denied opening org.freedesktop.secrets",
        ] {
            assert!(
                !super::secret_service_is_unavailable(reason),
                "service name is not an absence signature: {reason}"
            );
        }
    }

    #[test]
    fn explicit_secret_service_absence_signatures_are_unavailable() {
        for reason in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "connection refused",
            "no secret service provider or dbus session found",
            "Platform failure: no secret service provider or dbus session found",
        ] {
            assert!(
                super::secret_service_is_unavailable(reason),
                "explicit daemon absence must be recognized: {reason}"
            );
        }
    }

    #[test]
    fn keyring_core_backend_probe_reads_only_nonsecret_marker_entry() {
        use super::KeyringBackend;
        use futures_util::FutureExt;
        use opi_ai::credential::{CredentialSource, CredentialStore};

        let _serial = crate::native_keyring::KEYRING_TEST_LOCK
            .lock()
            .expect("keyring test lock");
        keyring_core::unset_default_store();
        let mock: std::sync::Arc<keyring_core::CredentialStore> =
            keyring_core::mock::Store::new().expect("mock keyring store");
        let native = crate::native_keyring::install_store(mock).expect("install mock store");
        let backend = super::KeyringCoreBackend {
            _native: Some(native),
            initialization_error: None,
        };
        backend
            .set(
                super::KEYCHAIN_SERVICE,
                "anthropic",
                "protected-test-secret",
            )
            .expect("write protected entry through production backend");
        backend
            .set(super::KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key")
            .expect("write non-secret marker through production backend");

        let protected = keyring_core::Entry::new(super::KEYCHAIN_SERVICE, "anthropic")
            .expect("protected mock entry");
        let mock_credential = protected
            .as_any()
            .downcast_ref::<keyring_core::mock::Cred>()
            .expect("mock credential");
        mock_credential.set_error(keyring_core::Error::Invalid(
            "protected read".to_owned(),
            "must remain untouched during probe".to_owned(),
        ));

        let dir = tempfile::tempdir().expect("temp config dir");
        let store =
            super::KeychainCredentialStore::new(Box::new(backend), dir.path().to_path_buf());
        let probe = store
            .probe("anthropic")
            .now_or_never()
            .expect("marker probe has no suspension point");
        assert!(matches!(probe, CredentialSource::Present { .. }));
        assert!(
            matches!(
                protected.get_password(),
                Err(keyring_core::Error::Invalid(_, _))
            ),
            "the pending protected-read failure proves probe never touched it"
        );
        drop(store);
        assert!(keyring_core::get_default_store().is_none());
    }
}
