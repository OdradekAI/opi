//! Read the user-level Pi subscription profile and persist opi's adoption state.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use opi_ai::Credential;
use opi_ai::auth::OAuthCredential;
use opi_ai::auth::oauth::codex::require_codex_account_id;
use opi_ai::auth::oauth::copilot::normalize_enterprise_domain;
use opi_ai::auth::oauth::openrouter::openrouter_permanent_key_expiry;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub(crate) enum PiAccount {
    Copilot,
    Codex,
    OpenRouter,
}

impl PiAccount {
    pub(crate) fn provider(self) -> &'static str {
        match self {
            Self::Copilot => crate::github_copilot::PROVIDER_ID,
            Self::Codex => crate::openai_codex::PROVIDER_ID,
            Self::OpenRouter => "openrouter",
        }
    }

    pub(crate) fn for_provider(provider: &str) -> Option<Self> {
        match provider {
            crate::github_copilot::PROVIDER_ID => Some(Self::Copilot),
            crate::openai_codex::PROVIDER_ID => Some(Self::Codex),
            "openrouter" => Some(Self::OpenRouter),
            _ => None,
        }
    }

    fn receipt(self) -> &'static str {
        match self {
            Self::Copilot => "pi-copilot-account.json",
            Self::Codex => "pi-codex-account.json",
            Self::OpenRouter => "pi-openrouter-account.json",
        }
    }
}

/// A user-level Pi profile used during product startup.
#[derive(Clone, Debug, PartialEq)]
pub struct PiProfile {
    pub(crate) directory: PathBuf,
}

impl PiProfile {
    /// The presence of the modern file is authoritative, even when empty.
    pub(crate) fn credential(&self, account: PiAccount) -> io::Result<Option<Credential>> {
        if matches!(account, PiAccount::OpenRouter) {
            return self.openrouter_credential();
        }
        let (entry, legacy) = match self.auth_file(account, "auth.json")? {
            Some(entry) => (entry, false),
            None => (self.auth_file(account, "oauth.json")?.flatten(), true),
        };
        entry
            .filter(|entry| entry.kind.as_deref().map_or(legacy, |kind| kind == "oauth"))
            .map(|entry| entry.into_credential(account))
            .transpose()
    }

    fn auth_file(&self, account: PiAccount, name: &str) -> io::Result<Option<Option<PiOAuth>>> {
        let path = self.directory.join(name);
        match account {
            PiAccount::Copilot => {
                read::<PiCopilotAuth>(&path).map(|file| file.map(|row| row.entry))
            }
            PiAccount::Codex => read::<PiCodexAuth>(&path).map(|file| file.map(|row| row.entry)),
            PiAccount::OpenRouter => unreachable!("OpenRouter keys use openrouter_credential"),
        }
    }

    fn openrouter_credential(&self) -> io::Result<Option<Credential>> {
        if let Some(file) = read::<PiOpenRouterAuth>(&self.directory.join("auth.json"))? {
            return match file.entry {
                Some(entry) => entry.into_credential(false),
                None => Ok(None),
            };
        }
        let legacy = match read::<PiOpenRouterAuth>(&self.directory.join("oauth.json")) {
            // Pi can still recover a literal key from settings when an old
            // OAuth file cannot be parsed. A present modern file is authoritative.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
            result => result?,
        };
        if let Some(entry) = legacy.and_then(|file| file.entry) {
            return entry.into_credential(true);
        }
        let key = read::<PiOpenRouterSettings>(&self.directory.join("settings.json"))?
            .and_then(|settings| settings.api_keys)
            .and_then(|keys| keys.openrouter);
        Ok(literal_openrouter_key(key).map(|key| Credential::ApiKey(key.into())))
    }

    pub(crate) fn saved_model(&self, account: PiAccount) -> Option<String> {
        let settings: PiSettings = read(&self.directory.join("settings.json")).ok()??;
        if settings.default_provider.as_deref() == Some(account.provider()) {
            return settings.default_model.filter(|id| !id.is_empty());
        }
        None
    }

    pub(crate) fn http_proxy(&self) -> Option<String> {
        let settings: PiSettings = read(&self.directory.join("settings.json")).ok()??;
        let proxy = settings.http_proxy.as_ref()?.as_str()?.trim();
        (!proxy.is_empty()).then(|| proxy.to_owned())
    }
}

