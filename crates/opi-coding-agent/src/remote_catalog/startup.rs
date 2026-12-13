use std::collections::HashMap;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;

use super::{OpenRouterSessionCatalog, REFRESH_TIMEOUT, RemoteCatalog, overlay_chat};
use crate::config::OpiConfig;
use crate::credential_store::{CredentialResolver, KeychainCredentialStore};
use crate::provider_factory::{
    build_proxied_client, configured_remote_catalog_providers, openrouter_account,
};
use opi_ai::{ModelInfo, Models};
use reqwest::Url;
use tokio_util::sync::CancellationToken;

/// Catalog transport for the terminal product. The replay transport only
/// accepts a local HTTP peer, with redirects and proxies disabled.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum PublicCatalogEndpoint {
    Production,
    Loopback(SocketAddrV4),
}

impl PublicCatalogEndpoint {
    fn remote(self) -> Option<RemoteCatalog> {
        match self {
            Self::Production => RemoteCatalog::production().ok(),
            Self::Loopback(addr) if *addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0 => {
                RemoteCatalog::new(
                    Url::parse(&format!("http://{addr}/")).expect("valid loopback origin"),
                )
                .ok()
            }
            Self::Loopback(_) => None,
        }
    }
}

/// Startup reads use the cache immediately. Only an admitted live session
/// drives this optional refresh, with the same routes and credential owner.
#[doc(hidden)]
pub struct StartupPublicCatalog {
    pub(crate) config: OpiConfig,
    pub(crate) user_dir: PathBuf,
    pub(crate) store: Arc<KeychainCredentialStore>,
    pub(crate) baselines: HashMap<String, Vec<ModelInfo>>,
    pub(crate) openrouter: Option<OpenRouterSessionCatalog>,
}

impl StartupPublicCatalog {
    pub(crate) fn openrouter(&self) -> Option<StartupOpenRouterCatalog> {
        Some(StartupOpenRouterCatalog {
            config: self.config.clone(),
            user_dir: self.user_dir.clone(),
            store: self.store.clone(),
            catalog: self.openrouter.clone()?,
        })
    }

    pub(crate) async fn refresh(
        self,
        endpoint: PublicCatalogEndpoint,
        models: Arc<Models>,
        overrides: Vec<(String, ModelInfo)>,
        cancel: CancellationToken,
    ) {
        let refresh = async {
            let Some(remote) = endpoint.remote() else {
                return;
            };
            let mut providers =
                configured_remote_catalog_providers(&self.config, self.store.as_ref()).await;
            providers.retain(|id| self.baselines.contains_key(id));
            let Ok(report) = remote
                .refresh(&self.user_dir, &providers, false, &cancel)
                .await
            else {
                return;
            };
            let mut catalogs = HashMap::new();
            for (id, mut baseline) in self.baselines {
                if !report.published.contains_key(&id) {
                    continue;
                }
                if let Some(updated) = overlay_chat(&id, &baseline, &report.published) {
                    baseline = updated;
                }
                if let Some(route) = models.registry().get_provider(&id) {
                    // A model already selected from the startup cache must
                    // still be callable through this session after withdrawal.
                    let accepted = baseline
                        .iter()
                        .map(|model| model.id.as_str())
                        .collect::<std::collections::HashSet<_>>();
                    let previously_available: Vec<_> = route
                        .models()
                        .iter()
                        .filter(|model| !accepted.contains(model.id.as_str()))
                        .cloned()
                        .collect();
                    baseline.extend(previously_available);
                }
                for (_, model) in overrides.iter().filter(|(provider, _)| provider == &id) {
                    if let Some(existing) = baseline.iter_mut().find(|item| item.id == model.id) {
                        *existing = model.clone();
                    } else {
                        baseline.push(model.clone());
                    }
                }
                catalogs.insert(id, baseline);
            }
            models.publish_startup_chat_catalogs(catalogs);
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = tokio::time::timeout(REFRESH_TIMEOUT, refresh) => {}
        }
    }
}

#[derive(Clone)]
pub(crate) struct StartupOpenRouterCatalog {
    config: OpiConfig,
    user_dir: PathBuf,
    store: Arc<KeychainCredentialStore>,
    catalog: OpenRouterSessionCatalog,
}

impl StartupOpenRouterCatalog {
    pub(crate) async fn refresh(
        &self,
        endpoint: PublicCatalogEndpoint,
        models: &Models,
        overrides: &[(String, ModelInfo)],
        cancel: CancellationToken,
    ) {
        let refresh = async {
            let resolver = CredentialResolver::production(self.store.clone());
            let Ok(Some(account)) = openrouter_account(&self.config, &resolver).await else {
                return;
            };
            let Some(remote) = endpoint.remote() else {
                return;
            };
            let Ok(client) = build_proxied_client(self.config.providers.openrouter.proxy.as_ref())
            else {
                return;
            };
            let Ok(mut updated) = remote
                .refresh_openrouter(&self.user_dir, &account, &client, &cancel)
                .await
            else {
                return;
            };

            // A key change during the fetch cannot publish the old catalog
            // into the new account's session. The persisted snapshot is scoped.
            let Ok(Some(current)) = openrouter_account(&self.config, &resolver).await else {
                return;
            };
            if current.scope() != account.scope() || cancel.is_cancelled() {
                return;
            }
            for (_, model) in overrides
                .iter()
                .filter(|(provider, _)| provider == "openrouter")
            {
                if let Some(existing) = updated.iter_mut().find(|item| item.id == model.id) {
                    *existing = model.clone();
                } else {
                    updated.push(model.clone());
                }
            }
            self.catalog.publish(&account, models, updated);
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = tokio::time::timeout(REFRESH_TIMEOUT, refresh) => {}
        }
    }
}

/// Poll refresh alongside the foreground mode. Leaving the mode drops the
/// refresh and releases the cache writer lock before session resource cleanup.
pub(crate) async fn while_refreshing<T>(
    session: impl Future<Output = T>,
    refresh: impl Future<Output = ()>,
) -> T {
    tokio::pin!(session);
    tokio::select! {
        biased;
        result = &mut session => result,
        () = refresh => session.await,
    }
}
