use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opi_ai::catalog::{CatalogRecord, StoreSnapshot};
use opi_ai::provider::{EventStream, ProviderError, ProviderErrorSummary, Request};
use opi_ai::{
    AuthDescriptor, BoxAuthFuture, CatalogRefreshContext, InMemoryModelsStore, ModelCapabilities,
    ModelInfo, ModelPricing, Models, ModelsRefreshOptions, Pricing, Provider, RefreshOutcome,
    RefreshReport, RefreshStatus, ResolvedAuth, SecretKey, WireApi,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

type Attempts = Arc<Mutex<Vec<String>>>;

enum Reply {
    Catalog(Vec<ModelInfo>),
    Failure,
    Held(Vec<ModelInfo>, oneshot::Receiver<()>),
}

struct CatalogProvider {
    id: String,
    replies: Mutex<VecDeque<Reply>>,
    attempts: Option<Attempts>,
}

impl Provider for CatalogProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn models(&self) -> &[ModelInfo] {
        &[]
    }

    fn stream_prepared(&self, _: Request, _: ResolvedAuth) -> EventStream {
        panic!("catalog refresh must not stream")
    }

    fn refresh_models(
        &self,
        context: CatalogRefreshContext,
    ) -> BoxAuthFuture<'_, Result<Option<Vec<ModelInfo>>, ProviderError>> {
        assert!(context.allow_network);
        assert_eq!(context.force, Some(true));
        assert_eq!(context.providers.len(), 1);
        assert!(context.providers.contains(&self.id));
        if let Some(attempts) = &self.attempts {
            attempts.lock().unwrap().push(self.id.clone());
        }
        let reply = self.replies.lock().unwrap().pop_front().unwrap();
        Box::pin(async move {
            match reply {
                Reply::Catalog(models) => Ok(Some(models)),
                Reply::Failure => Err(ProviderError::ProviderSide(
                    ProviderErrorSummary::from_untrusted("synthetic catalog failure"),
                )),
                Reply::Held(models, release) => {
                    release
                        .await
                        .expect("controller released the held provider");
                    Ok(Some(models))
                }
            }
        })
    }
}

fn register(models: &mut Models, id: &str, replies: VecDeque<Reply>, attempts: Option<Attempts>) {
    models
        .register(
            Box::new(CatalogProvider {
                id: id.into(),
                replies: Mutex::new(replies),
                attempts,
            }),
            AuthDescriptor::StaticApiKey {
                value: SecretKey::new("synthetic-catalog-refresh"),
            },
            Default::default(),
        )
        .unwrap();
}

fn models_from(rows: &Value) -> Vec<ModelInfo> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| {
            assert_eq!(row["api"], "openai-completions");
            let mut model = ModelInfo::new(
                row["id"].as_str().unwrap(),
                row["name"].as_str().unwrap(),
                WireApi::OpenAiCompletions,
                ModelCapabilities::new(
                    row["contextWindow"].as_u64().unwrap(),
                    row["maxTokens"].as_u64().unwrap(),
                )
                .with_images(row["input"].as_array().unwrap().len() == 2)
                .with_thinking(row["reasoning"].as_bool().unwrap())
                .with_streaming(true),
            )
            .with_base_url(row["baseUrl"].as_str().unwrap());
            let cost = &row["cost"];
            model.pricing = Some(ModelPricing {
                base: Pricing {
                    input_cost_per_mtok: cost["input"].as_f64().unwrap(),
                    output_cost_per_mtok: cost["output"].as_f64().unwrap(),
                    cache_read_cost_per_mtok: cost["cacheRead"].as_f64().unwrap(),
                    cache_write_cost_per_mtok: cost["cacheWrite"].as_f64().unwrap(),
                },
                tiers: Vec::new(),
            });
            model
        })
        .collect()
}

