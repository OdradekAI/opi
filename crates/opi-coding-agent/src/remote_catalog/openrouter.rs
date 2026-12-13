//! OpenRouter catalog refresh and account-specific publication.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use opi_ai::auth::{AuthResolver, ResolvedAuth};
use opi_ai::catalog::{
    Catalog, CatalogModel, CatalogOperation, CatalogRecord, ModelsStore, ModelsStoreEntry,
    ModelsStoreError, personalize_openrouter_catalog,
};
use opi_ai::http::HttpClient;
use opi_ai::provider::operation::SimpleOptions;
use opi_ai::provider::{
    AttemptContext, EventStream, PayloadVariant, Provider, ProviderError, ProviderErrorSummary,
    Request, validate_request_for_model,
};
use opi_ai::{BoxAuthFuture, ModelInfo, Models, WireApi};
use reqwest::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{
    BUILTIN_GENERATED_AT, RefreshError, RemoteCatalog, ShardError, decode_records, now_ms,
    refresh_store, shard_rows, source_modification,
};

const ID: &str = "openrouter";
const CACHE_DIR: &str = "openrouter-catalogs";

pub(crate) struct OpenRouterAccount {
    base_url: String,
    key: SecretString,
}

impl OpenRouterAccount {
    pub(crate) fn new(configured_base: Option<&str>, key: SecretString) -> Self {
        Self {
            base_url: format!("{}/v1", openrouter_root(configured_base)),
            key,
        }
    }

    pub(crate) fn has_cache(user_dir: &Path) -> bool {
        user_dir.join(CACHE_DIR).is_dir()
    }

    pub(super) fn path(&self, user_dir: &Path) -> PathBuf {
        let scope = account_scope(&self.base_url, &self.key);
        user_dir.join(CACHE_DIR).join(format!("{scope}.json"))
    }

    pub(crate) fn cached_models(
        &self,
        user_dir: &Path,
    ) -> Result<Option<Vec<ModelInfo>>, ModelsStoreError> {
        Ok(self.cached_records(user_dir)?.map(chat_models))
    }

    pub(crate) fn cached_records(
        &self,
        user_dir: &Path,
    ) -> Result<Option<Vec<CatalogRecord>>, ModelsStoreError> {
        let mut snapshot = ModelsStore::open(self.path(user_dir))?.snapshot();
        Ok(snapshot
            .catalogs
            .remove(ID)
            .filter(|entry| !entry.models.is_empty())
            .map(|entry| entry.models))
    }

    pub(super) fn scope(&self) -> String {
        account_scope(&self.base_url, &self.key)
    }
}

fn chat_models(records: Vec<CatalogRecord>) -> Vec<ModelInfo> {
    records
        .into_iter()
        .filter_map(|record| {
            let CatalogRecord::Chat(mut model) = record else {
                return None;
            };
            if !matches!(
                model.wire_api,
                WireApi::OpenAiCompletions | WireApi::AnthropicMessages
            ) {
                return None;
            }
            // The account endpoint and headers come from local product configuration.
            model.base_url = None;
            model.headers.clear();
            Some(*model)
        })
        .collect()
}

pub(crate) fn builtin_chat_models() -> Vec<ModelInfo> {
    static MODELS: OnceLock<Vec<ModelInfo>> = OnceLock::new();
    MODELS
        .get_or_init(|| {
            let catalog = Catalog::builtin().expect("validated bundled catalog");
            let records = catalog
                .models(ID, CatalogOperation::Chat)
                .into_iter()
                .flatten()
                .map(|model| {
                    CatalogRecord::Chat(Box::new(
                        model
                            .to_chat_model_info()
                            .expect("validated OpenRouter model"),
                    ))
                })
                .collect();
            chat_models(records)
        })
        .clone()
}

pub(crate) fn openrouter_root(configured: Option<&str>) -> &str {
    let base = configured
        .unwrap_or("https://openrouter.ai/api")
        .trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base)
}

fn account_scope(base_url: &str, key: &SecretString) -> String {
    let mut digest = Sha256::new();
    digest.update(b"opi openrouter catalog v1\0");
    digest.update((base_url.len() as u64).to_be_bytes());
    digest.update(base_url.as_bytes());
    digest.update(key.expose_secret().as_bytes());
    hex::encode(digest.finalize())
}

// The startup and first-login refresh both publish here. The account bound
// to a loaded or published catalog stays fixed for this session, and the
// initial and refreshed slices remain valid for existing borrowed readers.
#[derive(Clone, Default)]
pub(crate) struct OpenRouterSessionCatalog {
    initial_scope: Option<String>,
    published: Arc<OnceLock<PublishedCatalog>>,
    selected: Arc<Mutex<Option<String>>>,
}

struct PublishedCatalog {
    scope: String,
    models: Vec<ModelInfo>,
}

