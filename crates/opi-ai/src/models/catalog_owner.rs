//! Dynamic catalog and publication ownership for the [`Models`](crate::models::Models) facade.

use super::*;

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::{StreamExt, stream::FuturesUnordered};

use crate::catalog::{
    CatalogPublisher, CatalogRecord, InMemoryModelsStore, ModelsStore, ModelsStoreEntry,
    RefreshGuard, StoreCommitError, StoreSnapshot,
};

/// Dynamic catalog and publication owner behind the [`Models`] facade.
///
/// Store restoration, source registration, publisher retention and
/// publication generations form one consistency boundary for refresh rounds.
pub(crate) struct CatalogOwner {
    storage: CatalogStorage,
    pub(crate) catalog_sources: Vec<std::sync::Arc<dyn crate::catalog::DynamicCatalogSource>>,
    pub(super) authenticated_catalogs: HashMap<String, AuthenticatedCatalogBinding>,
    pub(crate) catalog_publishers: HashMap<String, crate::catalog::CatalogPublisher>,
    pub(crate) dynamic_catalogs: HashMap<String, crate::catalog::ModelsStoreEntry>,
    pub(crate) publication_generation: Arc<()>,
}

enum CatalogStorage {
    Local,
    Memory(InMemoryModelsStore),
    File(ModelsStore),
}

impl CatalogStorage {
    fn begin_snapshot(
        &self,
        token: &CancellationToken,
    ) -> Option<(
        RefreshGuard,
        StoreSnapshot,
        HashMap<String, CatalogPublisher>,
    )> {
        match self {
            Self::Local => None,
            Self::Memory(store) => Some(store.begin_snapshot(token.clone())),
            Self::File(store) => Some(store.begin_snapshot(Some(token.clone()))),
        }
    }
}

#[derive(Clone)]
pub(super) struct AuthenticatedCatalogBinding {
    source: Arc<dyn crate::catalog::AuthenticatedCatalog>,
    pub(super) auth: Option<Arc<dyn AuthResolver>>,
}

impl CatalogOwner {
    pub(crate) fn new() -> Self {
        Self {
            storage: CatalogStorage::Local,
            catalog_sources: Vec::new(),
            authenticated_catalogs: HashMap::new(),
            catalog_publishers: HashMap::new(),
            dynamic_catalogs: HashMap::new(),
            publication_generation: Arc::new(()),
        }
    }

    fn publish_native(
        &mut self,
        registry: &mut ProviderRegistry,
        id: &str,
        update: Option<(ModelsStoreEntry, CatalogPublisher)>,
        token: &CancellationToken,
    ) -> bool {
        if let CatalogStorage::Memory(store) = &self.storage {
            if !store.write_provider(id, update.as_ref(), token) {
                return false;
            }
        } else if token.is_cancelled() {
            return false;
        }
        if let Some((entry, publisher)) = update {
            registry.set_dynamic_catalog(
                id,
                entry
                    .models
                    .iter()
                    .filter_map(|record| match record {
                        CatalogRecord::Chat(model) => Some(model.as_ref().clone()),
                        _ => None,
                    })
                    .collect(),
            );
            self.dynamic_catalogs.insert(id.to_owned(), entry);
            self.catalog_publishers.insert(id.to_owned(), publisher);
        } else {
            registry.remove_dynamic_catalog(id);
            self.dynamic_catalogs.remove(id);
            self.catalog_publishers.remove(id);
        }
        true
    }
}

impl Models {
    /// Publish one complete startup chat snapshot for the selected registered
    /// providers. The caller supplies only acknowledged catalogs. Existing
    /// dispatch routes, overrides and borrowed model records stay valid.
    /// Returns false for an invalid or previously published snapshot.
    #[doc(hidden)]
    pub fn publish_startup_chat_catalogs(&self, catalogs: HashMap<String, Vec<ModelInfo>>) -> bool {
        !catalogs.is_empty()
            && catalogs.iter().all(|(provider, models)| {
                self.registry.registry.get_provider(provider).is_some()
                    && validate_dynamic_catalog(provider, models).is_ok()
                    && models
                        .iter()
                        .all(|model| self.chat_model_admitted(provider, model))
            })
            && self.registry.registry.publish_startup_catalogs(catalogs)
    }

    /// The compatibility metadata associated with a provider, if any.
    pub fn compat(&self, provider_id: &str) -> Option<&CompatMetadata> {
        self.compat.get(provider_id)
    }

