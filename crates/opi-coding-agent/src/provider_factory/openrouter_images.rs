//! Product OpenRouter image catalog and transport policy.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use opi_ai::api::openrouter_images::OPENROUTER_IMAGES_API_ID;
use opi_ai::catalog::{CatalogOperation, CatalogRecord};
use opi_ai::images::ImageModelRecord;
use opi_ai::{Models, ModelsError};

use super::{
    CredentialAuthResolver, CredentialResolver, ProviderBuildError, build_proxied_client,
    openrouter_headers, route_auth_resolver,
};
use crate::config::OpiConfig;
use crate::credential_store::{KeychainCredentialStore, ResolvedApiKey};
use crate::remote_catalog::{OpenRouterAccount, openrouter_root};

pub(crate) const PROVIDER: &str = "openrouter";

pub(crate) struct OpenRouterImages {
    user_dir: PathBuf,
    base_url: String,
    headers: Vec<(String, Option<String>)>,
    auth: Arc<CredentialAuthResolver>,
}

impl OpenRouterImages {
    pub(crate) fn register(
        models: &mut Models,
        config: &OpiConfig,
        user_dir: &Path,
        store: Arc<KeychainCredentialStore>,
    ) -> Result<Self, ProviderBuildError> {
        let auth = route_auth_resolver(config, PROVIDER, &CredentialResolver::production(store));
        let profile = &config.providers.openrouter;
        let base_url = format!("{}/v1", openrouter_root(profile.base_url.as_deref()));
        let headers = openrouter_headers(profile)
            .into_iter()
            .map(|(name, value)| (name, Some(value)))
            .collect::<Vec<_>>();
        let client = build_proxied_client(profile.proxy.as_ref())?;
        opi_ai::providers::collection::register_openrouter_images(
            models,
            &client,
            auth.clone(),
            &base_url,
            &headers,
        )
        .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
        Ok(Self {
            user_dir: user_dir.to_path_buf(),
            base_url,
            headers,
            auth,
        })
    }

    async fn key(&self) -> Result<Option<ResolvedApiKey>, ModelsError> {
        self.auth
            .key()
            .await
            .map_err(|error| ModelsError::AuthResolution {
                provider: PROVIDER.into(),
                error: Box::new(error),
            })
    }

    fn cached(&self, key: ResolvedApiKey) -> Option<Vec<ImageModelRecord>> {
        // /models/user filters and reprices chat only. Image records are public
        // catalog data, but the snapshot must still match this account and endpoint.
        let account = OpenRouterAccount::new(Some(&self.base_url), key.value);
        match account.cached_records(&self.user_dir) {
            Ok(Some(records)) => {
                let images = records
                    .into_iter()
                    .filter_map(|record| {
                        let CatalogRecord::Image(mut model) = record else {
                            return None;
                        };
                        if model.provider_id != PROVIDER
                            || model.api.as_str() != OPENROUTER_IMAGES_API_ID
                        {
                            return None;
                        }
                        model.base_url.clone_from(&self.base_url);
                        model.headers.clone_from(&self.headers);
                        Some(model)
                    })
                    .collect::<Vec<_>>();
                (!images.is_empty()).then_some(images)
            }
            Ok(None) => None,
            Err(_) => {
                tracing::warn!("could not read the cached OpenRouter image catalog");
                None
            }
        }
    }

    pub(crate) async fn available(
        &self,
        models: &Models,
    ) -> Result<Vec<ImageModelRecord>, ModelsError> {
        let Some(key) = self.key().await? else {
            return Ok(Vec::new());
        };
        Ok(self.cached(key).unwrap_or_else(|| {
            models
                .get_models_of_type(CatalogOperation::Image, Some(PROVIDER))
                .into_iter()
                .filter_map(|record| match record {
                    CatalogRecord::Image(model) => Some(model),
                    _ => None,
                })
                .collect()
        }))
    }

    pub(crate) async fn find(
        &self,
        models: &Models,
        id: &str,
    ) -> Result<ImageModelRecord, ModelsError> {
        if OpenRouterAccount::has_cache(&self.user_dir)
            && let Some(records) = self.key().await?.and_then(|key| self.cached(key))
        {
            return records
                .into_iter()
                .find(|record| record.id == id)
                .ok_or_else(|| ModelsError::NotAnImageModel {
                    provider: PROVIDER.into(),
                    id: id.into(),
                });
        }
        models.image_model(PROVIDER, id)
    }
}
