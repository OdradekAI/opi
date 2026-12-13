//! Public SDK driver invoked by the shared Pi 1.6.1 HTTP replay.

use std::io::{Write as _, stdout};
use std::sync::Arc;
use std::time::Duration;

use opi_ai::api::ClassifierApi;
use opi_ai::api::cloudflare_workers_ai_system_one::{
    CloudflareSystemOneOptions, CloudflareWorkersAiSystemOneApi,
    default_cloudflare_classifier_records,
};
use opi_ai::api::llama_cpp_classify::{
    LlamaCppClassifyApi, LlamaCppClassifyOptions, default_llama_classifier_record,
};
use opi_ai::api::openai_decisions::{
    OpenAiDecisionsApi, OpenAiDecisionsOptions, default_decisions_classifier_record,
};
use opi_ai::api::openrouter_images::{
    OpenRouterImagesApi, OpenRouterImagesOptions, default_openrouter_image_record,
};
use opi_ai::api::pi_decision::{PiDecisionApi, PiDecisionOptions};
use opi_ai::api::system_one::{
    TypesafeSystemOneApi, TypesafeSystemOneOptions, default_typesafe_classifier_record,
};
use opi_ai::auth::{AuthResolver, AuthScheme, StaticAuthResolver};
use opi_ai::callbacks::{CallbackError, RequestCallbacks};
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierImage, ClassifierInputModality,
    ClassifierQuestion, ClassifierResult, ClassifierStopReason,
};
use opi_ai::http::HttpClient;
use opi_ai::images::{
    ImageCostRates, ImageOutputModality, ImagesCall, ImagesContext, ImagesInput, ImagesOutput,
    ImagesResult, ImagesStopReason,
};
use opi_ai::model_info::ModelPricing;
use opi_ai::models::Models;
use opi_ai::stream::{CostBreakdown, Pricing, Usage};
use opi_ai::{ApiId, AuthProvenanceSource};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn string(value: &Value) -> &str {
    value.as_str().expect("fixture string")
}

fn emit(kind: &str, value: Value) {
    println!("OPERATION {kind} {value}");
    stdout().flush().unwrap();
}

fn usage(usage: Option<Usage>, cost: Option<CostBreakdown>) -> Value {
    usage.map_or(Value::Null, |usage| {
        json!({
            "input": usage.input_tokens, "output": usage.output_tokens,
            "cacheRead": usage.cache_read_tokens, "cacheWrite": usage.cache_write_tokens,
            "totalTokens": usage.total_tokens, "reported": usage.reported,
            "cost": cost.map(|cost| json!({
                "input": cost.input_cost, "output": cost.output_cost,
                "cacheRead": cost.cache_read_cost, "cacheWrite": cost.cache_write_cost,
                "total": cost.total, "totalFromProvider": cost.total_from_provider,
            })),
        })
    })
}

fn image_result(result: ImagesResult) -> Value {
    let output: Vec<_> = result
        .output
        .into_iter()
        .map(|content| match content {
            ImagesOutput::Text { text } => json!({ "type": "text", "text": text }),
            ImagesOutput::Image { mime_type, data } => {
                json!({ "type": "image", "mimeType": mime_type, "data": data })
            }
        })
        .collect();
    let cost = result.cost.map(|cost| CostBreakdown {
        input_cost: cost.input,
        output_cost: cost.output,
        cache_read_cost: cost.cache_read,
        cache_write_cost: cost.cache_write,
        total: cost.total,
        total_from_provider: false,
    });
    json!({
        "api": result.api, "provider": result.provider, "model": result.model,
        "stopReason": match result.stop_reason {
            ImagesStopReason::Stop => "stop", ImagesStopReason::Error => "error",
            ImagesStopReason::Aborted => "aborted",
        },
        "output": output, "responseId": result.response_id,
        "usage": usage(result.usage, cost), "errorMessage": result.error_message,
        "typedError": result.error.is_some(),
    })
}

fn classifier_result(result: ClassifierResult) -> Value {
    let answers: serde_json::Map<_, _> = result
        .answers
        .into_iter()
        .map(|(key, answer)| {
            let answer = match answer {
                ClassifierAnswer::Choice {
                    choice,
                    probabilities,
                    confidence,
                } => {
                    json!({ "type": "choice", "choice": choice, "probabilities": probabilities,
                    "confidence": confidence })
                }
                ClassifierAnswer::Score { score, confidence } => {
                    json!({ "type": "score", "score": score, "confidence": confidence })
                }
                ClassifierAnswer::Bool { probability } => {
                    json!({ "type": "bool", "probability": probability })
                }
            };
            (key, answer)
        })
        .collect();
    json!({
        "api": result.api, "provider": result.provider, "model": result.model,
        "stopReason": match result.stop_reason {
            ClassifierStopReason::Stop => "stop", ClassifierStopReason::Error => "error",
            ClassifierStopReason::Aborted => "aborted",
        },
        "answers": answers, "responseId": result.response_id,
        "usage": usage(result.usage, result.cost), "errorMessage": result.error_message,
        "typedError": result.error.is_some(),
    })
}