    /// Refresh selected active provider owners, restoring their cached records
    /// before optional concurrent provider work. `force` is interpreted by
    /// each source. Independent process-local catalogs publish as they complete.
    /// A file store or a round with a selected aggregate catalog source commits
    /// its snapshot as a unit. Failed owners retain their prior records and
    /// captured calls retain their frozen revisions.
    ///
    /// Radius reuses an OAuth credential until it reaches the flow's expiry
    /// margin. A rotation must commit before fetching the catalog, and the new
    /// access token must still be valid when the store acknowledges the write.
    pub async fn refresh(
        &mut self,
        options: ModelsRefreshOptions,
    ) -> Result<RefreshReport, ModelsError> {
        self.refresh_with(options, &CancellationToken::new()).await
    }

    /// Refresh with cancellation. Selected cached records restore before source
    /// work. Cancellation or supersession prevents pending work from publishing.
    /// Already acknowledged provider catalogs remain available, and a started
    /// OAuth rotation can finish persisting its credential.
    pub async fn refresh_with(
        &mut self,
        options: ModelsRefreshOptions,
        token: &CancellationToken,
    ) -> Result<RefreshReport, ModelsError> {
        let mut report = RefreshReport::default();
        let selected: BTreeSet<String> = self
            .provider_ids()
            .into_iter()
            .filter(|id| {
                options
                    .providers
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(*id))
            })
            .map(str::to_owned)
            .collect();
        if token.is_cancelled() {
            report.status = RefreshStatus::Cancelled;
            return Ok(report);
        }
        if selected.is_empty() {
            if !options.allow_network {
                report.status = RefreshStatus::OfflineRestored;
            }
            return Ok(report);
        }
        let generation = self.catalog_owner.publication_generation.clone();
        let staged = matches!(self.catalog_owner.storage, CatalogStorage::File(_))
            || self
                .catalog_owner
                .catalog_sources
                .iter()
                .any(|source| source.provider_ids().iter().any(|id| selected.contains(id)));
        // The complete persisted map remains the merge base even when this
        // instance restores only a subset or knows only some of its owners.
        let (guard, mut merged, mut publishers) = if let Some((guard, snapshot, publishers)) =
            self.catalog_owner.storage.begin_snapshot(token)
        {
            self.apply_selected_catalog_entries(&selected, &snapshot.catalogs, &publishers);
            for id in &selected {
                if let Some(entry) = self.catalog_owner.dynamic_catalogs.get(id) {
                    report.entries.push(RefreshReportEntry {
                        id: id.clone(),
                        outcome: RefreshOutcome::Restored {
                            models: entry.models.len(),
                        },
                    });
                }
            }
            (staged.then_some(guard), snapshot.catalogs, publishers)
        } else if staged {
            (
                None,
                self.catalog_owner.dynamic_catalogs.clone(),
                self.catalog_owner.catalog_publishers.clone(),
            )
        } else {
            (None, HashMap::new(), HashMap::new())
        };
        if !options.allow_network {
            report.status = RefreshStatus::OfflineRestored;
            return Ok(report);
        }
        publishers.retain(|provider, _| merged.contains_key(provider));
        let auth_owner = &self.auth_owner;
        let mut pending = FuturesUnordered::new();
        for id in &selected {
            let Some(provider) = self.registry.registry.get_provider_arc(id) else {
                continue;
            };
            let context = crate::catalog::CatalogRefreshContext {
                allow_network: true,
                force: options.force,
                providers: BTreeSet::from([id.clone()]),
                cancel: token.clone(),
            };
            let authenticated = self.catalog_owner.authenticated_catalogs.get(id).cloned();
            pending.push(async move {
                let result = fetch_provider_catalog(
                    provider.as_ref(),
                    auth_owner,
                    authenticated.as_ref(),
                    context,
                )
                .await;
                (id, authenticated, result)
            });
        }
        let first_native = report.entries.len();
        loop {
            let next = tokio::select! {
                biased;
                _ = token.cancelled() => None,
                next = pending.next() => next,
            };
            let Some((id, authenticated, result)) = next else {
                break;
            };
            let result = result.and_then(|entry| {
                if let (Some(_), Some(entry)) = (&authenticated, &entry) {
                    self.validate_catalog_entry(id, entry)?;
                }
                Ok(entry)
            });
            let update = match result {
                Ok(Some(entry)) => Some((
                    entry,
                    CatalogPublisher::Native {
                        scope: authenticated.map(|catalog| catalog.source.scope().to_owned()),
                    },
                )),
                Ok(None) if authenticated.is_some() => continue,
                Ok(None) => None,
                Err(error) => {
                    report.entries.push(RefreshReportEntry {
                        id: id.clone(),
                        outcome: RefreshOutcome::Failed(error),
                    });
                    continue;
                }
            };
            let mut models = update.as_ref().map_or(0, |(entry, _)| entry.models.len());
            if staged {
                if let Some((entry, publisher)) = update {
                    merged.insert(id.clone(), entry);
                    publishers.insert(id.clone(), publisher);
                } else {
                    // A source's ownership is limited to its declared scope.
                    let source_owned = matches!(publishers.get(id), Some(CatalogPublisher::Source { id: source_id })
                        if self.catalog_owner.catalog_sources.iter().any(|source| source.id() == source_id && source.provider_ids().contains(id)));
                    if source_owned {
                        models = merged.get(id).map_or(0, |entry| entry.models.len());
                    } else {
                        merged.remove(id);
                        publishers.remove(id);
                    }
                }
            } else if !self.catalog_owner.publish_native(
                &mut self.registry.registry,
                id,
                update,
                token,
            ) {
                break;
            }
            report.entries.push(RefreshReportEntry {
                id: id.clone(),
                outcome: RefreshOutcome::Published { models },
            });
        }
        drop(pending);
        // Completion order drives publication. Keep report iteration stable.
        report.entries[first_native..].sort_unstable_by(|left, right| left.id.cmp(&right.id));
        if token.is_cancelled() {
            report.status = RefreshStatus::Cancelled;
            return Ok(report);
        }
        if !staged {
            return Ok(report);
        }
        for source in &self.catalog_owner.catalog_sources {
            let source_selected: BTreeSet<String> = source
                .provider_ids()
                .iter()
                .filter(|id| selected.contains(*id))
                .cloned()
                .collect();
            if source_selected.is_empty() {
                continue;
            }
            let context = crate::catalog::CatalogRefreshContext {
                allow_network: true,
                force: options.force,
                providers: source_selected.clone(),
                cancel: token.clone(),
            };
            let result = tokio::select! {
                biased;
                _ = token.cancelled() => { report.status = RefreshStatus::Cancelled; return Ok(report); },
                result = source.fetch(context) => result,
            };
            match result {
                Ok(catalogs) => {
                    let error = catalogs
                        .keys()
                        .find(|id| !source.provider_ids().contains(id))
                        .map(|_| {
                            ProviderError::Config(ProviderErrorSummary::attested_static(
                                "catalog source returned an undeclared provider",
                            ))
                        })
                        .or_else(|| {
                            catalogs
                                .iter()
                                .filter(|(id, _)| source_selected.contains(*id))
                                .find_map(|(id, entry)| {
                                    self.validate_catalog_entry(id, entry).err()
                                })
                        });
                    if let Some(error) = error {
                        report.entries.push(RefreshReportEntry {
                            id: source.id().to_owned(),
                            outcome: RefreshOutcome::Failed(error),
                        });
                        continue;
                    }
                    let mut published = 0;
                    for (id, entry) in catalogs
                        .into_iter()
                        .filter(|(id, _)| source_selected.contains(id))
                    {
                        published += entry.models.len();
                        publishers.insert(
                            id.clone(),
                            crate::catalog::CatalogPublisher::Source {
                                id: source.id().to_owned(),
                            },
                        );
                        merged.insert(id, entry);
                    }
                    report.entries.push(RefreshReportEntry {
                        id: source.id().to_owned(),
                        outcome: RefreshOutcome::Published { models: published },
                    });
                }
                Err(error) => report.entries.push(RefreshReportEntry {
                    id: source.id().to_owned(),
                    outcome: RefreshOutcome::Failed(error),
                }),
            }
        }
        if token.is_cancelled() {
            report.status = RefreshStatus::Cancelled;
            return Ok(report);
        }
        if !Arc::ptr_eq(&generation, &self.catalog_owner.publication_generation) {
            report.status = RefreshStatus::Superseded;
            return Ok(report);
        }
        match guard {
            Some(guard) => match guard.commit_with_publishers(merged, publishers).await {
                Ok((commit, publishers)) => {
                    if token.is_cancelled() {
                        report.status = RefreshStatus::Cancelled;
                    } else if !Arc::ptr_eq(&generation, &self.catalog_owner.publication_generation)
                    {
                        report.status = RefreshStatus::Superseded;
                    } else {
                        self.apply_selected_catalog_entries(
                            &selected,
                            &commit.catalogs,
                            &publishers,
                        );
                    }
                }
                Err(StoreCommitError::Superseded { .. }) => {
                    report.status = RefreshStatus::Superseded
                }
                Err(StoreCommitError::Cancelled) => report.status = RefreshStatus::Cancelled,
                Err(StoreCommitError::Store(error)) => {
                    return Err(ModelsError::CatalogStore(error));
                }
            },
            None => self.apply_selected_catalog_entries(&selected, &merged, &publishers),
        }
        Ok(report)
    }

    /// Import the embedded chat catalog from a pre-ModelsStore Pi Radius OAuth
    /// entry. Pass the JSON object stored under `radius` in Pi's credential file.
    ///
    /// The import uses the registered builtin gateway's origin and performs no
    /// network or credential-store I/O. Only valid chat records are copied.
    /// An existing catalog, including an empty one, takes precedence. With an
    /// attached store, the new records appear in memory after its write
    /// succeeds. Without a store, the import lasts for this Models instance.
    ///
    /// Returns `true` when imported and `false` when there is no eligible
    /// catalog or another publication already advanced the store. Invalid JSON,
    /// catalog validation errors, and persistence errors are reported.
    #[cfg(feature = "builtins")]
    pub async fn import_radius_catalog(
        &mut self,
        pi_credential: &[u8],
    ) -> Result<bool, ModelsError> {
        self.import_radius_catalog_with(|origin| {
            crate::providers::pi_messages::RadiusGateway::legacy_catalog(origin, pi_credential)
        })
        .await
    }

    /// Import the entry under `radius` in Pi's `models-store.json`.
    /// Retains same-origin Radius chat and classifier records, including an
    /// explicitly empty directory. An existing Rust catalog takes precedence.
    /// The import performs no network or credential-store I/O.
    #[cfg(feature = "builtins")]
    pub async fn import_radius_models_store(
        &mut self,
        pi_entry: &[u8],
    ) -> Result<bool, ModelsError> {
        self.import_radius_catalog_with(|origin| {
            crate::providers::pi_messages::RadiusGateway::pi_store_catalog(origin, pi_entry)
        })
        .await
    }

    #[cfg(feature = "builtins")]
    async fn import_radius_catalog_with(
        &mut self,
        decode: impl FnOnce(&str) -> Result<Option<crate::catalog::ModelsStoreEntry>, ProviderError>,
    ) -> Result<bool, ModelsError> {
        const RADIUS: &str = "radius";
        let Some(binding) = self.catalog_owner.authenticated_catalogs.get(RADIUS) else {
            return Ok(false);
        };
        let (guard, mut catalogs, mut publishers) = if let Some((guard, snapshot, publishers)) =
            self.catalog_owner
                .storage
                .begin_snapshot(&CancellationToken::new())
        {
            (Some(guard), snapshot.catalogs, publishers)
        } else {
            (
                None,
                self.catalog_owner.dynamic_catalogs.clone(),
                self.catalog_owner.catalog_publishers.clone(),
            )
        };
        if catalogs.contains_key(RADIUS) {
            return Ok(false);
        }
        let scope = binding.source.scope();
        let Some(entry) = decode(scope)? else {
            return Ok(false);
        };
        self.validate_catalog_entry(RADIUS, &entry).map_err(|_| {
            ProviderError::Config(ProviderErrorSummary::attested_static(
                "invalid Radius legacy catalog",
            ))
        })?;
        catalogs.insert(RADIUS.into(), entry);
        publishers.insert(
            RADIUS.into(),
            crate::catalog::CatalogPublisher::Native {
                scope: Some(scope.to_owned()),
            },
        );
        if let Some(guard) = guard {
            (catalogs, publishers) = match guard.commit_with_publishers(catalogs, publishers).await
            {
                Ok((commit, publishers)) => (commit.catalogs, publishers),
                Err(StoreCommitError::Superseded { .. } | StoreCommitError::Cancelled) => {
                    return Ok(false);
                }
                Err(StoreCommitError::Store(error)) => {
                    return Err(ModelsError::CatalogStore(error));
                }
            };
        }
        self.apply_selected_catalog_entries(
            &BTreeSet::from([RADIUS.into()]),
            &catalogs,
            &publishers,
        );
        Ok(true)
    }

    pub(crate) fn clear_catalog_entry(&mut self, provider: &str) {
        self.catalog_owner.dynamic_catalogs.remove(provider);
        self.catalog_owner.catalog_publishers.remove(provider);
        self.catalog_owner.authenticated_catalogs.remove(provider);
        self.catalog_owner.publication_generation = Arc::new(());
    }

    pub(crate) fn catalog_record_registered(
        &self,
        provider: &str,
        record: &crate::catalog::CatalogRecord,
    ) -> bool {
        match record {
            crate::catalog::CatalogRecord::Chat(_) => {
                self.registry.registry.get_provider(provider).is_some()
            }
            crate::catalog::CatalogRecord::Image(model) => {
                model.provider_id == provider
                    && self
                        .operation_owner
                        .image_apis
                        .contains_key(&(provider.into(), model.api.clone()))
            }
            crate::catalog::CatalogRecord::Classifier(model) => {
                model.provider_id == provider
                    && self
                        .operation_owner
                        .classifier_apis
                        .contains_key(&(provider.into(), model.api.clone()))
            }
        }
    }

    fn catalog_record_admitted(
        &self,
        provider: &str,
        record: &crate::catalog::CatalogRecord,
    ) -> bool {
        if !self.catalog_record_registered(provider, record) {
            return false;
        }
        match record {
            crate::catalog::CatalogRecord::Chat(model) => self.chat_model_admitted(provider, model),
            _ => true,
        }
    }

    fn chat_model_admitted(&self, provider: &str, model: &ModelInfo) -> bool {
        self.registry
            .registry
            .get_provider(provider)
            .is_some_and(|owner| {
                // This existing pre-auth gate checks the real mapped route graph
                // without credentials or seed-model membership.
                owner
                    .validate_simple_options(model, &SimpleOptions::default())
                    .is_ok()
            })
    }

    fn apply_selected_catalog_entries(
        &mut self,
        selected: &BTreeSet<String>,
        entries: &HashMap<String, crate::catalog::ModelsStoreEntry>,
        publishers: &HashMap<String, crate::catalog::CatalogPublisher>,
    ) {
        for id in selected {
            let matches_scope = match publishers.get(id) {
                Some(crate::catalog::CatalogPublisher::Native { scope: Some(scope) }) => self
                    .catalog_owner
                    .authenticated_catalogs
                    .get(id)
                    .is_some_and(|catalog| catalog.source.scope() == scope),
                _ => true,
            };
            if let Some(entry) = entries.get(id).filter(|_| matches_scope) {
                let mut entry = entry.clone();
                let acknowledged_empty = entry.models.is_empty();
                entry
                    .models
                    .retain(|record| self.catalog_record_admitted(id, record));
                if !acknowledged_empty && entry.models.is_empty() {
                    // A stale nonempty catalog for retired API owners is not an
                    // authoritative empty publication by the replacement owner.
                    self.catalog_owner.dynamic_catalogs.remove(id);
                    self.catalog_owner.catalog_publishers.remove(id);
                    continue;
                }
                self.catalog_owner
                    .dynamic_catalogs
                    .insert(id.clone(), entry);
                if let Some(publisher) = publishers.get(id) {
                    self.catalog_owner
                        .catalog_publishers
                        .insert(id.clone(), publisher.clone());
                } else {
                    self.catalog_owner.catalog_publishers.remove(id);
                }
            } else {
                self.catalog_owner.dynamic_catalogs.remove(id);
                self.catalog_owner.catalog_publishers.remove(id);
            }
        }
        let chat = self
            .catalog_owner
            .dynamic_catalogs
            .iter()
            .filter(|(id, _)| self.registry.registry.get_provider(id).is_some())
            .map(|(id, entry)| {
                (
                    id.clone(),
                    entry
                        .models
                        .iter()
                        .filter_map(|record| match record {
                            crate::catalog::CatalogRecord::Chat(model) => {
                                Some(model.as_ref().clone())
                            }
                            _ => None,
                        })
                        .collect(),
                )
            })
            .collect();
        self.registry.registry.replace_all_dynamic_catalogs(chat);
    }

    fn validate_catalog_entry(
        &self,
        provider: &str,
        entry: &crate::catalog::ModelsStoreEntry,
    ) -> Result<(), ProviderError> {
        let invalid =
            |message: String| ProviderError::Config(ProviderErrorSummary::sanitized(message));
        crate::catalog::wire::validate_provider_entry(provider, entry).map_err(invalid)?;
        if self.registry.registry.get_provider(provider).is_none()
            && !self
                .operation_owner
                .image_apis
                .keys()
                .any(|(owner, _)| owner == provider)
            && !self
                .operation_owner
                .classifier_apis
                .keys()
                .any(|(owner, _)| owner == provider)
        {
            return Err(invalid(format!(
                "catalog contains unknown provider '{provider}'"
            )));
        }
        for record in &entry.models {
            if !self.catalog_record_admitted(provider, record) {
                return Err(invalid(format!(
                    "catalog model '{}:{}' has no registered {} route",
                    provider,
                    record.id(),
                    record.operation()
                )));
            }
        }
        Ok(())
    }

    /// Attach a persisted dynamic-catalog store. Restores happen at the next
    /// refresh round; nothing is fetched or written here.
    pub fn set_models_store(&mut self, store: crate::catalog::ModelsStore) {
        self.catalog_owner.storage = CatalogStorage::File(store);
        self.catalog_owner.publication_generation = Arc::new(());
    }

    /// Attach a shareable process-local catalog store. The next refresh
    /// restores selected entries. Independent provider updates are visible
    /// on the store handle before the entire refresh returns.
    pub fn set_in_memory_models_store(&mut self, store: InMemoryModelsStore) {
        self.catalog_owner.storage = CatalogStorage::Memory(store);
        self.catalog_owner.publication_generation = Arc::new(());
    }

    #[cfg(feature = "builtins")]
    pub(crate) fn register_authenticated_catalog(
        &mut self,
        provider: &str,
        catalog: Arc<dyn crate::catalog::AuthenticatedCatalog>,
    ) {
        self.catalog_owner.authenticated_catalogs.insert(
            provider.to_owned(),
            AuthenticatedCatalogBinding {
                source: catalog,
                auth: None,
            },
        );
        self.catalog_owner.publication_generation = Arc::new(());
    }

    /// Register a dynamic-catalog source fetched during network-enabled refresh
    /// rounds. Registered explicitly; the SDK installs no default source.
    pub fn register_catalog_source(
        &mut self,
        source: std::sync::Arc<dyn crate::catalog::DynamicCatalogSource>,
    ) {
        self.catalog_owner.catalog_sources.push(source);
        self.catalog_owner.publication_generation = Arc::new(());
    }
}

