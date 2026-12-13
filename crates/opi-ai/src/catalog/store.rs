//! Persisted dynamic-catalog store with a single revision-commit owner.
//!
//! [`ModelsStore`] is the one owner that publishes a new dynamic-catalog
//! revision: a [`RefreshGuard::commit`] validates that the guard is still
//! current (not superseded by a newer revision, not cancelled), persists the
//! distribution-schema-v1 snapshot atomically (temporary file plus rename),
//! bumps the revision, and only then returns the committed catalog map that
//! the caller applies to its in-memory registry. Work whose guard has been
//! superseded or cancelled can therefore never publish late, neither to the
//! persisted file nor — because the caller applies exactly what the commit
//! acknowledged — to memory.
//!
//! Opening a store restores the last-known revision from disk before any
//! network work is attempted; an offline `refresh` on a [`crate::Models`]
//! collection restores without fetching provider catalogs. The SDK never attaches
//! a store or fetches a remote catalog by default: there is no pi.dev or
//! default startup policy here.
//!
//! The persisted file speaks the Pi *distribution* schema
//! (`https://pi.dev/schemas/models.schema.json`) plus an `opi` revision
//! header; see the private `catalog::wire` codec for the encoding contract. It is a
//! different artifact from the hydration data embedded in the builtin bundle.
//!
//! All operations are bounded, synchronous file work over small documents;
//! the critical section deliberately holds a `std::sync::Mutex` so callers
//! observe strict commit ordering.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::ModelsStoreEntry;
use super::store_contract::CatalogPublisher;
pub use super::store_contract::{ModelsStoreError, StoreCommit, StoreCommitError, StoreSnapshot};

use super::wire;

#[derive(Debug, Default)]
struct StoreInner {
    revision: u64,
    catalogs: HashMap<String, ModelsStoreEntry>,
    publishers: HashMap<String, CatalogPublisher>,
    invalidated_sources: BTreeSet<String>,
}

impl StoreInner {
    fn snapshot(&self) -> StoreSnapshot {
        StoreSnapshot {
            revision: self.revision,
            catalogs: self.catalogs.clone(),
            invalidated_sources: self.invalidated_sources.clone(),
        }
    }
}

/// Share process-local dynamic catalogs between SDK collections. Clone this
/// handle to inspect acknowledged refreshes or restore them into another
/// collection. Each independent provider update advances the revision.
#[derive(Clone, Default)]
pub struct InMemoryModelsStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl InMemoryModelsStore {
    /// Start with an empty catalog and revision zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of acknowledged store mutations.
    pub fn revision(&self) -> u64 {
        self.inner.lock().expect("store poisoned").revision
    }

    /// Copy the last acknowledged catalogs without waiting on provider work.
    pub fn snapshot(&self) -> StoreSnapshot {
        self.inner.lock().expect("store poisoned").snapshot()
    }

    pub(crate) fn begin_snapshot(
        &self,
        token: CancellationToken,
    ) -> (
        RefreshGuard,
        StoreSnapshot,
        HashMap<String, CatalogPublisher>,
    ) {
        begin_snapshot(&self.inner, None, Some(token))
    }

    /// Apply an already validated provider edit without rewriting other catalogs.
    pub(crate) fn write_provider(
        &self,
        id: &str,
        update: Option<&(ModelsStoreEntry, CatalogPublisher)>,
        token: &CancellationToken,
    ) -> bool {
        let mut inner = self.inner.lock().expect("store poisoned");
        if token.is_cancelled() {
            return false;
        }
        if let Some((entry, publisher)) = update {
            inner.catalogs.insert(id.to_owned(), entry.clone());
            inner.publishers.insert(id.to_owned(), publisher.clone());
            inner.revision += 1;
        } else if inner.catalogs.remove(id).is_some() {
            inner.publishers.remove(id);
            inner.revision += 1;
        }
        true
    }
}

/// Handle to the persisted dynamic-catalog store. Cloning shares one inner
/// state, so guards created from any clone validate against the same
/// revision.
#[derive(Clone)]
pub struct ModelsStore {
    inner: Arc<Mutex<StoreInner>>,
    path: PathBuf,
}

