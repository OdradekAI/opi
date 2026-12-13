//! Classifier routes in the product session, independent of chat selection.

use std::path::Path;
use std::sync::Arc;

use opi_ai::providers::collection::{
    ClassifierRouteConfig, register_host_classifiers, register_radius_classifiers,
};
use opi_ai::{CredentialStore, Models, ModelsStore};

use super::{
    OPENROUTER, ProviderBuildError, RadiusStartup, build_proxied_client, openrouter_headers,
    remote_catalog,
};
use crate::config::OpiConfig;

pub(crate) fn register_product_classifiers(
    models: &mut Models,
    config: &OpiConfig,
    user_dir: &Path,
    store: Arc<dyn CredentialStore>,
    has_radius_route: bool,
) {
    if let Err(error) = register_static(models, config, &store) {
        tracing::warn!(%error, "could not register builtin classifier routes");
    }
    if has_radius_route && let Err(error) = register_radius(models, config, user_dir, store) {
        tracing::warn!(%error, "could not register Radius classifier routes");
    }
}

fn register_static(
    models: &mut Models,
    config: &OpiConfig,
    store: &Arc<dyn CredentialStore>,
) -> Result<(), ProviderBuildError> {
    let client = build_proxied_client(None)?;
    let providers = &config.providers;
    let openrouter_url = providers
        .openrouter
        .base_url
        .as_deref()
        .map(|url| format!("{}/v1", remote_catalog::openrouter_root(Some(url))));
    let openrouter_headers = openrouter_headers(&providers.openrouter);
    for provider in [
        "typesafe",
        OPENROUTER,
        "opencode",
        "vercel-ai-gateway",
        "openai",
        "cloudflare-workers-ai",
    ] {
        if providers.custom.contains_key(provider) {
            continue;
        }
        let override_profile = providers.openai_compatible.get(provider);
        let (base_url, env, proxy, headers) = match provider {
            OPENROUTER => (
                openrouter_url.as_deref(),
                providers.openrouter.api_key_env.as_str(),
                &providers.openrouter.proxy,
                openrouter_headers.as_slice(),
            ),
            "openai" => (
                providers.openai.base_url.as_deref(),
                providers.openai.api_key_env.as_str(),
                &providers.openai.proxy,
                &[][..],
            ),
            _ => override_profile.map_or((None, "", &None, &[][..]), |profile| {
                (
                    (!profile.base_url.is_empty()).then_some(profile.base_url.as_str()),
                    profile.api_key_env.as_str(),
                    &profile.proxy,
                    profile.extra_headers.as_slice(),
                )
            }),
        };
        let route = ClassifierRouteConfig {
            base_url,
            api_key_env: (!env.is_empty()).then_some(env),
            headers,
        };
        let client = proxy
            .as_ref()
            .map_or_else(|| Ok(client.clone()), |p| build_proxied_client(Some(p)));
        let result = client.and_then(|client| {
            register_host_classifiers(models, &client, store.clone(), provider, route)
                .map_err(|error| ProviderBuildError::Config(error.to_string()))
        });
        if let Err(error) = result {
            tracing::warn!(%error, provider, "could not register classifier route");
        }
    }
    Ok(())
}

fn register_radius(
    models: &mut Models,
    config: &OpiConfig,
    user_dir: &Path,
    store: Arc<dyn CredentialStore>,
) -> Result<(), ProviderBuildError> {
    let Some(radius) = RadiusStartup::from_config(config, user_dir)? else {
        return Ok(());
    };
    let catalog = ModelsStore::open(radius.state_dir.join("models-store.json")).map_err(|_| {
        ProviderBuildError::Config("could not read the Radius classifier catalog".into())
    })?;
    if let Some(entry) = catalog.snapshot().catalogs.get("radius") {
        register_radius_classifiers(models, &radius.gateway, store, &entry.models)
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
    }
    Ok(())
}