async fn fetch_provider_catalog(
    provider: &dyn Provider,
    auth_owner: &AuthOwner,
    authenticated: Option<&AuthenticatedCatalogBinding>,
    context: crate::catalog::CatalogRefreshContext,
) -> Result<Option<ModelsStoreEntry>, ProviderError> {
    if let Some(catalog) = authenticated {
        let auth = if let Some(resolver) = &catalog.auth {
            match resolver.resolve().await {
                Ok(auth) => Some(auth),
                Err(ProviderError::CredentialNeeded { .. }) => None,
                Err(error) => return Err(error),
            }
        } else {
            auth_owner
                .resolve_configured(provider.id())
                .await
                .map_err(|error| match error {
                    ModelsError::AuthResolution { error, .. } => *error,
                    other => models_error_cause(other),
                })?
        };
        let Some(auth) = auth else { return Ok(None) };
        return catalog.source.fetch(auth).await.map(Some);
    }
    let Some(models) = provider.refresh_models(context).await? else {
        return Ok(None);
    };
    validate_dynamic_catalog(provider.id(), &models)?;
    if models.iter().any(|model| {
        provider
            .validate_simple_options(model, &SimpleOptions::default())
            .is_err()
    }) {
        return Err(ProviderError::Config(
            ProviderErrorSummary::attested_static(
                "native catalog contains a model without a registered chat route",
            ),
        ));
    }
    Ok(Some(ModelsStoreEntry {
        models: models.into_iter().map(CatalogRecord::from).collect(),
        checked_at: Some(crate::time::now_ms()),
        ..Default::default()
    }))
}
