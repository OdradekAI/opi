//! Product-owned refresh of Pi provider shards.
//!
//! Public requests use configuration presence only. OpenRouter performs a
//! separate account lookup and stores the result by endpoint and credential.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::time::Duration;

use fs4::FileExt;
use opi_ai::ModelInfo;
use opi_ai::catalog::{CatalogRecord, ModelsStore, ModelsStoreEntry, ModelsStoreError};
use reqwest::header::{ACCEPT, ETAG, IF_NONE_MATCH, LAST_MODIFIED};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
use tokio_util::sync::CancellationToken;

mod openrouter;
mod startup;
pub(crate) use openrouter::{OpenRouterAccount, openrouter_root};
pub(crate) use openrouter::{
    OpenRouterSessionCatalog, builtin_chat_models as openrouter_chat_models,
};
pub(crate) use startup::while_refreshing;
pub use startup::{PublicCatalogEndpoint, StartupPublicCatalog};

const CACHE_FILE: &str = "remote-models.json";
const ORIGIN: &str = "https://pi.dev";
const PI_VERSION: &str = "1.6.1";
// Published pi-ai/dist/providers/data/.manifest.json, bound to the bundled data.
const BUILTIN_GENERATED_AT: i64 = 1_795_612_706_631;
const REFRESH_INTERVAL_MS: i64 = 4 * 60 * 60 * 1_000;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_ATTEMPTS: usize = 3;
pub(crate) const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

// Only product routes that accept an admitted chat overlay are selected.
pub(crate) const PROVIDERS: &[&str] = &["anthropic", "openai", "github-copilot", "openai-codex"];

pub(crate) type Catalogs = HashMap<String, ModelsStoreEntry>;

pub(crate) fn read(user_dir: &Path) -> Result<Catalogs, ModelsStoreError> {
    Ok(ModelsStore::open(user_dir.join(CACHE_FILE))?
        .snapshot()
        .catalogs)
}

pub(crate) fn visible_records<'a>(
    catalogs: &'a Catalogs,
    provider: &str,
) -> Option<&'a [CatalogRecord]> {
    let entry = catalogs.get(provider).filter(|entry| visible(entry))?;
    Some(&entry.models)
}

fn visible(entry: &ModelsStoreEntry) -> bool {
    entry
        .last_modified
        .is_some_and(|time| time > BUILTIN_GENERATED_AT)
}