#[derive(Deserialize)]
struct PiCopilotAuth {
    #[serde(rename = "github-copilot")]
    entry: Option<PiOAuth>,
}

#[derive(Deserialize)]
struct PiCodexAuth {
    #[serde(rename = "openai-codex")]
    entry: Option<PiOAuth>,
}

#[derive(Deserialize)]
struct PiOpenRouterAuth {
    #[serde(rename = "openrouter")]
    entry: Option<PiOpenRouterCredential>,
}

#[derive(Deserialize)]
struct PiOpenRouterCredential {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "secret")]
    access: Option<SecretString>,
    #[serde(default, deserialize_with = "secret")]
    key: Option<SecretString>,
}

impl PiOpenRouterCredential {
    fn into_credential(self, legacy_oauth: bool) -> io::Result<Option<Credential>> {
        match self.kind.as_deref().or(legacy_oauth.then_some("oauth")) {
            Some("api_key") => {
                Ok(literal_openrouter_key(self.key).map(|key| Credential::ApiKey(key.into())))
            }
            Some("oauth") => {
                // The access value is permanent. Pi stores an empty refresh
                // and an expiry outside the Rust timestamp range.
                let access = self.access.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid saved Pi OpenRouter access key",
                    )
                })?;
                Ok(Some(
                    OAuthCredential {
                        access,
                        refresh: String::new().into(),
                        expires_at: Some(openrouter_permanent_key_expiry()),
                        base_url: None,
                        account_id: None,
                        client_id: None,
                        scopes: None,
                        enterprise_domain: None,
                        available_model_ids: None,
                        available_classifier_model_ids: None,
                    }
                    .into(),
                ))
            }
            _ => Ok(None),
        }
    }
}

#[derive(Deserialize)]
struct PiOpenRouterSettings {
    #[serde(rename = "apiKeys")]
    api_keys: Option<PiOpenRouterLegacyKeys>,
}

#[derive(Deserialize)]
struct PiOpenRouterLegacyKeys {
    #[serde(default, deserialize_with = "secret")]
    openrouter: Option<SecretString>,
}

fn literal_openrouter_key(key: Option<SecretString>) -> Option<SecretString> {
    // Config expressions are not transferable keychain credentials.
    key.filter(|key| !key.expose_secret().starts_with('!') && !key.expose_secret().contains('$'))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiSettings {
    default_provider: Option<String>,
    default_model: Option<String>,
    http_proxy: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiOAuth {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "secret")]
    access: Option<SecretString>,
    #[serde(default, deserialize_with = "secret")]
    refresh: Option<SecretString>,
    expires: Option<f64>,
    enterprise_url: Option<Value>,
    available_model_ids: Option<Value>,
    available_classifier_model_ids: Option<Value>,
}

impl PiOAuth {
    fn into_credential(self, account: PiAccount) -> io::Result<Credential> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid saved Pi OAuth");
        // Pi saves Copilot's expiry minus five minutes and Codex's actual expiry.
        let stored_margin = match account {
            PiAccount::Copilot => 300.0,
            PiAccount::Codex => 0.0,
            PiAccount::OpenRouter => unreachable!("OpenRouter keys have no refresh deadline"),
        };
        let seconds = self.expires.ok_or_else(invalid)? / 1_000.0 + stored_margin;
        let expires_at = time::OffsetDateTime::UNIX_EPOCH
            .checked_add(time::Duration::checked_seconds_f64(seconds).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        let mut credential = OAuthCredential {
            access: self.access.ok_or_else(invalid)?,
            refresh: self.refresh.ok_or_else(invalid)?,
            expires_at: Some(expires_at),
            account_id: None,
            base_url: None,
            client_id: None,
            enterprise_domain: None,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        };
        match account {
            PiAccount::Copilot => {
                credential.enterprise_domain = self
                    .enterprise_url
                    .as_ref()
                    .and_then(Value::as_str)
                    .and_then(normalize_enterprise_domain);
                let ids = |value| serde_json::from_value::<Vec<String>>(value).ok();
                credential.available_model_ids = self.available_model_ids.and_then(ids);
                credential.available_classifier_model_ids = self
                    .available_classifier_model_ids
                    .and_then(ids)
                    .map(Arc::new);
                Ok(credential.into())
            }
            // The access-token claim is the same account source used on the wire.
            // The profile supplies no override of the provider's endpoints.
            PiAccount::Codex => require_codex_account_id(credential)
                .map(Into::into)
                .map_err(|_| invalid()),
            PiAccount::OpenRouter => unreachable!("OpenRouter keys use openrouter_credential"),
        }
    }
}