impl OpenRouterSessionCatalog {
    fn scope(&self) -> Option<&str> {
        self.published
            .get()
            .map(|catalog| catalog.scope.as_str())
            .or(self.initial_scope.as_deref())
    }

    pub(crate) fn track_selection<T, E>(
        &self,
        spec: &str,
        select: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        // Model selection and catalog publication agree on the selected row.
        // The lock is held only over local validation and state replacement.
        let mut selected = self.selected.lock().expect("OpenRouter selection lock");
        let result = select()?;
        *selected = spec.strip_prefix("openrouter:").map(str::to_owned);
        Ok(result)
    }

    pub(super) fn publish(
        &self,
        account: &OpenRouterAccount,
        models: &Models,
        mut updated: Vec<ModelInfo>,
    ) {
        let scope = account.scope();
        if self.published.get().is_some() || self.scope().is_some_and(|current| current != scope) {
            return;
        }
        let selected = self.selected.lock().expect("OpenRouter selection lock");
        if let Some(id) = selected.as_deref()
            && !updated.iter().any(|model| model.id == id)
            && let Some(model) = models.get_model(ID, id)
        {
            updated.push(model);
        }
        let _ = self.published.set(PublishedCatalog {
            scope,
            models: updated,
        });
    }

    pub(crate) fn bind(
        configured_base: Option<&str>,
        inner: Box<dyn Provider>,
        auth: Arc<dyn AuthResolver>,
        cached: Option<(OpenRouterAccount, Vec<ModelInfo>)>,
    ) -> (Box<dyn Provider>, Arc<dyn AuthResolver>, Self) {
        let (initial_scope, initial_models) = cached.map_or((None, None), |(account, models)| {
            (Some(account.scope()), Some(models))
        });
        let catalog = Self {
            initial_scope,
            ..Self::default()
        };
        let route = OpenRouterCatalogRoute {
            inner,
            initial_models,
            catalog: catalog.clone(),
        };
        let auth = AccountCatalogAuth {
            base_url: format!("{}/v1", openrouter_root(configured_base)),
            inner: auth,
            catalog: catalog.clone(),
        };
        (Box::new(route), Arc::new(auth), catalog)
    }
}

struct OpenRouterCatalogRoute {
    inner: Box<dyn Provider>,
    initial_models: Option<Vec<ModelInfo>>,
    catalog: OpenRouterSessionCatalog,
}

impl Provider for OpenRouterCatalogRoute {
    fn id(&self) -> &str {
        ID
    }

    fn models(&self) -> &[ModelInfo] {
        self.catalog
            .published
            .get()
            .map(|catalog| catalog.models.as_slice())
            .or(self.initial_models.as_deref())
            .unwrap_or_else(|| self.inner.models())
    }

    fn replace_model_catalog(&mut self, models: Vec<ModelInfo>) -> Result<(), ProviderError> {
        let mut ids = HashSet::new();
        for model in &models {
            model.validate().map_err(|error| {
                ProviderError::Config(ProviderErrorSummary::sanitized(error.to_string()))
            })?;
            self.validate_simple_options(model, &SimpleOptions::default())?;
            if !ids.insert(model.id.as_str()) {
                return Err(ProviderError::Config(ProviderErrorSummary::sanitized(
                    "duplicate OpenRouter model ID",
                )));
            }
        }
        self.initial_models = Some(models);
        Ok(())
    }

    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        options: &SimpleOptions,
    ) -> Result<(), ProviderError> {
        self.inner.validate_simple_options(model, options)
    }

    fn prepare_simple_request(&self, model: &ModelInfo, request: &mut Request) {
        self.inner.prepare_simple_request(model, request);
    }

    fn skips_shared_request_preparation(&self, model: &ModelInfo) -> bool {
        self.inner.skips_shared_request_preparation(model)
    }

    fn prepare_model_call(
        &self,
        model: &mut ModelInfo,
        auth: &mut ResolvedAuth,
    ) -> Result<Option<Arc<dyn Provider>>, ProviderError> {
        self.inner.prepare_model_call(model, auth)
    }

    fn stream_prepared(&self, request: Request, auth: ResolvedAuth) -> EventStream {
        let id = request
            .model
            .strip_prefix("openrouter:")
            .unwrap_or(&request.model);
        let Some(model) = self.models().iter().find(|model| model.id == id) else {
            let error = ProviderError::UnknownModel {
                provider_id: ID.into(),
                model_id: id.into(),
            };
            return Box::pin(futures_util::stream::once(async move { Err(error) }));
        };
        if let Err(error) = validate_request_for_model(ID, Some(model), &request) {
            return Box::pin(futures_util::stream::once(async move { Err(error) }));
        }
        self.inner.stream_model_resource_attempt(
            model.clone(),
            SimpleOptions::default(),
            request,
            auth,
            AttemptContext {
                invocation_id: String::new(),
                attempt: 1,
                max_attempts: 1,
                payload_variant: PayloadVariant::Ordinary,
            },
            None,
        )
    }

    fn stream_model_resource_attempt(
        &self,
        model: ModelInfo,
        options: SimpleOptions,
        request: Request,
        auth: ResolvedAuth,
        attempt: AttemptContext,
        resources: Option<opi_ai::codex_resources::CallResourceLease>,
    ) -> EventStream {
        self.inner
            .stream_model_resource_attempt(model, options, request, auth, attempt, resources)
    }
}

