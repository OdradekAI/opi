//! Abstract credential store contract (Phase 14.1).
//!
//! IO-free types owned by [`crate`]. The concrete keychain, env, resolver, and
//! lock implementations live in `opi-coding-agent`; `opi-ai` defines only the
//! abstract contract so the agent runtime and provider layer never depend on a
//! concrete backend.
//!
//! The [`CredentialStore`] trait is object-safe and returns [`BoxAuthFuture`]
//! boxed futures, so a heterogeneous registry can hold `Arc<dyn
//! CredentialStore>` and refresh-on-read stays asynchronous without an
//! `async-trait` dependency. Native `async fn` trait methods remain available
//! to monomorphized internal helpers, but not to provider-held trait objects.
//!
//! Backend failures are preserved as distinct from missing entries: a missing
//! keychain entry ([`CredentialSource::Absent`]) is not collapsed into a
//! backend failure ([`CredentialSource::BackendUnavailable`]), so doctor and
//! `--list-models` can distinguish "no stored credential" from "no keychain
//! daemon".
//!
//! Production native-store selection remains owned by `opi-coding-agent`,
//! which installs Windows Credential Manager, macOS Keychain Services, or
//! Freedesktop Secret Service before credential-aware startup paths.
//!
//! # Unstable
//!
//! This surface is part of the **unstable 0.x extension substrate**. Breaking
//! changes may occur between minor versions without a major version bump.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use secrecy::SecretString;
use time::OffsetDateTime;

// ---------------------------------------------------------------------------
// Credential value
// ---------------------------------------------------------------------------

/// An optional API key and provider-scoped configuration belonging to the
/// same stored identity. Missing fields permit the provider's documented
/// source merge; explicitly empty values remain present and never become an
/// instruction to select another account.
///
/// Environment values use [`SecretString`] because a provider's scoped
/// configuration can itself contain credentials. Debug output names fields
/// without exposing their values.
#[derive(Clone)]
pub struct ApiKeyCredential {
    key: Option<SecretString>,
    env: BTreeMap<String, SecretString>,
}

impl ApiKeyCredential {
    /// Preserve the supplied key and scoped values without normalization.
    pub fn new(key: Option<SecretString>, env: BTreeMap<String, SecretString>) -> Self {
        Self { key, env }
    }

    /// The stored key, including an explicitly empty value.
    pub fn key(&self) -> Option<&SecretString> {
        self.key.as_ref()
    }

    /// Provider-scoped values. Absence differs from a present empty value.
    pub fn env(&self) -> &BTreeMap<String, SecretString> {
        &self.env
    }

    /// Take the key while dropping the remaining scoped configuration.
    pub fn into_key(self) -> Option<SecretString> {
        self.key
    }
}

impl From<SecretString> for ApiKeyCredential {
    fn from(key: SecretString) -> Self {
        Self::new(Some(key), BTreeMap::new())
    }
}

impl From<String> for ApiKeyCredential {
    fn from(key: String) -> Self {
        SecretString::from(key).into()
    }
}

impl From<&str> for ApiKeyCredential {
    fn from(key: &str) -> Self {
        SecretString::from(key).into()
    }
}

impl std::fmt::Debug for ApiKeyCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKeyCredential")
            .field("has_key", &self.key.is_some())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A persisted credential. Both API keys and OAuth tokens live in the OS
