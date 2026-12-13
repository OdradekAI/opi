//! Pi Decision through public Models, including the driver for paired HTTP evidence.

use std::io::{Write, stdout};
use std::sync::Arc;
use std::time::Duration;

use opi_ai::AuthProvenanceSource;
use opi_ai::api::pi_decision::{PI_DECISION_API_ID, PiDecisionApi, PiDecisionOptions};
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierImage, ClassifierInputModality,
    ClassifierModelRecord, ClassifierQuestion, ClassifierResult, ClassifierStopReason,
};
use opi_ai::http::HttpClient;
use opi_ai::model_info::ModelPricing;
use opi_ai::models::{ClassifierApiHandle, Models};
use opi_ai::provider::ProviderError;
use opi_ai::stream::Pricing;
use opi_ai::types::ApiId;
use serde_json::{Map, Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> Value {
    serde_json::from_str(include_str!("../data/pi-decision.json")).unwrap()
}

fn context(source: &Value) -> ClassifierContext {
    let string = |value: &Value| value.as_str().unwrap().to_owned();
    let questions = source["questions"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, question)| {
            let instructions = string(&question["instructions"]);
            let criteria = &question["criteria"];
            let question = match question["type"].as_str().unwrap() {
                "bool" => ClassifierQuestion::Bool {
                    instructions,
                    true_criteria: string(&criteria["true"]),
                    false_criteria: string(&criteria["false"]),
                },
                "choice" => ClassifierQuestion::Choice {
                    instructions,
                    criteria: criteria
                        .as_object()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (k.clone(), string(v)))
                        .collect(),
                },
                "score" => ClassifierQuestion::Score {
                    instructions,
                    levels: criteria.as_array().unwrap().iter().map(string).collect(),
                },
                other => panic!("unknown question {other}"),
            };
            (id.clone(), question)
        })
        .collect();
    let images = source["images"]
        .as_array()
        .unwrap()
        .iter()
        .map(|image| ClassifierImage {
            mime_type: string(&image["mimeType"]),
            data: string(&image["data"]),
        })
        .collect();
    ClassifierContext {
        state: source["state"].clone(),
        questions,
        images: Some(images),
    }
}

