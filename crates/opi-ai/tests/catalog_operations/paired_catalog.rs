//! Export the bundled and registered catalogs using the public SDK only.

use std::{collections::BTreeMap, sync::Arc};

use opi_ai::{
    Models, ModelsRefreshOptions, Pricing, PricingTier, RefreshStatus, ThinkingLevel,
    auth::{AuthContext, AuthContextError},
    catalog::{Catalog, CatalogOperation, CatalogRecord},
    classifier::ClassifierInputModality,
    http::HttpClient,
    images::ImageOutputModality,
    providers::collection::{BuiltinOverrides, register_builtin},
    types::catalog::CatalogInputModality,
};
use serde_json::{Value, json};

const OPERATIONS: [CatalogOperation; 3] = [
    CatalogOperation::Chat,
    CatalogOperation::Image,
    CatalogOperation::Classifier,
];

#[test]
fn non_reasoning_catalog_model_only_supports_off() {
    let entry = Catalog::builtin()
        .unwrap()
        .model("openrouter", CatalogOperation::Chat, "openai/gpt-5.2-chat")
        .unwrap();
    assert_eq!(entry.raw["thinkingLevelMap"]["xhigh"], "xhigh");
    let model = entry.to_chat_model_info().unwrap();
    assert!(!model.capabilities.supports_thinking);
    assert_eq!(
        model.supported_thinking_levels().collect::<Vec<_>>(),
        [ThinkingLevel::None]
    );
}

struct NoAuthAccess;

impl AuthContext for NoAuthAccess {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        panic!("catalog export accessed environment variable {name}");
    }

    fn file_exists(&self, path: &str) -> Result<bool, AuthContextError> {
        panic!("catalog export probed {path}");
    }
}

fn rate_json(rates: Pricing, tiers: &[PricingTier]) -> Value {
    let mut cost = json!({
        "input": rates.input_cost_per_mtok, "output": rates.output_cost_per_mtok,
        "cacheRead": rates.cache_read_cost_per_mtok, "cacheWrite": rates.cache_write_cost_per_mtok,
    });
    if !tiers.is_empty() {
        cost["tiers"] = json!(
            tiers
                .iter()
                .map(|tier| {
                    let mut rates = rate_json(tier.pricing, &[]);
                    rates["inputTokensAbove"] = json!(tier.input_tokens_above);
                    rates
                })
                .collect::<Vec<_>>()
        );
    }
    cost
}

fn public_record(provider: &str, record: &CatalogRecord) -> Value {
    let mut row = match record {
        CatalogRecord::Chat(model) => {
            let caps = model.capabilities;
            let input = if caps.supports_images {
                vec!["text", "image"]
            } else {
                vec!["text"]
            };
            let efforts: BTreeMap<_, _> = model
                .supported_thinking_levels()
                .map(|level| {
                    let id = level.wire_name().unwrap_or("off");
                    let effort = model.thinking_level_map.resolve(level).ok().flatten();
                    (id, effort.unwrap_or_else(|| id.to_owned()))
                })
                .collect();
            json!({
                "api": model.wire_api.as_str(), "input": input, "inputLimits": model.input_limits,
                "cost": model.pricing.as_ref().map(|p| rate_json(p.base, &p.tiers)),
                "reasoning": caps.supports_thinking, "thinkingEfforts": efforts,
                "contextWindow": caps.context_window, "maxTokens": caps.max_output_tokens,
            })
        }
        CatalogRecord::Image(model) => {
            assert_eq!(model.provider_id, provider);
            let input: Vec<_> = model
                .input
                .iter()
                .map(|value| match value {
                    CatalogInputModality::Text => "text",
                    CatalogInputModality::Image => "image",
                })
                .collect();
            let output: Vec<_> = model
                .output
                .iter()
                .map(|value| match value {
                    ImageOutputModality::Text => "text",
                    ImageOutputModality::Image => "image",
                })
                .collect();
            json!({
                "api": model.api.as_str(), "input": input, "inputLimits": model.input_limits,
                "cost": model.cost.map(|rates| rate_json(Pricing {
                    input_cost_per_mtok: rates.input, output_cost_per_mtok: rates.output,
                    cache_read_cost_per_mtok: rates.cache_read, cache_write_cost_per_mtok: rates.cache_write,
                }, &model.cost_tiers)), "output": output,
            })
        }
        CatalogRecord::Classifier(model) => {
            assert_eq!(model.provider_id, provider);
            let input: Vec<_> = model
                .input
                .iter()
                .map(|value| match value {
                    ClassifierInputModality::Text => "text",
                    ClassifierInputModality::Image => "image",
                })
                .collect();
            json!({
                "api": model.api.as_str(), "input": input, "inputLimits": model.input_limits,
                "cost": model.cost.as_ref().map(|p| rate_json(p.base, &p.tiers)),
                "contextWindow": model.context_window,
            })
        }
    };
    row["id"] = json!(record.id());
    row["type"] = json!(record.operation().as_str());
    row["provider"] = json!(provider);
    row
}

#[tokio::test]
#[ignore = "run by the published-SDK catalog comparison"]
async fn observe_model_catalog() {
    let catalog = Catalog::builtin().unwrap();
    let bundled: BTreeMap<_, _> = catalog
        .providers()
        .map(|provider| {
            let mut models = Vec::new();
            for operation in OPERATIONS {
                for row in catalog.models(provider, operation).unwrap() {
                    let selected = catalog.model(provider, operation, &row.id).unwrap();
                    assert!(std::ptr::eq(row, selected));
                    models.push(&row.raw);
                }
            }
            (provider, models)
        })
        .collect();
    let mut models = Models::new();
    register_builtin(
        &mut models,
        Arc::new(NoAuthAccess),
        Arc::new(HttpClient::new()),
        &BuiltinOverrides::default(),
    )
    .unwrap();
    let before = models.get_all_models(None);
    let refresh = models
        .refresh(ModelsRefreshOptions {
            allow_network: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(refresh.status(), RefreshStatus::OfflineRestored);
    assert!(refresh.entries().is_empty());
    assert_eq!(models.get_all_models(None), before);
    let mut registered = BTreeMap::new();
    for provider in models.provider_ids() {
        let records = models.get_all_models(Some(provider));
        let mut projected = Vec::new();
        for record in &records {
            let id = record.id();
            let operation = record.operation();
            assert_eq!(
                models.get_model_of_type(operation, provider, id).as_ref(),
                Some(record)
            );
            match record {
                CatalogRecord::Chat(chat) => {
                    assert_eq!(models.get_model(provider, id).as_ref(), Some(chat.as_ref()))
                }
                CatalogRecord::Image(image) => {
                    assert_eq!(&models.image_model(provider, id).unwrap(), image)
                }
                CatalogRecord::Classifier(classifier) => {
                    assert_eq!(&models.classifier_model(provider, id).unwrap(), classifier)
                }
            }
            projected.push(public_record(provider, record));
        }
        registered.insert(provider, projected);
    }
    assert_eq!(
        before.len(),
        registered.values().map(Vec::len).sum::<usize>()
    );
    println!(
        "CATALOG_EXPORT {}",
        json!({
            "runtime": "rust", "catalog": bundled, "models": registered,
            "generation": catalog.provenance().revision,
        })
    );
}