/// keychain envelope. Every secret field uses [`SecretString`], which zeroizes
/// on drop. Raw values are exposed only at the concrete provider HTTP boundary
/// and at the protected keychain-serialization boundary owned by
/// `opi-coding-agent` (see [`secrecy::ExposeSecret`]); serialized and
/// intermediate buffers are zeroized there.
///
/// Secret material never appears in [`Debug`](std::fmt::Debug) output: the
/// manual impl redacts every secret field, mirroring the legacy
/// [`crate::SecretKey`] redacting impl.
#[derive(Clone)]
pub enum Credential {
    /// An optional API key and provider-scoped configuration.
    ApiKey(ApiKeyCredential),
    /// An OAuth token envelope. `base_url` preserves provider-specific
    /// endpoints (e.g. a Copilot enterprise host). `opi-coding-agent` owns the
    /// native keychain backend; this crate owns the OAuth flow, store-owned
    /// refresh bridge and persistence contract.
    OAuthToken {
        /// Bearer/access token. Redacted in all diagnostics.
        access: SecretString,
        /// Refresh token. Redacted in all diagnostics.
        refresh: SecretString,
        /// Token expiry, if known.
        expires_at: Option<OffsetDateTime>,
        /// Provider-specific base URL preserved across refresh (e.g. Copilot
        /// enterprise). Non-secret.
        base_url: Option<String>,
        /// Provider account identity, when required by a concrete wire.
        /// Non-secret and optional for version-1 decode compatibility.
        account_id: Option<String>,
        /// OAuth client id the token was issued to (dynamic client
        /// registration, e.g. OpenAI ChatGPT direct). Non-secret and
        /// optional for version-1 decode compatibility.
        client_id: Option<String>,
        /// GitHub Enterprise domain the flow authenticated against (GitHub
        /// Copilot; `None` is the public `github.com` deployment). Non-secret
        /// and optional for version-1 decode compatibility.
        enterprise_domain: Option<String>,
        /// Chat model ids the account can use per the provider's models metadata
        /// (GitHub Copilot). Non-secret and optional for version-1 decode
        /// compatibility.
        available_model_ids: Option<Vec<String>>,
        /// Classifier ids reported by the Copilot account catalog. Missing
        /// metadata preserves legacy availability. An empty list hides every classifier.
        available_classifier_model_ids: Option<Arc<Vec<String>>>,
        /// Validated scopes issued by the OAuth server. Non-secret metadata.
        scopes: Option<Vec<String>>,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Manual impl so a future secrecy version that changes SecretString's
        // Debug cannot leak secret material here. Mirrors SecretKey's redacting
        // Debug in crate::models.
        match self {
            Credential::ApiKey(_) => f.write_str("Credential::ApiKey(<redacted>)"),
            Credential::OAuthToken {
                expires_at,
                base_url,
                account_id,
                client_id,
                enterprise_domain,
                available_model_ids,
                available_classifier_model_ids,
                scopes,
                ..
            } => f
                .debug_struct("Credential::OAuthToken")
                .field("access", &"<redacted>")
                .field("refresh", &"<redacted>")
                .field("expires_at", expires_at)
                .field("base_url", base_url)
                .field("account_id", account_id)
                .field("client_id", client_id)
                .field("enterprise_domain", enterprise_domain)
                .field("available_model_ids", available_model_ids)
                .field(
                    "available_classifier_model_ids",
                    available_classifier_model_ids,
                )
                .field("scopes", scopes)
                .finish(),
        }
    }
}

// ---------------------------------------------------------------------------
// Probe result
// ---------------------------------------------------------------------------

/// Three-state result of probing a credential store without reading the secret.
///
/// Used by doctor and `--list-models` to report redacted credential presence
/// and to gate the (non-live) listing dispatch path. Carries no secret
/// material: [`Present`](Self::Present) only carries a non-secret display
/// label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// An entry exists for the provider. `label` is a non-secret display
    /// source string (e.g. `"keychain opi:anthropic"`).
    Present { label: String },
    /// No entry exists for the provider. Distinct from a backend failure.
    Absent,
    /// The credential backend could not be reached (no keychain daemon, no
    /// compiled native store, platform error). API keys may fall back to env;
    /// persisted OAuth remains keychain-required because refresh tokens must
    /// persist somewhere durable.
    BackendUnavailable { reason: String },
}

impl CredentialSource {
    /// Non-secret display label suitable for doctor / `--list-models`.
    pub fn display_source(&self) -> String {
        match self {
            CredentialSource::Present { label } => label.clone(),
            CredentialSource::Absent => "absent".to_owned(),
            CredentialSource::BackendUnavailable { reason } => {
                format!("backend unavailable: {reason}")
            }
        }
    }

    /// Whether the probe found a stored entry.
    pub fn is_present(&self) -> bool {
        matches!(self, CredentialSource::Present { .. })
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors from credential store operations.
///
/// Backend failures stay distinct from missing entries: a malformed or
/// unknown envelope, or an unreachable backend, is never collapsed into
/// [`CredentialSource::Absent`] or an env fallback, so a corrupt store is
/// surfaced explicitly rather than silently re-prompting for a credential.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum CredentialStoreError {
    /// The native credential service is not reachable on this host.
    #[error("credential backend unavailable for '{provider}': {reason}")]
    BackendUnavailable { provider: String, reason: String },
    /// The credential backend could not be reached or rejected the operation.
    #[error("credential backend error for '{provider}': {reason}")]
    Backend { provider: String, reason: String },
    /// The stored envelope could not be parsed as the expected JSON shape.
    #[error("malformed credential envelope for '{provider}': {reason}")]
    MalformedEnvelope { provider: String, reason: String },
    /// The non-secret presence/kind marker is missing required structure, has
    /// an unknown closed-set value, or disagrees with the protected entry.
    /// Raw marker bytes are intentionally never retained in this error.
    #[error("corrupt credential marker for '{provider}'")]
    CorruptMarker { provider: String },
    /// The stored envelope uses an unknown version or credential kind.
    #[error("unknown credential envelope for '{provider}': version={version:?}, field={field:?}")]
    UnknownEnvelope {
        provider: String,
        version: Option<u32>,
        field: UnknownEnvelopeField,
    },
    /// A provider entry exists, but its credential kind is not valid for this path.
    #[error("unexpected credential kind for '{provider}': expected {expected}, found {actual}")]
    UnexpectedCredentialKind {
        provider: String,
        expected: &'static str,
        actual: &'static str,
    },
}

/// Closed, non-secret classification for an unknown envelope discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownEnvelopeField {
    /// The numeric envelope version is unsupported.
    Version,
    /// The credential kind discriminator is unsupported.
    Kind,
}