fn questions(input: &Value) -> ClassifierContext {
    ClassifierContext {
        state: input["state"].clone(),
        questions: input["questions"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, question)| {
                let instructions = string(&question["instructions"]).to_owned();
                let criteria = &question["criteria"];
                let question = match string(&question["type"]) {
                    "choice" => ClassifierQuestion::Choice {
                        instructions,
                        criteria: criteria
                            .as_object()
                            .unwrap()
                            .iter()
                            .map(|(id, text)| (id.clone(), string(text).to_owned()))
                            .collect(),
                    },
                    "score" => ClassifierQuestion::Score {
                        instructions,
                        levels: criteria
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|text| string(text).to_owned())
                            .collect(),
                    },
                    "bool" => ClassifierQuestion::Bool {
                        instructions,
                        true_criteria: string(&criteria["true"]).to_owned(),
                        false_criteria: string(&criteria["false"]).to_owned(),
                    },
                    other => panic!("unknown question {other}"),
                };
                (id.clone(), question)
            })
            .collect(),
        images: input.get("images").map(|images| {
            images
                .as_array()
                .unwrap()
                .iter()
                .map(|image| ClassifierImage {
                    mime_type: string(&image["mimeType"]).into(),
                    data: string(&image["data"]).into(),
                })
                .collect()
        }),
    }
}

fn callbacks(cancel: &CancellationToken, action: &str) -> RequestCallbacks {
    let cancel = cancel.clone();
    let action = action.to_owned();
    RequestCallbacks::new()
        .with_on_payload(Arc::new(|value| {
            emit("payload", Value::Null);
            let mut value = value.clone();
            value["fixture_hook"] = json!("applied");
            Ok(Some(value))
        }))
        .with_async_on_response(move |status, headers| {
            let marker = headers
                .iter()
                .find(|(name, _)| name == "x-fixture-attempt")
                .map(|(_, value)| value.clone());
            let cancel = cancel.clone();
            let action = action.clone();
            async move {
                emit("response", json!([status, marker]));
                if action == "slow-response" {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    emit("observer-settled", Value::Null);
                }
                if action == "abort-on-head" {
                    cancel.cancel();
                }
                if action == "reject-on-head" {
                    return Err(CallbackError::new("fixture observer rejected"));
                }
                Ok(())
            }
        })
}