fn secret<'de, D: Deserializer<'de>>(input: D) -> Result<Option<SecretString>, D::Error> {
    let Some(mut value) = Option::<String>::deserialize(input)? else {
        return Ok(None);
    };
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        use zeroize::Zeroize;
        value.zeroize();
        return Ok(None);
    }
    Ok(Some(SecretString::new(value.into_boxed_str())))
}

/// The credential lock serializes publication with login, logout and refresh.
/// Only the inherited model preference is kept outside the protected store.
#[derive(Deserialize, Serialize)]
pub(crate) enum Adoption {
    Imported { model: Option<String> },
    LoggedOut,
}

impl Adoption {
    pub(crate) fn imported(profile: &PiProfile, account: PiAccount) -> Self {
        Self::Imported {
            model: profile.saved_model(account),
        }
    }

    pub(crate) fn read(directory: &Path, account: PiAccount) -> io::Result<Option<Self>> {
        read(&directory.join(account.receipt()))
    }

    pub(crate) fn write(&self, directory: &Path, account: PiAccount) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, self)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(directory.join(account.receipt()))
            .map(|_| ())
            .map_err(|error| error.error)
    }
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
                .map(Some)
                // A parse error must never include a value from the auth file.
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Pi profile JSON"))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use opi_ai::CredentialStore;
    use secrecy::ExposeSecret;

    use super::*;
    use crate::credential_store::{
        BackendError, FakeKeyringBackend, KEYCHAIN_PRESENCE_SERVICE, KEYCHAIN_SERVICE,
        KeychainCredentialStore, KeyringBackend,
    };
    use crate::github_copilot::PROVIDER_ID;

    const READY: &str = r#"{"github-copilot":{"type":"oauth","access":"synthetic-access","refresh":"synthetic-grant","expires":123450.5,"enterpriseUrl":"https://enterprise.fixture.invalid:444/settings","availableModelIds":[],"availableClassifierModelIds":["classifier"]}}"#;

    #[test]
    fn codex_import_verifies_account_claim_and_ignores_credential_endpoint_overrides() {
        let (root, profile) = fixture();
        let jwt = "fixture.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC0xIn19.fixture";
        let mut auth = serde_json::json!({
            "github-copilot": "unrelated malformed entry",
            "openai-codex": {"type":"oauth", "access":jwt, "refresh":"fixture-refresh",
                "expires":123_450, "accountId":"ignored", "baseUrl":"https://wrong.fixture.invalid"}
        });
        let save = |auth: &serde_json::Value| {
            std::fs::write(root.path().join("pi/auth.json"), auth.to_string()).unwrap();
        };
        save(&auth);
        let Some(Credential::OAuthToken {
            account_id,
            expires_at,
            base_url,
            ..
        }) = profile.credential(PiAccount::Codex).unwrap()
        else {
            panic!("missing saved Codex account")
        };
        assert_eq!(account_id.as_deref(), Some("acct-1"));
        assert_eq!(expires_at.unwrap().unix_timestamp(), 123);
        assert!(base_url.is_none());
        auth["openai-codex"]["access"] = serde_json::json!("fixture.e30.fixture");
        save(&auth);
        assert!(profile.credential(PiAccount::Codex).is_err());
    }

    fn fixture() -> (tempfile::TempDir, PiProfile) {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("pi");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("auth.json"), format!("\u{feff}{READY}")).unwrap();
        (root, PiProfile { directory })
    }

    #[test]
    fn imported_oauth_projects_the_actual_expiry_and_separate_entitlements() {
        let (_root, profile) = fixture();
        let Some(Credential::OAuthToken {
            access,
            expires_at,
            enterprise_domain,
            available_model_ids,
            available_classifier_model_ids,
            base_url,
            ..
        }) = profile.credential(PiAccount::Copilot).unwrap()
        else {
            panic!("OAuth fixture missing")
        };
        assert_eq!(access.expose_secret(), "synthetic-access");
        assert_eq!(expires_at.unwrap().unix_timestamp(), 423);
        assert!((expires_at.unwrap().nanosecond() as i64 - 450_500_000).abs() <= 1);
        assert_eq!(
            enterprise_domain.as_deref(),
            Some("enterprise.fixture.invalid")
        );
        assert_eq!(available_model_ids, Some(Vec::new()));
        assert_eq!(
            available_classifier_model_ids.as_deref().unwrap(),
            &["classifier"]
        );
        assert!(base_url.is_none());
    }

    #[test]
    fn modern_profile_is_authoritative_and_malformed_optional_lists_are_omitted() {
        let (_root, profile) = fixture();
        let auth = profile.directory.join("auth.json");
        std::fs::write(
            profile.directory.join("oauth.json"),
            READY.replace("\"type\":\"oauth\",", ""),
        )
        .unwrap();
        std::fs::write(&auth, "{}").unwrap();
        assert!(profile.credential(PiAccount::Copilot).unwrap().is_none());
        std::fs::write(&auth, "{").unwrap();
        assert!(profile.credential(PiAccount::Copilot).is_err());
        std::fs::remove_file(&auth).unwrap();
        assert!(profile.credential(PiAccount::Copilot).unwrap().is_some());
        std::fs::write(
            auth,
            READY.replace("[\"classifier\"]", "[\"classifier\", false]"),
        )
        .unwrap();
        let Some(Credential::OAuthToken {
            available_classifier_model_ids,
            ..
        }) = profile.credential(PiAccount::Copilot).unwrap()
        else {
            panic!("OAuth fixture missing")
        };
        assert!(available_classifier_model_ids.is_none());
    }

    struct FailOnce(FakeKeyringBackend, &'static str, AtomicBool);

    impl KeyringBackend for FailOnce {
        fn get(&self, service: &str, provider: &str) -> Result<Option<String>, BackendError> {
            self.0.get(service, provider)
        }

        fn set(&self, service: &str, provider: &str, value: &str) -> Result<(), BackendError> {
            if service == self.1 && self.2.swap(false, Ordering::SeqCst) {
                return Err(BackendError::Other("injected write failure".into()));
            }
            self.0.set(service, provider, value)
        }

        fn delete(&self, service: &str, provider: &str) -> Result<(), BackendError> {
            self.0.delete(service, provider)
        }
    }

    #[tokio::test]
    async fn failed_protected_or_presence_write_can_be_retried() {
        for service in [KEYCHAIN_SERVICE, KEYCHAIN_PRESENCE_SERVICE] {
            let (root, profile) = fixture();
            let store = KeychainCredentialStore::new(
                Box::new(FailOnce(
                    FakeKeyringBackend::new(),
                    service,
                    AtomicBool::new(true),
                )),
                root.path().to_owned(),
            );
            assert!(
                store
                    .adopt_pi_account(&profile, PiAccount::Copilot)
                    .await
                    .is_err()
            );
            assert!(store.read(PROVIDER_ID).await.unwrap().is_none());
            assert!(
                Adoption::read(root.path(), PiAccount::Copilot)
                    .unwrap()
                    .is_none()
            );
            store
                .adopt_pi_account(&profile, PiAccount::Copilot)
                .await
                .unwrap();
            assert!(store.read(PROVIDER_ID).await.unwrap().is_some());
            assert!(matches!(
                Adoption::read(root.path(), PiAccount::Copilot).unwrap(),
                Some(Adoption::Imported { .. })
            ));
        }
    }

    #[tokio::test]
    async fn logout_wins_against_import_across_store_owners() {
        let (root, profile) = fixture();
        let backend = FakeKeyringBackend::new();
        let first = KeychainCredentialStore::new(Box::new(backend.clone()), root.path().to_owned());
        let second = KeychainCredentialStore::new(Box::new(backend), root.path().to_owned());
        let (imported, logged_out) = tokio::join!(
            first.adopt_pi_account(&profile, PiAccount::Copilot),
            second.delete(PROVIDER_ID)
        );
        imported.unwrap();
        logged_out.unwrap();
        first
            .adopt_pi_account(&profile, PiAccount::Copilot)
            .await
            .unwrap();
        assert!(first.read(PROVIDER_ID).await.unwrap().is_none());
        assert!(matches!(
            Adoption::read(root.path(), PiAccount::Copilot).unwrap(),
            Some(Adoption::LoggedOut)
        ));
    }
}