impl std::fmt::Debug for ModelsStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let revision = self.inner.lock().map(|inner| inner.revision).unwrap_or(0);
        formatter
            .debug_struct("ModelsStore")
            .field("path", &self.path)
            .field("revision", &revision)
            .finish()
    }
}

impl ModelsStore {
    /// Open (or create) the store at `path`.
    ///
    /// An existing file is restored verbatim; a missing file starts at
    /// revision 0 with no catalogs. Nothing is written and no network work
    /// happens here.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, ModelsStoreError> {
        let path = path.into();
        let inner = match std::fs::read(&path) {
            Ok(bytes) => {
                let document: Value =
                    serde_json::from_slice(&bytes).map_err(|error| ModelsStoreError::Corrupt {
                        message: format!("store file is not valid JSON: {error}"),
                    })?;
                let decoded = wire::decode_store_document(&document)?;
                StoreInner {
                    revision: decoded.revision,
                    catalogs: decoded.catalogs.into_iter().collect(),
                    publishers: decoded.publishers.into_iter().collect(),
                    invalidated_sources: decoded.invalidated_sources,
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => StoreInner::default(),
            Err(error) => return Err(ModelsStoreError::Io(error)),
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            path,
        })
    }

    /// Path of the persisted store file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Currently published revision.
    pub fn revision(&self) -> u64 {
        self.inner.lock().expect("store poisoned").revision
    }

    /// Read the currently published state without modifying anything.
    pub fn snapshot(&self) -> StoreSnapshot {
        self.snapshot_with_publishers().0
    }

    pub(crate) fn snapshot_with_publishers(
        &self,
    ) -> (StoreSnapshot, HashMap<String, CatalogPublisher>) {
        let inner = self.inner.lock().expect("store poisoned");
        (inner.snapshot(), inner.publishers.clone())
    }

    /// Persistently withdraw the cached records last published by `source_id`.
    /// This is an explicit host action; HTTP status codes do not invoke it.
    /// The revision advance also rejects every already-running refresh guard.
    pub async fn invalidate_source(
        &self,
        source_id: &str,
    ) -> Result<StoreCommit, StoreCommitError> {
        let (guard, snapshot, mut publishers) = self.begin_snapshot(None);
        let mut catalogs = snapshot.catalogs;
        let mut invalidated = snapshot.invalidated_sources;
        catalogs.retain(|provider, _| !matches!(publishers.get(provider), Some(CatalogPublisher::Source { id }) if id == source_id));
        publishers.retain(|provider, _| catalogs.contains_key(provider));
        invalidated.insert(source_id.to_owned());
        guard
            .commit_publication(catalogs, publishers, Some(invalidated))
            .await
            .map(|(commit, _)| commit)
    }

    pub(crate) fn begin_snapshot(
        &self,
        token: Option<CancellationToken>,
    ) -> (
        RefreshGuard,
        StoreSnapshot,
        HashMap<String, CatalogPublisher>,
    ) {
        begin_snapshot(&self.inner, Some(self.path.clone()), token)
    }

    /// Begin a refresh attempt at the current revision. The returned guard
    /// may commit only while no newer revision has been published.
    pub fn begin(&self) -> RefreshGuard {
        self.begin_inner(None)
    }

    /// Begin a refresh attempt that also observes `token`: a cancelled token
    /// makes the guard's commit fail without touching disk.
    pub fn begin_with(&self, token: CancellationToken) -> RefreshGuard {
        self.begin_inner(Some(token))
    }

    fn begin_inner(&self, token: Option<CancellationToken>) -> RefreshGuard {
        let guard_revision = self.revision();
        RefreshGuard {
            inner: Arc::clone(&self.inner),
            path: Some(self.path.clone()),
            guard_revision,
            token,
        }
    }
}