#[tokio::test]
#[ignore = "run by the shared Pi image/classifier HTTP replay"]
async fn observe_operations() {
    let config: Value = serde_json::from_str(
        &std::env::var("OPI_PAIRED_OPERATION").expect("local replay configuration"),
    )
    .unwrap();
    let source = &config["model"];
    let input = &config["context"];
    let api = string(&source["api"]);
    let action = string(&config["action"]);
    let timeout = config["timeoutMs"].as_u64().map(Duration::from_millis);
    let max_retries = u32::try_from(config["maxRetries"].as_u64().unwrap()).unwrap();
    let max_retry_delay_ms = config["maxRetryDelayMs"].as_u64();
    let headers = vec![("X-Fixture-Option".to_owned(), "request".to_owned())];
    let model_headers = vec![("x-fixture-option".to_owned(), Some("model".to_owned()))];
    let resolver = Arc::new(StaticAuthResolver::new(
        AuthScheme::Bearer,
        "fixture-key".into(),
    ));
    let mut models = Models::new();
    let cancel = CancellationToken::new();
    let callbacks = callbacks(&cancel, action);
    if action == "abort-in-flight" {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "abort");
            cancel.cancel();
        });
    }
    if api == "openrouter-images" {
        let mut record = default_openrouter_image_record();
        record.base_url = string(&source["baseUrl"]).into();
        record.headers = model_headers;
        record.cost = Some(ImageCostRates {
            input: 2.0,
            output: 8.0,
            cache_read: 0.5,
            cache_write: 1.0,
        });
        if source["output"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "text")
        {
            record.output.push(ImageOutputModality::Text);
        }
        let context = ImagesContext {
            input: input["input"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| {
                    if part["type"] == "text" {
                        ImagesInput::Text {
                            text: string(&part["text"]).into(),
                        }
                    } else {
                        ImagesInput::Image {
                            mime_type: string(&part["mimeType"]).into(),
                            data: string(&part["data"]).into(),
                        }
                    }
                })
                .collect(),
        };
        let entry = models
            .register_image_api(
                Arc::new(OpenRouterImagesApi::new(HttpClient::new(), record)),
                resolver,
                AuthProvenanceSource::Static,
            )
            .unwrap();
        let record = models
            .image_model("openrouter", string(&source["id"]))
            .unwrap();
        let call = ImagesCall {
            timeout,
            callbacks,
            cancel,
            extra_headers: headers,
            ..Default::default()
        };
        let result = if max_retries == 0 && max_retry_delay_ms.is_none() {
            models.generate_images(record, context, call).await
        } else {
            let options = entry.options(OpenRouterImagesOptions {
                max_retries,
                max_retry_delay_ms,
            });
            models
                .generate_images_native(record, context, call, options)
                .await
        };
        emit("result", image_result(result));
        return;
    }

    let mut record = match api {
        "openai-decisions" => default_decisions_classifier_record(),
        "cloudflare-workers-ai-system-one" => default_cloudflare_classifier_records().remove(0),
        "llama-cpp-classify" => default_llama_classifier_record(),
        _ => default_typesafe_classifier_record(),
    };
    record.api = ApiId::new(api);
    record.base_url = string(&source["baseUrl"]).into();
    record.provider_id = string(&source["provider"]).into();
    record.id = string(&source["id"]).into();
    record.headers = model_headers;
    record.compat = None;
    record.input = source["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            if item == "image" {
                ClassifierInputModality::Image
            } else {
                ClassifierInputModality::Text
            }
        })
        .collect();
    record.cost = Some(
        ModelPricing::try_new(
            Pricing {
                input_cost_per_mtok: 2.0,
                output_cost_per_mtok: 8.0,
                cache_read_cost_per_mtok: 0.5,
                cache_write_cost_per_mtok: 1.0,
            },
            vec![],
        )
        .unwrap(),
    );
    let context = questions(input);
    let call = ClassifierCall {
        timeout,
        callbacks,
        cancel,
        extra_headers: headers,
        ..Default::default()
    };
    let http = HttpClient::new();
    let entry_mode = config["rustEntry"].as_str();
    macro_rules! dispatch {
        ($adapter:expr, $options:expr) => {{
            let provider = record.provider_id.clone();
            let model = record.id.clone();
            let adapter = Arc::new($adapter);
            if entry_mode == Some("direct") {
                let auth = resolver.resolve().await.unwrap();
                adapter
                    .classify_prepared(
                        adapter.complete_record().clone(),
                        context,
                        $options,
                        auth,
                        call,
                    )
                    .await
            } else {
                let entry = models
                    .register_classifier_api(adapter, resolver, AuthProvenanceSource::Static)
                    .unwrap();
                let record = models.classifier_model(&provider, &model).unwrap();
                if entry_mode == Some("lazy") {
                    models.classify(record, context, call).await
                } else {
                    models
                        .classify_native(record, context, call, entry.options($options))
                        .await
                }
            }
        }};
    }
    let result = match api {
        "typesafe-system-one" => dispatch!(
            TypesafeSystemOneApi::new(http, record),
            TypesafeSystemOneOptions {
                max_retries,
                max_retry_delay_ms,
                temperature: None
            }
        ),
        "cloudflare-workers-ai-system-one" => dispatch!(
            CloudflareWorkersAiSystemOneApi::new(http, record),
            CloudflareSystemOneOptions {
                max_retries,
                max_retry_delay_ms,
                temperature: None
            }
        ),
        "openai-decisions" => dispatch!(
            OpenAiDecisionsApi::new(http, record),
            OpenAiDecisionsOptions {
                max_retries,
                max_retry_delay_ms
            }
        ),
        "pi-decision" => dispatch!(
            PiDecisionApi::new(http, record),
            PiDecisionOptions {
                max_retries,
                max_retry_delay_ms,
                session_id: (config["sessionless"] != true).then(|| "fixture-session".into()),
            }
        ),
        "llama-cpp-classify" => dispatch!(
            LlamaCppClassifyApi::new(http, record),
            LlamaCppClassifyOptions {
                max_retries,
                max_retry_delay_ms,
                temperature: None
            }
        ),
        other => panic!("unknown classifier {other}"),
    };
    emit("result", classifier_result(result));
}