/// Apply metadata to the product's existing chat route. An existing model
/// retains its wire. A new ID is admitted only on a wire already owned by this
/// provider. Routing URLs and header defaults come from the local route.
pub(crate) fn overlay_chat(
    provider: &str,
    baseline: &[ModelInfo],
    catalogs: &Catalogs,
) -> Option<Vec<ModelInfo>> {
    if !PROVIDERS.contains(&provider) {
        return None;
    }
    let records = visible_records(catalogs, provider)?;
    let mut models = baseline.to_vec();
    for record in records {
        let CatalogRecord::Chat(remote) = record else {
            continue;
        };
        let index = baseline.iter().position(|model| model.id == remote.id);
        let local = match index {
            Some(index) => Some(&baseline[index]),
            None => baseline
                .iter()
                .find(|model| model.wire_api == remote.wire_api),
        };
        let Some(local) = local.filter(|local| local.wire_api == remote.wire_api) else {
            continue;
        };
        let mut model = remote.as_ref().clone();
        model.base_url.clone_from(&local.base_url);
        model.headers.clone_from(&local.headers);
        // The distribution shard has no Rust adapter capability contract.
        model.capabilities.supports_streaming = local.capabilities.supports_streaming;
        model.capabilities.supports_cache_control = local.capabilities.supports_cache_control;
        model.capabilities.supports_long_cache_retention =
            local.capabilities.supports_long_cache_retention;
        if let (
            opi_ai::WireCompat::OpenAiCompletions(update),
            opi_ai::WireCompat::OpenAiCompletions(baseline),
        ) = (&mut model.compat, &local.compat)
            && update.instruction_role.is_none()
        {
            update
                .instruction_role
                .clone_from(&baseline.instruction_role);
        }
        if let Some(index) = index {
            models[index] = model;
        } else {
            models.push(model);
        }
    }
    Some(models)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RefreshError {
    #[error("another model catalog refresh is running")]
    Busy,
    #[error("could not open the local model catalog lock")]
    Lock,
    #[error("could not open the local model catalog")]
    Open(#[from] ModelsStoreError),
    #[error("could not save the local model catalog")]
    Save(#[from] opi_ai::catalog::StoreCommitError),
    #[error("could not configure the model catalog HTTP client")]
    Client,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ShardError {
    #[error("model catalog request returned HTTP {status}")]
    Status { status: u16, checked_at: i64 },
    #[error("model catalog request failed")]
    Transport,
    #[error("model catalog response was invalid")]
    Invalid,
}

#[derive(Default)]
pub(crate) struct RefreshReport {
    pub(crate) cancelled: bool,
    pub(crate) errors: BTreeMap<String, String>,
    // A 304, failed check, or unsupported shard updates cache metadata only.
    published: Catalogs,
}

fn refresh_store(path: &Path) -> Result<(File, ModelsStore), RefreshError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|_| RefreshError::Lock)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|_| RefreshError::Lock)?;
    FileExt::try_lock(&lock).map_err(|error| match error {
        fs4::TryLockError::WouldBlock => RefreshError::Busy,
        _ => RefreshError::Lock,
    })?;
    Ok((lock, ModelsStore::open(path)?))
}

pub(crate) struct RemoteCatalog {
    origin: Url,
    client: Client,
}

impl RemoteCatalog {
    pub(crate) fn production() -> Result<Self, RefreshError> {
        Self::new(Url::parse(ORIGIN).expect("valid catalog origin"))
    }

    pub(crate) fn new(origin: Url) -> Result<Self, RefreshError> {
        let mut builder = Client::builder()
            .user_agent(concat!("opi/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if origin.host_str() == Some("127.0.0.1") {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|_| RefreshError::Client)?;
        Ok(Self { origin, client })
    }

    pub(crate) async fn refresh(
        &self,
        user_dir: &Path,
        providers: &[String],
        force: bool,
        token: &CancellationToken,
    ) -> Result<RefreshReport, RefreshError> {
        let mut report = RefreshReport {
            cancelled: token.is_cancelled(),
            ..RefreshReport::default()
        };
        if report.cancelled || providers.is_empty() {
            return Ok(report);
        }
        // Hold the product's writer lock from the initial read through commit.
        // Offline readers can still read the previous atomic publication.
        let (_lock, store) = refresh_store(&user_dir.join(CACHE_FILE))?;
        let mut entries = store.snapshot().catalogs;
        let requests: Vec<_> = providers
            .iter()
            .map(|provider| self.refresh_shard(provider, entries.get(provider), force))
            .collect();
        let results = futures_util::future::join_all(requests);
        let results = tokio::select! {
            biased;
            _ = token.cancelled() => {
                report.cancelled = true;
                return Ok(report);
            }
            results = results => results,
        };
        let mut changed = false;
        let mut replaced = Vec::new();
        for (provider, result) in providers.iter().zip(results) {
            match result {
                Ok(Some((entry, body_replaced))) => {
                    if body_replaced {
                        replaced.push(provider);
                    }
                    entries.insert(provider.clone(), entry);
                    changed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    if let ShardError::Status { checked_at, .. } = &error {
                        entries.entry(provider.clone()).or_default().checked_at = Some(*checked_at);
                        changed = true;
                    }
                    report.errors.insert(provider.clone(), error.to_string());
                }
            }
        }
        if changed {
            match store.begin_with(token.clone()).commit(entries).await {
                Err(opi_ai::catalog::StoreCommitError::Cancelled) => report.cancelled = true,
                result => {
                    let mut committed = result?.catalogs;
                    report.published = replaced
                        .into_iter()
                        .filter_map(|id| committed.remove(id).map(|entry| (id.clone(), entry)))
                        .collect();
                }
            }
        }
        Ok(report)
    }

    async fn refresh_shard(
        &self,
        provider: &str,
        stored: Option<&ModelsStoreEntry>,
        force: bool,
    ) -> Result<Option<(ModelsStoreEntry, bool)>, ShardError> {
        if !force
            && stored.is_some_and(|entry| {
                entry.last_modified.is_some()
                    && entry
                        .checked_at
                        .is_some_and(|time| now_ms().saturating_sub(time) < REFRESH_INTERVAL_MS)
            })
        {
            return Ok(None);
        }
        let validator = stored
            .filter(|entry| !entry.models.is_empty())
            .and_then(|entry| entry.etag.as_deref());
        let response = self.request(provider, validator).await?;
        let checked_at = now_ms();
        match response.status() {
            StatusCode::NOT_MODIFIED if stored.is_some() => Ok(stored.cloned().map(|mut entry| {
                entry.checked_at = Some(checked_at);
                (entry, false)
            })),
            StatusCode::NOT_FOUND | StatusCode::NOT_IMPLEMENTED => Ok(Some((
                ModelsStoreEntry {
                    checked_at: Some(checked_at),
                    last_modified: Some(0),
                    etag: None,
                    ..stored.cloned().unwrap_or_default()
                },
                false,
            ))),
            status if status.is_success() => {
                let last_modified = source_modification(&response);
                let etag = response
                    .headers()
                    .get(ETAG)
                    .and_then(|header| header.to_str().ok())
                    .map(str::to_owned);
                // Body failures are terminal. Only the request through headers retries.
                let body = response.json().await.map_err(|_| ShardError::Invalid)?;
                Ok(Some((
                    ModelsStoreEntry {
                        models: decode_shard(provider, body)?,
                        last_modified: Some(last_modified),
                        checked_at: Some(checked_at),
                        etag,
                    },
                    true,
                )))
            }
            status => Err(ShardError::Status {
                status: status.as_u16(),
                checked_at,
            }),
        }
    }

    async fn request(
        &self,
        provider: &str,
        validator: Option<&str>,
    ) -> Result<Response, ShardError> {
        let mut url = self.origin.clone();
        url.set_path("/api/models/providers/");
        url.path_segments_mut()
            .expect("catalog origin is HTTP")
            .pop_if_empty()
            .push(provider);
        url.set_query(None);
        url.query_pairs_mut()
            .append_pair("types", "chat,image,classifier")
            // The server selects the same compatibility revision while the UA identifies opi.
            .append_pair("pi-version", PI_VERSION);
        for attempt in 1..=MAX_ATTEMPTS {
            let mut request = self
                .client
                .get(url.clone())
                .header(ACCEPT, "application/json")
                .timeout(ATTEMPT_TIMEOUT);
            if let Some(validator) = validator.filter(|validator| !validator.is_empty()) {
                request = request.header(IF_NONE_MATCH, validator);
            }
            let result = request.send().await;
            if attempt == MAX_ATTEMPTS
                || result.as_ref().is_ok_and(|response| {
                    !matches!(
                        response.status().as_u16(),
                        408 | 425 | 429 | 500 | 502 | 503 | 504
                    )
                })
            {
                return result.map_err(|_| ShardError::Transport);
            }
        }
        unreachable!("at least one catalog attempt")
    }
}

fn decode_shard(provider: &str, body: Value) -> Result<Vec<CatalogRecord>, ShardError> {
    decode_records(provider, shard_rows(provider, body)?)
}

fn source_modification(response: &Response) -> i64 {
    response
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|header| header.to_str().ok())
        .and_then(|date| OffsetDateTime::parse(date, &Rfc2822).ok())
        .map_or(0, |date| date.unix_timestamp() * 1_000)
}

fn shard_rows(provider: &str, body: Value) -> Result<Vec<Value>, ShardError> {
    let entries = match body {
        Value::Array(entries) => entries,
        Value::Object(mut entries) => {
            if let Some(Value::Array(models)) = entries.get_mut("models") {
                std::mem::take(models)
            } else {
                entries.into_values().collect()
            }
        }
        _ => return Err(ShardError::Invalid),
    };
    let mut models = Vec::new();
    let mut positions = HashMap::new();
    for mut entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let operation = match entry.get("type") {
            None => "chat",
            Some(value) => match value.as_str() {
                Some(kind @ ("chat" | "image" | "classifier")) => kind,
                _ => continue,
            },
        };
        if entry
            .get("api")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(ShardError::Invalid);
        }
        let identity = (operation.to_owned(), id.to_owned());
        entry["provider"] = provider.into();
        match positions.entry(identity) {
            std::collections::hash_map::Entry::Occupied(index) => models[*index.get()] = entry,
            std::collections::hash_map::Entry::Vacant(index) => {
                index.insert(models.len());
                models.push(entry);
            }
        }
    }
    Ok(models)
}

fn decode_records(provider: &str, models: Vec<Value>) -> Result<Vec<CatalogRecord>, ShardError> {
    opi_ai::catalog::decode_document(&json!({"providers": {provider: {"models": models}}}))
        .map_err(|_| ShardError::Invalid)?
        .remove(provider)
        .map(|entry| entry.models)
        .ok_or(ShardError::Invalid)
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

#[cfg(test)]
mod tests;