fn begin_snapshot(
    inner: &Arc<Mutex<StoreInner>>,
    path: Option<PathBuf>,
    token: Option<CancellationToken>,
) -> (
    RefreshGuard,
    StoreSnapshot,
    HashMap<String, CatalogPublisher>,
) {
    let state = inner.lock().expect("store poisoned");
    (
        RefreshGuard {
            inner: Arc::clone(inner),
            path,
            guard_revision: state.revision,
            token,
        },
        state.snapshot(),
        state.publishers.clone(),
    )
}

/// Right to publish one revision, created at [`ModelsStore::begin`] time.
///
/// A guard commits at most once and only while the store has not moved past
/// the revision the guard was created at. Dropping a guard publishes
/// nothing.
pub struct RefreshGuard {
    inner: Arc<Mutex<StoreInner>>,
    path: Option<PathBuf>,
    guard_revision: u64,
    token: Option<CancellationToken>,
}

impl RefreshGuard {
    /// Commit `catalogs` as the next store revision.
    ///
    /// On success the snapshot is durably persisted (temporary file plus
    /// atomic rename) and the revision is bumped; the returned
    /// [`StoreCommit`] carries exactly what may be applied to memory. On
    /// rejection nothing is written and the published state is unchanged.
    pub async fn commit(
        self,
        catalogs: HashMap<String, ModelsStoreEntry>,
    ) -> Result<StoreCommit, StoreCommitError> {
        self.commit_with_publishers(catalogs, HashMap::new())
            .await
            .map(|(commit, _)| commit)
    }

    pub(crate) async fn commit_with_publishers(
        self,
        catalogs: HashMap<String, ModelsStoreEntry>,
        publishers: HashMap<String, CatalogPublisher>,
    ) -> Result<(StoreCommit, HashMap<String, CatalogPublisher>), StoreCommitError> {
        self.commit_publication(catalogs, publishers, None).await
    }

    async fn commit_publication(
        self,
        catalogs: HashMap<String, ModelsStoreEntry>,
        mut publishers: HashMap<String, CatalogPublisher>,
        invalidated: Option<BTreeSet<String>>,
    ) -> Result<(StoreCommit, HashMap<String, CatalogPublisher>), StoreCommitError> {
        if self
            .token
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            return Err(StoreCommitError::Cancelled);
        }
        // Deterministic provider ordering keeps the serialized bytes stable.
        let ordered: BTreeMap<String, ModelsStoreEntry> = catalogs.into_iter().collect();
        for (provider, entry) in &ordered {
            wire::validate_provider_entry(provider, entry)
                .map_err(|message| ModelsStoreError::Corrupt { message })?;
        }
        publishers.retain(|provider, _| ordered.contains_key(provider));
        let mut inner = self.inner.lock().expect("store poisoned");
        if inner.revision != self.guard_revision {
            return Err(StoreCommitError::Superseded {
                guard_revision: self.guard_revision,
                store_revision: inner.revision,
            });
        }
        let mut invalidated_sources =
            invalidated.unwrap_or_else(|| inner.invalidated_sources.clone());
        for publisher in publishers.values() {
            if let CatalogPublisher::Source { id } = publisher {
                invalidated_sources.remove(id);
            }
        }
        if let Some(path) = self.path {
            let document = wire::encode_store_document(
                self.guard_revision + 1,
                &ordered,
                &publishers,
                &invalidated_sources,
            );
            let bytes = serde_json::to_vec_pretty(&document).map_err(|error| {
                ModelsStoreError::Corrupt {
                    message: format!("store document failed to encode: {error}"),
                }
            })?;
            let temp_path = path.with_extension("json.committing");
            std::fs::write(&temp_path, &bytes).map_err(ModelsStoreError::Io)?;
            // A crash before the atomic rename leaves the prior revision intact.
            std::fs::rename(&temp_path, &path).map_err(ModelsStoreError::Io)?;
        }
        inner.revision += 1;
        inner.catalogs = ordered.into_iter().collect();
        inner.publishers = publishers;
        inner.invalidated_sources = invalidated_sources;
        Ok((
            StoreCommit {
                revision: inner.revision,
                catalogs: inner.catalogs.clone(),
            },
            inner.publishers.clone(),
        ))
    }
}