fn project(id: &str, model: &ModelInfo) -> Value {
    let cost = model.pricing.as_ref().unwrap().base;
    let input = if model.capabilities.supports_images {
        &["text", "image"][..]
    } else {
        &["text"][..]
    };
    json!({
        "type": "chat", "provider": id, "id": model.id, "name": model.display_name,
        "api": model.wire_api.as_str(), "baseUrl": model.base_url, "input": input,
        "reasoning": model.capabilities.supports_thinking,
        "contextWindow": model.capabilities.context_window, "maxTokens": model.capabilities.max_output_tokens,
        "cost": {
            "input": cost.input_cost_per_mtok, "output": cost.output_cost_per_mtok,
            "cacheRead": cost.cache_read_cost_per_mtok, "cacheWrite": cost.cache_write_cost_per_mtok,
        },
    })
}

fn ids(fixture: &Value) -> impl Iterator<Item = &str> {
    fixture["fresh"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
}

struct Round {
    models: Models,
    store: InMemoryModelsStore,
    attempts: Attempts,
    release: Option<oneshot::Sender<()>>,
}

fn new_round(fixture: &Value, scenario: &str, seeded: bool) -> Round {
    let store = InMemoryModelsStore::new();
    let mut models = Models::new();
    models.set_in_memory_models_store(store.clone());
    let attempts = Attempts::default();
    let mut release = None;
    for id in ids(fixture) {
        let mut replies = VecDeque::new();
        if seeded {
            replies.push_back(Reply::Catalog(models_from(&fixture["old"][id])));
        }
        let fresh = models_from(&fixture["fresh"][id]);
        let reply = match (id == fixture["exceptional_provider"], scenario) {
            (true, "failed") => Reply::Failure,
            (true, "held-release" | "held-cancel") => {
                let (sender, receiver) = oneshot::channel();
                release = Some(sender);
                Reply::Held(fresh, receiver)
            }
            _ => Reply::Catalog(fresh),
        };
        replies.push_back(reply);
        register(&mut models, id, replies, seeded.then(|| attempts.clone()));
    }
    Round {
        models,
        store,
        attempts,
        release,
    }
}

fn view(models: &Models, snapshot: StoreSnapshot) -> Value {
    let visible: std::collections::BTreeMap<_, _> = models
        .provider_ids()
        .into_iter()
        .map(|id| {
            (
                id,
                models
                    .get_models(Some(id))
                    .iter()
                    .map(|m| project(id, m))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let store: std::collections::BTreeMap<_, _> = snapshot
        .catalogs
        .into_iter()
        .map(|(id, entry)| {
            assert!(entry.last_modified.is_none() && entry.etag.is_none());
            let rows: Vec<_> = entry
                .models
                .iter()
                .map(|model| match model {
                    CatalogRecord::Chat(model) => project(&id, model),
                    _ => panic!("expected a chat model"),
                })
                .collect();
            (id, json!({"models": rows, "checkedAt": entry.checked_at}))
        })
        .collect();
    json!({"visible": visible, "store": store, "revision": snapshot.revision})
}

fn options() -> ModelsRefreshOptions {
    ModelsRefreshOptions {
        force: Some(true),
        ..Default::default()
    }
}

async fn prefix_view(fixture: &Value, store: &InMemoryModelsStore) -> Value {
    // A second collection can read the same acknowledged store while the
    // initiating collection is exclusively borrowed by the refresh future.
    let mut reader = Models::new();
    for id in ids(fixture) {
        register(&mut reader, id, VecDeque::new(), None);
    }
    reader.set_in_memory_models_store(store.clone());
    reader
        .refresh(ModelsRefreshOptions {
            allow_network: false,
            ..Default::default()
        })
        .await
        .unwrap();
    view(&reader, store.snapshot())
}

async fn observe(fixture: &Value, scenario: &str) -> Value {
    let mut round = new_round(fixture, scenario, true);
    let count = ids(fixture).count() as u64;
    let seed_report = round.models.refresh(options()).await.unwrap();
    assert_eq!(seed_report.status(), RefreshStatus::Published);
    assert_eq!(round.store.revision(), count);
    let seed = view(&round.models, round.store.snapshot());
    round.attempts.lock().unwrap().clear();
    let token = CancellationToken::new();
    let lower = opi_ai::time::now_ms();
    let mut prefix = Value::Null;
    let mut cancelled_gate = None;
    let result = {
        let pending = round.models.refresh_with(options(), &token);
        tokio::pin!(pending);
        if let Some(release) = round.release.take() {
            let acknowledged = async {
                while round.store.revision() < 2 * count - 1 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                report = &mut pending => panic!("refresh finished before release: {report:?}"),
                result = tokio::time::timeout(Duration::from_secs(3), acknowledged) => {
                    result.expect("independent catalogs published while the first provider was held");
                }
            }
            prefix = prefix_view(fixture, &round.store).await;
            prefix["attempts"] = json!(*round.attempts.lock().unwrap());
            if scenario == "held-cancel" {
                token.cancel();
                cancelled_gate = Some(release);
            } else {
                release.send(()).unwrap();
            }
        }
        pending.await.unwrap()
    };
    let upper = opi_ai::time::now_ms();
    if let Some(release) = cancelled_gate {
        assert!(
            release.send(()).is_err(),
            "cancelled refresh retained its provider"
        );
    }
    let errors: std::collections::BTreeMap<_, _> = result
        .entries()
        .iter()
        .filter_map(|entry| match &entry.outcome {
            RefreshOutcome::Failed(error) => Some((&entry.id, error.to_string())),
            _ => None,
        })
        .collect();
    let mut answer = view(&round.models, round.store.snapshot());
    answer["seed"] = seed;
    answer["prefix"] = prefix;
    answer["attempts"] = json!(*round.attempts.lock().unwrap());
    answer["aborted"] = json!(result.status() == RefreshStatus::Cancelled);
    answer["errors"] = json!(errors);
    answer["elapsed_wall_ms"] = json!([lower, upper]);
    answer
}

fn verify_score(fixture: &Value, round: &Round, report: &RefreshReport, lower: i64, upper: i64) {
    assert_eq!(report.status(), RefreshStatus::Published);
    assert_eq!(report.entries().len(), ids(fixture).count());
    let answer = view(&round.models, round.store.snapshot());
    assert_eq!(answer["revision"], ids(fixture).count());
    for entry in report.entries() {
        let id = &entry.id;
        let rows = &fixture["fresh"][id];
        assert_eq!(
            entry.outcome,
            RefreshOutcome::Published {
                models: rows.as_array().unwrap().len()
            }
        );
        assert_eq!(&answer["visible"][id], rows);
        assert_eq!(&answer["store"][id]["models"], rows);
        let checked = answer["store"][id]["checkedAt"].as_i64().unwrap();
        assert!((lower..=upper).contains(&checked));
    }
}

fn reply(value: Value) {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &value).unwrap();
    writeln!(stdout).unwrap();
    stdout.flush().unwrap();
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let fixture_path = std::env::args_os().nth(1).expect("fixture path");
    let fixture: Value = serde_json::from_slice(&std::fs::read(fixture_path).unwrap()).unwrap();
    let mut batch: Vec<Round> = Vec::new();
    let mut reports = Vec::new();
    let mut measured_window = None;
    for line in io::stdin().lock().lines() {
        let command: Value = serde_json::from_str(&line.unwrap()).unwrap();
        match command["op"].as_str().unwrap() {
            "hello" => reply(json!({"runtime": "rust", "release": !cfg!(debug_assertions)})),
            "trace" => reply(observe(&fixture, command["scenario"].as_str().unwrap()).await),
            "prepare" => {
                assert!(batch.is_empty());
                let count = command["count"].as_u64().unwrap();
                batch = (0..count)
                    .map(|_| new_round(&fixture, "success", false))
                    .collect();
                reply(json!({"prepared": batch.len()}));
            }
            "run" => {
                let lower = opi_ai::time::now_ms();
                let start = Instant::now();
                for round in &mut batch {
                    reports.push(round.models.refresh(options()).await.unwrap());
                }
                let wall_ns = start.elapsed().as_nanos() as u64;
                measured_window = Some((lower, opi_ai::time::now_ms()));
                reply(json!({"wall_ns": wall_ns}));
            }
            "verify" => {
                let (lower, upper) = measured_window.take().unwrap();
                for (round, report) in batch.iter().zip(&reports) {
                    verify_score(&fixture, round, report, lower, upper);
                }
                reply(json!({"verified": batch.len()}));
                batch.clear();
                reports.clear();
            }
            "finish" => {
                reply(json!({"finished": true}));
                break;
            }
            other => panic!("unknown catalog command {other}"),
        }
    }
}