fn register(base_url: String) -> (Models, ClassifierApiHandle<PiDecisionOptions>) {
    let record = ClassifierModelRecord {
        provider_id: "decision-gateway".into(),
        id: "fixture-model".into(),
        name: "Fixture model".into(),
        api: ApiId::new(PI_DECISION_API_ID),
        base_url,
        headers: vec![("x-fixture-option".into(), Some("model".into()))],
        input_limits: None,
        compat: None,
        input: vec![
            ClassifierInputModality::Text,
            ClassifierInputModality::Image,
        ],
        context_window: 1000,
        cost: Some(
            ModelPricing::try_new(
                Pricing {
                    input_cost_per_mtok: 1.0,
                    ..Pricing::default()
                },
                vec![],
            )
            .unwrap(),
        ),
    };
    let mut models = Models::new();
    let handle = models
        .register_classifier_api(
            Arc::new(PiDecisionApi::new(HttpClient::new(), record)),
            Arc::new(StaticAuthResolver::new(
                AuthScheme::Bearer,
                "fixture-key".into(),
            )),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    (models, handle)
}

#[tokio::test]
async fn classifies_by_model_and_recomputes_cost_when_the_gateway_omits_it() {
    let peer = MockServer::start().await;
    let fixture = fixture();
    let mut body = fixture["reply"].clone();
    body["usage"].as_object_mut().unwrap().remove("cost");
    body["usage"].as_object_mut().unwrap().remove("totalTokens");
    body["usage"]["input"] = json!(120.0);
    body["responseId"] = json!("");
    Mock::given(method("POST"))
        .and(path("/gateway/v1/decision"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&peer)
        .await;
    let (models, _) = register(format!("{}/gateway/v1///", peer.uri()));
    let record = models
        .classifier_model("decision-gateway", "fixture-model")
        .unwrap();
    let mut context = context(&fixture["context"]);
    context.images = Some(vec![]);
    let result = models.classify(record, context, Default::default()).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
    assert_eq!(result.response_id, None);
    assert_eq!(result.answers.len(), 3);
    let usage = result.usage.unwrap();
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.total_tokens, Some(148));
    let cost = result.cost.unwrap();
    assert!(!cost.total_from_provider);
    assert!((cost.total_cost() - 0.00012).abs() < 1e-12);
    assert_eq!(usage.cost, cost);
    let requests = peer.received_requests().await.unwrap();
    assert_eq!(
        requests[0].body_json::<Value>().unwrap(),
        json!({
            "model": "fixture-model",
            "context": {
                "state": fixture["context"]["state"],
                "questions": fixture["context"]["questions"],
            }
        })
    );
}

#[tokio::test]
async fn rejects_invalid_answers_without_leaking_or_discarding_response_metadata() {
    let fixture = fixture();
    for (pointer, replacement, reason) in [
        (
            "/answers/sentiment/choice",
            json!("private-choice-text"),
            "unknown choice",
        ),
        (
            "/answers/sentiment/probabilities",
            json!({"toString": 1}),
            "unknown choice in probabilities",
        ),
        (
            "/answers/sentiment/confidence",
            json!(1.1),
            "out-of-range confidence",
        ),
        (
            "/answers/sentiment/type",
            json!("bool"),
            "did not return a choice answer",
        ),
        ("/answers/urgency/score", json!(2.5), "out-of-range score"),
        (
            "/answers/approved/probability",
            json!(-1),
            "out-of-range probability",
        ),
        ("/answers/sentiment", Value::Null, "invalid answer"),
    ] {
        let peer = MockServer::start().await;
        let mut response = fixture["reply"].clone();
        *response.pointer_mut(pointer).unwrap() = replacement;
        Mock::given(method("POST"))
            .and(path("/decision"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&peer)
            .await;
        let (models, _) = register(peer.uri());
        let record = models
            .classifier_model("decision-gateway", "fixture-model")
            .unwrap();
        let result = models
            .classify(record, context(&fixture["context"]), Default::default())
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Error);
        assert!(result.answers.is_empty());
        assert!(matches!(result.error, Some(ProviderError::StreamError(_))));
        let message = result.error_message.unwrap();
        assert!(message.contains(reason), "{pointer}: {message}");
        assert!(!message.contains("private-choice-text"));
        assert_eq!(result.response_id.as_deref(), Some("fixture-responded"));
        assert_eq!(result.usage.unwrap().total_tokens, Some(148));
        assert_eq!(result.cost.unwrap().total_cost(), 0.00019);
    }
}

#[tokio::test]
async fn rejects_images_on_text_only_models_before_dispatch() {
    let peer = MockServer::start().await;
    let (models, _) = register(peer.uri());
    let mut record = models
        .classifier_model("decision-gateway", "fixture-model")
        .unwrap();
    record.input = vec![ClassifierInputModality::Text];
    let result = models
        .classify(record, context(&fixture()["context"]), Default::default())
        .await;
    assert!(matches!(
        result.error,
        Some(ProviderError::UnsupportedCapability(_))
    ));
    assert!(result.response_id.is_none());
    assert!(peer.received_requests().await.unwrap().is_empty());
}

fn observe(result: ClassifierResult) -> Value {
    let answers: Map<String, Value> = result.answers.into_iter().map(|(id, answer)| {
        let answer = match answer {
            ClassifierAnswer::Bool { probability } => json!({"type": "bool", "probability": probability}),
            ClassifierAnswer::Score { score, confidence } => json!({"type": "score", "score": score, "confidence": confidence}),
            ClassifierAnswer::Choice { choice, probabilities, confidence } => json!({
                "type": "choice", "choice": choice, "probabilities": probabilities, "confidence": confidence,
            }),
        };
        (id, answer)
    }).collect();
    let usage = result.usage.map(|usage| json!({
        "input": usage.input_tokens, "output": usage.output_tokens,
        "cacheRead": usage.cache_read_tokens, "cacheWrite": usage.cache_write_tokens, "totalTokens": usage.total_tokens,
        "cost": {"input": usage.cost.input_cost, "output": usage.cost.output_cost,
                 "cacheRead": usage.cost.cache_read_cost, "cacheWrite": usage.cost.cache_write_cost,
                 "total": usage.cost.total, "totalFromProvider": usage.cost.total_from_provider}
    }));
    json!({
        "api": result.api, "provider": result.provider, "model": result.model,
        "stopReason": match result.stop_reason { ClassifierStopReason::Stop => "stop", ClassifierStopReason::Error => "error", ClassifierStopReason::Aborted => "aborted" },
        "answers": answers, "responseId": result.response_id, "usage": usage,
        "errorMessage": result.error_message,
        "errorKind": match result.error {
            None => None,
            Some(ProviderError::Network(_)) => Some("network"),
            Some(ProviderError::StreamError(_)) => Some("stream"),
            Some(ProviderError::AuthFailed(_)) => Some("auth"),
            Some(ProviderError::Cancelled) => Some("cancelled"),
            Some(other) => panic!("unexpected provider failure: {other}"),
        },
    })
}

#[tokio::test]
#[ignore = "driven by the shared Pi Decision replay in scripts/pi-sdk-conformance"]
async fn paired_driver() {
    let base_url = std::env::var("OPI_PI_DECISION_PROBE_BASE").expect("missing replay peer");
    let abort = std::env::var_os("OPI_PI_DECISION_PROBE_ABORT").is_some();
    let fixture = fixture();
    let (models, handle) = register(base_url);
    let record = models
        .classifier_model("decision-gateway", "fixture-model")
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new(|value| {
            println!("PAYLOAD");
            stdout().flush().unwrap();
            let mut value = value.clone();
            value["context"]["state"]["fixture"] = json!("observer");
            Ok(Some(value))
        }))
        .with_on_response(Arc::new({
            let cancel = cancel.clone();
            move |status, headers| {
                let marker = headers
                    .iter()
                    .find_map(|(name, value)| (name == "x-fixture-attempt").then_some(value))
                    .unwrap();
                println!("HEAD {status} {marker}");
                stdout().flush().unwrap();
                if abort {
                    cancel.cancel();
                }
                Ok(())
            }
        }));
    let result = models
        .classify_native(
            record,
            context(&fixture["context"]),
            ClassifierCall {
                timeout: Some(Duration::from_secs(4)),
                cancel,
                callbacks,
                extra_headers: vec![("X-Fixture-Option".into(), "request".into())],
                ..Default::default()
            },
            handle.options(PiDecisionOptions {
                session_id: fixture["sessionId"].as_str().map(str::to_owned),
                ..Default::default()
            }),
        )
        .await;
    println!("RESULT {}", observe(result));
}
