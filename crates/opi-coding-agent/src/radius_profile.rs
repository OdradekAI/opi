//! Product migration of a user-level Pi Radius profile.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use opi_ai::credential::Credential;
use opi_ai::mutation::{CredentialMutationOp, MutationDecision, MutationOutcome};
use opi_ai::providers::pi_messages::{BASE_URL, RadiusGateway};
use opi_ai::{ApiKeyCredential, CredentialStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::OpiConfig;
use crate::credential_store::KeychainCredentialStore;
use crate::provider_factory::ProviderBuildError;

const PROFILE_FILE: &str = "radius-profile.json";
const IMPORT_RECEIPT: &str = "pi-account-adopted";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct ProfileSettings {
    gateway: String,
    default_model_id: Option<String>,
}

/// Source and non-secret settings of a Radius profile.
#[derive(Clone, Debug, PartialEq)]
pub struct PiRadiusProfile {
    source: Option<PathBuf>,
    settings: ProfileSettings,
    configured: bool,
}

impl PiRadiusProfile {
    pub(crate) fn open(source: Option<&Path>, opi_dir: &Path) -> Option<Self> {
        // After adoption the opi settings own the gateway and default.
        // The Pi files remain available for a pending credential import.
        let saved = read_json(&opi_dir.join(PROFILE_FILE)).ok().flatten();
        let source = source.filter(|path| path.is_dir());
        if let Some(settings) = saved {
            let settings = serde_json::from_value::<ProfileSettings>(settings).ok()?;
            // Accept credential input only from a profile that still names
            // the same gateway as the settings we adopted.
            let source = source
                .and_then(Self::from_pi)
                .filter(|profile| profile.settings.gateway == settings.gateway)
                .and_then(|profile| profile.source);
            return Some(Self {
                source,
                settings,
                configured: true,
            });
        }
        source.and_then(Self::from_pi)
    }

    fn from_pi(path: &Path) -> Option<Self> {
        let models = read_json(&path.join("models.json")).ok()?;
        let settings = read_json(&path.join("settings.json")).ok().flatten();
        let provider = models
            .as_ref()
            .and_then(|models| models.pointer("/providers/radius"));
        let configured = provider
            .and_then(|provider| provider.get("oauth"))
            .and_then(Value::as_str)
            == Some("radius");
        let gateway = if configured {
            let url = provider?.get("baseUrl")?.as_str()?.trim_end_matches('/');
            url.strip_suffix("/v1").unwrap_or(url).to_owned()
        } else if provider
            .and_then(|provider| provider.get("baseUrl"))
            .is_some()
        {
            // A different Pi model overlay does not define the OAuth gateway.
            return None;
        } else {
            BASE_URL.to_owned()
        };
        let default_model_id = settings.as_ref().and_then(|settings| {
            (settings.get("defaultProvider")?.as_str()? == "radius")
                .then(|| settings.get("defaultModel")?.as_str().map(str::to_owned))
                .flatten()
                .filter(|id| !id.is_empty())
        });
        Some(Self {
            source: Some(path.to_owned()),
            configured: configured || default_model_id.is_some(),
            settings: ProfileSettings {
                gateway,
                default_model_id,
            },
        })
    }

    pub(crate) fn default_model(&self) -> Option<String> {
        self.settings
            .default_model_id
            .as_ref()
            .map(|id| format!("radius:{id}"))
    }
}

pub(crate) struct RadiusStartup {
    pub gateway: Arc<RadiusGateway>,
    pub state_dir: PathBuf,
    pub entry: String,
    profile: Option<PiRadiusProfile>,
}

impl RadiusStartup {
    pub(crate) fn from_config(
        config: &OpiConfig,
        opi_dir: &Path,
    ) -> Result<Option<Self>, ProviderBuildError> {
        // Existing explicit opi profiles keep ownership of their registered id.
        if config.providers.custom.contains_key("radius")
            || config.providers.openai_compatible.contains_key("radius")
        {
            return Ok(None);
        }
        let profile = config.pi_radius.clone();
        let selected = config.defaults.model.starts_with("radius:");
        let available = profile.as_ref().is_some_and(|profile| {
            profile.configured
                || profile.source.as_ref().is_some_and(|dir| {
                    pi_credential(dir).ok().flatten().is_some()
                        || pi_catalog(dir).ok().flatten().is_some()
                })
        });
        if !selected && !available && std::env::var_os("RADIUS_API_KEY").is_none() {
            return Ok(None);
        }
        let base = profile
            .as_ref()
            .map_or(BASE_URL, |profile| profile.settings.gateway.as_str());
        let client = opi_ai::http::HttpClientBuilder::new()
            // An OAuth refresh carries its secret in the POST body.
            .redirects(opi_ai::http::RedirectPolicy::None)
            .build()
            .map_err(|_| {
                ProviderBuildError::Config("could not initialize Radius transport".into())
            })?;
        let gateway = Arc::new(RadiusGateway::new(base, Arc::new(client))?);
        let origin_id = format!("{:x}", Sha256::digest(gateway.origin().as_bytes()));
        Ok(Some(Self {
            gateway,
            state_dir: opi_dir.join("radius").join(&origin_id),
            entry: format!("radius:{origin_id}"),
            profile,
        }))
    }

    /// Restore the Pi directory and attempt to adopt its saved account.
    /// The opi directory and keychain are the only write destinations.
    pub(crate) async fn import(
        &self,
        opi_dir: &Path,
        models: &mut opi_ai::Models,
        store: &KeychainCredentialStore,
        catalog_missing: bool,
    ) -> Result<bool, ProviderBuildError> {
        let Some(profile) = &self.profile else {
            return Ok(true);
        };
        let mut pending = false;
        if let Some(source) = &profile.source {
            let receipt = self.state_dir.join(IMPORT_RECEIPT);
            let adopted = tokio::fs::try_exists(&receipt)
                .await
                .map_err(|_| state_error())?;
            let mut imported = false;
            if catalog_missing && let Ok(Some(entry)) = pi_catalog(source) {
                // Even an explicitly empty Pi catalog is authoritative.
                imported = models
                    .import_radius_models_store(&json_bytes(&entry)?)
                    .await
                    .map_err(|_| catalog_error())?;
            }
            if !adopted || (catalog_missing && !imported) {
                match pi_credential(source) {
                    Ok(Some(entry)) => {
                        if catalog_missing && !imported {
                            models
                                .import_radius_catalog(&json_bytes(&entry)?)
                                .await
                                .map_err(|_| catalog_error())?;
                        }
                        if !adopted {
                            if let Some(credential) = self.to_credential(&entry)
                                && adopt_account(store, credential).await
                            {
                                // Durable local writes precede the first turn.
                                // An explicit logout cannot reimport the old entry.
                                write_once(&receipt, &[]).await?;
                            } else {
                                pending = true;
                            }
                        }
                    }
                    Err(()) if !adopted => pending = true,
                    _ => {}
                }
            }
        }
        write_once(&opi_dir.join(PROFILE_FILE), &json_bytes(&profile.settings)?).await?;
        Ok(!pending)
    }

    fn to_credential(&self, entry: &Value) -> Option<Credential> {
        let secret = |name| {
            entry
                .get(name)?
                .as_str()
                .filter(|s| !s.is_empty() && s.bytes().all(|byte| byte.is_ascii_graphic()))
                .map(|s| secrecy::SecretString::from(s.to_owned()))
        };
        match entry.get("type")?.as_str()? {
            "oauth" => {
                if let Some(base) = entry.pointer("/gatewayConfig/baseUrl")
                    && !base
                        .as_str()
                        .is_some_and(|base| self.gateway.owns_url(base))
                {
                    return None;
                }
                // Pi persisted a deadline already shortened by one minute.
                // Rust stores the true expiry and applies that same margin.
                let expires = i128::from(entry.get("expires")?.as_i64()?) + 60_000;
                let expires_at =
                    time::OffsetDateTime::from_unix_timestamp_nanos(expires * 1_000_000).ok()?;
                Some(Credential::OAuthToken {
                    access: secret("access")?,
                    refresh: secret("refresh")?,
                    expires_at: Some(expires_at),
                    account_id: entry
                        .get("accountId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    base_url: None,
                    client_id: None,
                    enterprise_domain: None,
                    available_model_ids: None,
                    available_classifier_model_ids: None,
                    scopes: None,
                })
            }
            "api_key" if !entry.get("key")?.as_str()?.starts_with('!') => Some(Credential::ApiKey(
                ApiKeyCredential::new(Some(secret("key")?), Default::default()),
            )),
            _ => None,
        }
    }
}

async fn adopt_account(store: &KeychainCredentialStore, credential: Credential) -> bool {
    let update = CredentialMutationOp::Update(Box::new(move |_slot, current| {
        Box::pin(async move {
            Ok(if current.is_some() {
                MutationDecision::Keep
            } else {
                MutationDecision::Write(credential)
            })
        })
    }));
    store.modify("radius", update).await.is_ok_and(|receipt| {
        matches!(
            receipt.outcome,
            MutationOutcome::Written { .. } | MutationOutcome::Unchanged { .. }
        )
    })
}

fn read_json(path: &Path) -> Result<Option<Value>, ()> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
            .map(Some)
            .map_err(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn pi_credential(dir: &Path) -> Result<Option<Value>, ()> {
    if let Some(mut auth) = read_json(&dir.join("auth.json"))? {
        return Ok(auth.as_object_mut().ok_or(())?.remove("radius"));
    }
    if let Some(mut oauth) = read_json(&dir.join("oauth.json"))?
        .and_then(|mut value| value.as_object_mut()?.remove("radius"))
    {
        oauth
            .as_object_mut()
            .ok_or(())?
            .entry("type")
            .or_insert_with(|| "oauth".into());
        return Ok(Some(oauth));
    }
    Ok(read_json(&dir.join("settings.json"))?.and_then(|settings| {
        Some(serde_json::json!({"type": "api_key", "key": settings.pointer("/apiKeys/radius")?.as_str()?}))
    }))
}

fn pi_catalog(dir: &Path) -> Result<Option<Value>, ()> {
    Ok(read_json(&dir.join("models-store.json"))?
        .and_then(|mut store| store.as_object_mut()?.remove("radius")))
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>, ProviderBuildError> {
    serde_json::to_vec(value).map_err(|_| state_error())
}

fn state_error() -> ProviderBuildError {
    ProviderBuildError::Config("could not persist Radius migration state".into())
}

fn catalog_error() -> ProviderBuildError {
    ProviderBuildError::Config("could not persist the Pi Radius model directory".into())
}

async fn write_once(path: &Path, bytes: &[u8]) -> Result<(), ProviderBuildError> {
    if tokio::fs::try_exists(path)
        .await
        .map_err(|_| state_error())?
    {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Err(state_error());
    };
    let path = path.to_owned();
    let parent = parent.to_owned();
    let bytes = bytes.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        std::fs::create_dir_all(&parent).map_err(|_| state_error())?;
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| state_error())?;
        file.write_all(&bytes).map_err(|_| state_error())?;
        file.as_file().sync_all().map_err(|_| state_error())?;
        match file.persist_noclobber(path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) => Err(state_error()),
        }
    })
    .await
    .map_err(|_| state_error())?
}