// ---------------------------------------------------------------------------
// Object-safe store trait
// ---------------------------------------------------------------------------

/// Boxed, object-safe future used by [`CredentialStore`].
///
/// `Pin<Box<dyn Future<Output = T> + Send + 'a>>` lets the trait stay
/// object-safe for `Arc<dyn CredentialStore>` while keeping refresh-on-read
/// asynchronous and `Send` for the multi-thread tokio runtime.
pub type BoxAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Object-safe credential store contract.
///
/// All methods are IO-free from `opi-ai`'s point of view: the concrete
/// keychain/env implementations and the cross-process mutation lock live in
/// `opi-coding-agent`. `read`/`write`/`delete`/`probe`/`modify` return boxed
/// futures so the trait is usable behind `dyn CredentialStore`.
///
/// * `read` returns `Ok(None)` for a missing entry and an `Err` for a backend
///   failure — the two are never collapsed.
/// * `probe` returns a redacted [`CredentialSource`] without reading the
///   secret, for doctor / `--list-models`.
/// * `write`/`delete` are unconditional last-writer-wins mutations; concrete
///   implementations serialize them with the shared cross-process lock.
///   Acquire-then-re-read applies to read-modify-write operations such as
///   OAuth refresh, not to these unconditional methods.
/// * `modify` submits a store-owned serialized mutation (login, logout,
///   replace, refresh) that survives waiter cancellation while the host
///   runtime lives; the resolved [`crate::auth::mutation::MutationReceipt`] is the ACK and records
///   operation/store failures and unknown loss windows instead of hiding
///   them. The default implementation runs inline without serialization and
///   is only for single-consumer stores; shared or persistent stores must
///   override it (and `mutation_barrier`) with a real
///   `crate::auth::mutation::MutationQueue`.
pub trait CredentialStore: Send + Sync {
    /// Read the credential for `provider_id`, if present.
    fn read<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>>;

    /// Persist `cred` under `provider_id`, replacing any existing entry.
    fn write<'a>(
        &'a self,
        provider_id: &'a str,
        cred: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>>;

    /// Delete the credential for `provider_id`, if present.
    fn delete<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>>;

    /// Probe for a credential without reading the secret.
    fn probe<'a>(&'a self, provider_id: &'a str) -> BoxAuthFuture<'a, CredentialSource>;

    /// Submit a serialized, store-owned mutation for `provider_id` and wait
    /// for its ACK. Unconditional write/delete operations do not read the
    /// previous entry, so they can repair corrupt stored data. An update
    /// callback sees the current credential (strictly read under the slot's
    /// exclusion) plus a [`crate::auth::mutation::MutationSlotView`] for post-failure
    /// re-reads, and returns a [`crate::auth::mutation::MutationDecision`]. Dropping the returned
    /// future cancels only the wait: once a mutation starts it runs to its
    /// recorded outcome while the host runtime lives. Worker panic records
    /// [`crate::auth::mutation::MutationOutcome::Unknown`]; runtime loss may leave
    /// the operation pending without an ACK, never a silent success.
    ///
    /// Operation and store failures settle into the receipt
    /// ([`crate::auth::mutation::MutationOutcome::Failed`]); `Err` is reserved for stores that
    /// cannot admit mutations at all. There is no default wait, receipt, or
    /// admission cap.
    /// Queue-backed stores require a host Tokio runtime for execution. If
    /// admitted outside one, the queue retains the pending operation until
    /// a submission or ACK poll enters a runtime. A barrier only observes
    /// and waits; it never starts pending operations.
    fn modify<'a>(
        &'a self,
        provider_id: &'a str,
        op: crate::auth::mutation::CredentialMutationOp,
    ) -> BoxAuthFuture<'a, Result<crate::auth::mutation::MutationReceipt, CredentialStoreError>>
    {
        crate::auth::mutation::modify_inline(self, provider_id, op)
    }

    /// Synchronously capture the store-wide mutation cutoff. Every caller
    /// of one shared store (including multiple `Models` instances) observes
    /// the same generations. The barrier reports pending, settled, failed,
    /// and unknown mutations plus fenced late writes admitted after
    /// creation; it never starts auth and never aborts a running mutation.
    /// The default returns an inert barrier for stores without real
    /// mutations.
    fn mutation_barrier(&self) -> crate::auth::mutation::MutationBarrier {
        crate::auth::mutation::inert_barrier()
    }

    /// The store-owned queue to which rotating source owners can attach.
    /// Sharing it makes their receipts visible through this store's barrier.
    /// Single-consumer inline stores have no queue.
    fn mutation_queue(&self) -> Option<std::sync::Arc<crate::auth::mutation::MutationQueue>> {
        None
    }
}