struct AccountCatalogAuth {
    base_url: String,
    inner: Arc<dyn AuthResolver>,
    catalog: OpenRouterSessionCatalog,
}

impl AuthResolver for AccountCatalogAuth {
    fn check_configuration(&self) -> Option<BoxAuthFuture<'_, Result<bool, ProviderError>>> {
        self.inner.check_configuration()
    }

    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async move {
            let auth = self.inner.resolve().await?;
            if self
                .catalog
                .scope()
                .is_some_and(|expected| account_scope(&self.base_url, &auth.secret) != expected)
            {
                return Err(ProviderError::Config(ProviderErrorSummary::sanitized(
                    "OpenRouter account changed. Reopen opi to use the current account's models.",
                )));
            }
            Ok(auth)
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenRouterRefreshError {
    #[error(transparent)]
    PublicShard(#[from] ShardError),
    #[error(transparent)]
    UserModels(#[from] ProviderError),
    #[error(transparent)]
    Store(#[from] RefreshError),
    #[error("could not load the built-in OpenRouter catalog")]
    Builtin,
}

impl RemoteCatalog {
    pub(crate) async fn refresh_openrouter(
        &self,
        user_dir: &Path,
        account: &OpenRouterAccount,
        client: &HttpClient,
        token: &CancellationToken,
    ) -> Result<Vec<ModelInfo>, OpenRouterRefreshError> {
        let (_lock, store) = refresh_store(&account.path(user_dir))?;
        // Each account refresh takes a fresh public baseline without a conditional request.
        let response = self.request(ID, None).await?;
        let overlay = match response.status() {
            StatusCode::NOT_FOUND | StatusCode::NOT_IMPLEMENTED => Vec::new(),
            status if status.is_success() => {
                let modified = source_modification(&response);
                let body = response.json().await.map_err(|_| ShardError::Invalid)?;
                let rows = shard_rows(ID, body)?;
                if modified > BUILTIN_GENERATED_AT {
                    rows
                } else {
                    Vec::new()
                }
            }
            status => {
                return Err(ShardError::Status {
                    status: status.as_u16(),
                    checked_at: now_ms(),
                }
                .into());
            }
        };
        let models = personalize_openrouter_catalog(
            candidate_catalog(overlay)?,
            &account.base_url,
            Some(&account.key),
            client,
            token.clone(),
        )
        .await?;
        let models = decode_records(ID, models.into_iter().map(|model| model.raw).collect())?;
        let entry = ModelsStoreEntry {
            models,
            checked_at: Some(now_ms()),
            ..Default::default()
        };
        let mut committed = store
            .begin_with(token.clone())
            .commit(HashMap::from([(ID.to_owned(), entry)]))
            .await
            .map_err(RefreshError::from)?;
        Ok(committed
            .catalogs
            .remove(ID)
            .map_or_else(Vec::new, |entry| chat_models(entry.models)))
    }
}

fn candidate_catalog(
    overlay: Vec<serde_json::Value>,
) -> Result<Vec<CatalogModel>, OpenRouterRefreshError> {
    let builtin = Catalog::builtin().map_err(|_| OpenRouterRefreshError::Builtin)?;
    let mut models = [
        CatalogOperation::Chat,
        CatalogOperation::Image,
        CatalogOperation::Classifier,
    ]
    .into_iter()
    .flat_map(|operation| builtin.models(ID, operation).into_iter().flatten())
    .cloned()
    .collect::<Vec<_>>();
    let mut positions = models
        .iter()
        .enumerate()
        .map(|(index, model)| ((model.operation, model.id.clone()), index))
        .collect::<HashMap<_, _>>();
    for mut row in overlay {
        let fields = row.as_object_mut().ok_or(ShardError::Invalid)?;
        fields.entry("type").or_insert_with(|| "chat".into());
        // Older shards omit the chat type, and nonchat rows can omit cost.
        // The bundled-row parser takes all four rates, including placeholders.
        fields.entry("cost").or_insert_with(|| {
            serde_json::json!({
                "input": -1, "output": -1, "cacheRead": -1, "cacheWrite": -1,
            })
        });
        let model = CatalogModel::parse(ID, &row).map_err(|_| ShardError::Invalid)?;
        let index = *positions
            .entry((model.operation, model.id.clone()))
            .or_insert(models.len());
        if index == models.len() {
            models.push(model);
        } else {
            models[index] = model;
        }
    }
    Ok(models)
}

#[cfg(test)]
mod tests;
