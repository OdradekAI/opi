//! Observe Pi Messages through the registered and direct public SDK entries.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_ai::api::pi_messages::{PiMessagesChatApi, PiMessagesOptions, PiMessagesToolChoice};
use opi_ai::auth::{AuthEnv, AuthScheme, ResolvedAuth};
use opi_ai::catalog::CatalogModel;
use opi_ai::http::HttpClient;
use opi_ai::identity::{ClientIdentity, UserAgentMode};
use opi_ai::message::{AssistantMessage, Message};
use opi_ai::provider::{CacheRetention, ThinkingConfig};
use opi_ai::providers::collection::{radius_chat_auth, register_builtin_radius};
use opi_ai::providers::pi_messages::RadiusGateway;
use opi_ai::{
    AssistantStreamEvent, AuthProvenanceSource, ChatModelRecord, InMemoryCredentialStore, Models,
    ModelsRefreshOptions, RequestCallbacks, SimpleOptions, SimpleToolChoice, ThinkingLevel,
};
use serde_json::{Value, json};

use super::fixtures::{OwnedRecordingContext, user_request};
use super::paired_transcript::{history, observed_blocks};

const ENV_KEY: &str = "fixture-radius-env";
const CALL_KEY: &str = "fixture-radius-request";

#[derive(Default)]
struct Observation {
    phases: Vec<Value>,
    payloads: Vec<Value>,
    raw: Vec<Value>,
}

fn cost(value: &opi_ai::stream::CostBreakdown) -> Value {
    json!([
        value.input_cost,
        value.output_cost,
        value.cache_read_cost,
        value.cache_write_cost,
        value.total,
        value.total_from_provider
    ])
}

fn result(message: &AssistantMessage) -> Value {
    let usage = &message.usage;
    json!({
        "api":message.wire.map(|value|value.as_str()), "provider":message.provider, "model":message.model,
        "content":observed_blocks(&serde_json::to_value(&message.content).unwrap()),
        "usage":[u64::from(usage.input_tokens), u64::from(usage.output_tokens),
            u64::from(usage.cache_read_tokens), u64::from(usage.cache_write_tokens),
            usage.cache_write_1h_tokens, usage.reasoning_tokens, usage.total_tokens],
        "usageReported":usage.is_reported(), "cost":cost(&usage.cost),
        "stop":message.stop_reason.as_str(), "error":message.error_message,
        "responseId":message.response_id, "responseModel":message.response_model,
        "thinking":message.provider_thinking_level,
        "rewrite":message.diagnostics.iter().find(|diagnostic| diagnostic.kind == "pi_messages_rewrite")
            .and_then(|diagnostic| diagnostic.detail.as_deref()).map(|value| serde_json::from_str::<Value>(value).unwrap()),
    })
}

fn trace_event(event: &AssistantStreamEvent) -> Value {
    let row = serde_json::to_value(event).unwrap();
    let kind = row["type"]
        .as_str()
        .unwrap()
        .replace("tool_call_", "toolcall_");
    let content = match kind.as_str() {
        "toolcall_end" => {
            observed_blocks(&json!([{"type":"tool_call", "tool_call":row["tool_call"]}]))[0].clone()
        }
        "done" => json!(match event {
            AssistantStreamEvent::Done { reason, .. } => reason.as_str(),
            _ => unreachable!(),
        }),
        _ => row
            .get("delta")
            .or(row.get("content"))
            .cloned()
            .unwrap_or_default(),
    };
    json!([kind, row["content_index"], content])
}

fn native_options(options: &Value, level: Option<ThinkingLevel>) -> PiMessagesOptions {
    let choice = match &options["toolChoice"] {
        Value::Null => None,
        Value::Object(value) => Some(PiMessagesToolChoice::Function {
            name: value["function"]["name"].as_str().unwrap().to_owned(),
        }),
        value => Some(match value.as_str().unwrap() {
            "auto" => PiMessagesToolChoice::Auto,
            "none" => PiMessagesToolChoice::None_,
            "required" => PiMessagesToolChoice::Required,
            other => panic!("unknown tool choice {other}"),
        }),
    };
    PiMessagesOptions::native(level, choice, options["debug"] == true)
}

async fn observe(fixture: &Value, row: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let id = row["id"].as_str().unwrap();
    let options = &row["options"];
    let entry = row["entry"].as_str().unwrap_or("simple");
    let header_options = matches!(row["headers"].as_str(), Some("overlay" | "transform"));
    let base = format!("{peer}/{id}{}", row["baseSuffix"].as_str().unwrap_or(""));
    let key = if row["auth"] == "absent" {
        ""
    } else {
        CALL_KEY
    };
    let env = if key.is_empty() {
        &[][..]
    } else {
        &[("RADIUS_API_KEY", ENV_KEY)][..]
    };
    let context = OwnedRecordingContext::new(env);
    let mut source = fixture["model"].clone();
    source["type"] = json!("chat");
    source["api"] = json!("pi-messages");
    source["baseUrl"] = json!(base);
    let mut model = CatalogModel::parse("radius", &source)
        .unwrap()
        .to_chat_model_info()
        .unwrap();
    if header_options && entry == "simple" {
        model.headers = [
            ("X-Fixture-Mark", "model"),
            ("X-Fixture-Drop", "drop"),
            ("X-Fixture-Keep", "keep"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), Some(value.to_owned())))
        .collect();
    }
    let mut models = Models::new();
    let credentials = Arc::new(InMemoryCredentialStore::new());
    models.set_credential_store(credentials.clone());
    let gateway = Arc::new(RadiusGateway::new(&base, client.clone()).unwrap());
    register_builtin_radius(&mut models, context.clone(), gateway.clone()).unwrap();
    let refresh = if entry == "radius" {
        let model_id = model.id.clone();
        let before = models.get_model("radius", &model_id).is_some();
        let report = models
            .refresh(ModelsRefreshOptions {
                providers: Some(["radius".to_owned()].into_iter().collect()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            report.find("radius").unwrap().outcome,
            opi_ai::RefreshOutcome::Published { models: 1 }
        );
        model = models.get_model("radius", &model_id).unwrap();
        assert!(!before);
        json!([[], [[model.id, model.wire_api.as_str()]]])
    } else {
        Value::Null
    };
    let mut request = user_request(&model.id, "Continue");
    if row["history"] == true {
        let mut ctx = history(&fixture["history"], &fixture["tools"]);
        let Message::Assistant(assistant) = &mut ctx.messages[1] else {
            unreachable!()
        };
        let usage = &fixture["usage"];
        assistant.usage = serde_json::from_value(json!({
            "input_tokens":usage["input"], "output_tokens":usage["output"],
            "cache_read_tokens":usage["cacheRead"], "cache_write_tokens":usage["cacheWrite"],
            "cache_write_1h_tokens":usage["cacheWrite1h"], "reasoning_tokens":usage["reasoning"],
            "total_tokens":usage["totalTokens"],
            "cost":{"input_cost":usage["cost"]["input"], "output_cost":usage["cost"]["output"],
                "cache_read_cost":usage["cost"]["cacheRead"], "cache_write_cost":usage["cost"]["cacheWrite"],
                "total":usage["cost"]["total"], "total_from_provider":true},
        })).unwrap();
        request.context = opi_ai::transcript::normalize_context(ctx).unwrap();
    }
    let level = match options["reasoning"].as_str() {
        Some("off") => Some(ThinkingLevel::None),
        Some("high") => Some(ThinkingLevel::High),
        Some("xhigh") => Some(ThinkingLevel::XHigh),
        None => None,
        other => panic!("unknown thinking level {other:?}"),
    };
    request.thinking = level.map_or_else(ThinkingConfig::default, |level| ThinkingConfig {
        enabled: true,
        level,
        ..Default::default()
    });
    request.max_tokens = options["maxTokens"].as_u64();
    request.temperature = options["temperature"].as_f64();
    request.session_id = options["sessionId"].as_str().map(str::to_owned);
    request.cache_retention = match options["cacheRetention"].as_str() {
        Some("none") => CacheRetention::Disabled,
        Some("short") => CacheRetention::Short,
        _ => CacheRetention::None,
    };

    let recording = Arc::new(Mutex::new(Observation::default()));
    let cancel = request.cancel.clone();
    let cancel_response = row["cancel"] == "response";
    let hook = row["hook"].as_str().unwrap_or_default().to_owned();
    let mut callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new({
            let (recording, hook) = (recording.clone(), hook.clone());
            move |body| {
                let mut observed = recording.lock().unwrap();
                observed.phases.push(json!(["payload"]));
                observed.payloads.push(body.clone());
                match hook.as_str() {
                    "replace" => {
                        let mut changed = body.clone();
                        changed["options"]["temperature"] = json!(0.5);
                        Ok(Some(changed))
                    }
                    "payload" => Err(opi_ai::CallbackError::new("fixture payload callback")),
                    _ => Ok(None),
                }
            }
        }))
        .with_on_response(Arc::new({
            let (recording, hook, cancel) = (recording.clone(), hook.clone(), cancel.clone());
            move |status, headers| {
                let marker = headers
                    .iter()
                    .find(|(name, _)| name == "x-pi-messages-fixture")
                    .map(|(_, value)| value);
                recording
                    .lock()
                    .unwrap()
                    .phases
                    .push(json!(["response", status, marker]));
                if cancel_response {
                    cancel.cancel();
                }
                if hook == "response" {
                    return Err(opi_ai::CallbackError::new("fixture response callback"));
                }
                Ok(())
            }
        }))
        .with_async_on_raw({
            let recording = recording.clone();
            move |event| {
                let (recording, hook) = (recording.clone(), hook.clone());
                async move {
                    let mut observed = recording.lock().unwrap();
                    observed.phases.push(json!(["raw", event["type"]]));
                    let reject = hook == "raw" && event["type"] == "text_delta";
                    observed.raw.push(event);
                    if reject {
                        return Err(opi_ai::CallbackError::new("fixture raw callback"));
                    }
                    Ok(())
                }
            }
        });
    if header_options {
        callbacks = callbacks.with_chat_headers(vec![
            ("X-Fixture-Mark".into(), Some("first".into())),
            ("x-fixture-mark".into(), Some("last".into())),
            ("X-Fixture-Drop".into(), None),
        ]);
    } else if row["headers"] == "protected" {
        callbacks = callbacks.with_chat_headers(vec![(
            "authorization".into(),
            Some("Bearer fixture-radius-header".into()),
        )]);
    }
    if row["headers"] == "transform" {
        callbacks = callbacks.with_chat_header_transform({
            let recording = recording.clone();
            move |mut fields| {
                let recording = recording.clone();
                async move {
                    recording.lock().unwrap().phases.push(json!(["headers"]));
                    fields.retain(|(name, _)| {
                        !name.eq_ignore_ascii_case("x-fixture-mark")
                            && !name.eq_ignore_ascii_case("x-fixture-keep")
                    });
                    fields.push(("x-fixture-mark".into(), Some("transformed".into())));
                    fields.push(("x-fixture-keep".into(), None));
                    Ok(fields)
                }
            }
        });
    }
    request.callbacks = callbacks;
    if header_options {
        request = request.with_client_identity(ClientIdentity {
            user_agent: Some(UserAgentMode::Custom("fixture-radius-client/1".into())),
            ..Default::default()
        });
    }
    let auth_env: AuthEnv = row["envRetention"]
        .as_str()
        .map(|value| [("PI_CACHE_RETENTION".into(), value.into())].into())
        .unwrap_or_default();
    request = request.with_auth_env(auth_env.clone());
    if row["auth"] == "request" {
        request = request.with_auth_api_key(CALL_KEY.into());
    }
    if row["cancel"] == "before" {
        cancel.cancel();
    }

    let record = ChatModelRecord::new("radius", model.clone());
    let api = PiMessagesChatApi::new(gateway.chat_provider(vec![model.clone()]), model).unwrap();
    let simple = SimpleOptions {
        tool_choice: match options["toolChoice"].as_str() {
            Some("auto") => Some(SimpleToolChoice::Auto),
            Some("none") => Some(SimpleToolChoice::None),
            _ => None,
        },
        ..Default::default()
    };
    let native = if matches!(entry, "native" | "lazy" | "direct" | "direct-simple") {
        let adapter_options = if entry == "direct-simple" && options["debug"] != true {
            PiMessagesOptions::from_simple(&simple)
        } else {
            native_options(options, level)
        };
        Some(
            models
                .register_chat_api(
                    Arc::new(api),
                    radius_chat_auth(context, credentials, gateway.oauth_flow()),
                    AuthProvenanceSource::Environment {
                        name: "RADIUS_API_KEY".into(),
                    },
                )
                .unwrap()
                .options(adapter_options),
        )
    } else {
        None
    };
    let mut call = match (entry, native) {
        ("native", Some(options)) => models.stream(record, request, options),
        ("lazy" | "direct" | "direct-simple", Some(options)) => models.stream_direct(
            record,
            request,
            options,
            ResolvedAuth {
                scheme: AuthScheme::Bearer,
                secret: key.into(),
                env: auth_env,
                base_url: None,
                account_id: None,
                provenance: Default::default(),
            },
        ),
        (_, None) => models.stream_simple(record, request, simple),
        _ => unreachable!(),
    };
    let mut events = Vec::new();
    let mut preview = Value::Null;
    while let Some(item) = call.next().await {
        let event = match item {
            Ok(ref event) => trace_event(event),
            Err(ref error) => json!(["error", null, error.message().stop_reason.as_str()]),
        };
        recording
            .lock()
            .unwrap()
            .phases
            .push(json!(["event", event[0]]));
        if row["cancel"] == "delta" && event[0] == "text_delta" {
            cancel.cancel();
        }
        if let Ok(AssistantStreamEvent::ToolCallDelta {
            content_index,
            partial,
            ..
        }) = item
            && row["reply"] == "tools"
        {
            let content = serde_json::to_value(&partial.content[content_index]).unwrap();
            preview =
                serde_json::from_str(content["tool_call"]["arguments"].as_str().unwrap()).unwrap();
            reqwest::get(format!("{peer}/preview/{id}"))
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        events.push(event);
    }
    let (message, cause) = match call.result_after_cleanup().await {
        Ok(message) => (message, None),
        Err(error) => {
            let (message, cause) = error.into_parts();
            (message, Some(format!("{:?}", cause.category())))
        }
    };
    let cleanup: Value = if row["cancel"] == "response" || row["cancel"] == "delta" {
        reqwest::get(format!("{peer}/cleanup/{id}"))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    } else {
        Value::Null
    };
    let observed = recording.lock().unwrap();
    json!({"id":id, "phases":observed.phases, "payloads":observed.payloads, "raw":observed.raw,
        "events":events, "preview":preview, "cleanup":cleanup, "result":result(&message), "cause":cause, "refresh":refresh})
}

#[tokio::test]
#[ignore = "requires the pinned Pi Messages package and a controlled loopback peer"]
async fn observe_pi_1_6_1_pi_messages() {
    let peer = std::env::var("OPI_PI_MESSAGES_PEER").unwrap();
    let origin = url::Url::parse(&peer).unwrap();
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.origin().ascii_serialization(), peer);
    let path = std::env::var_os("OPI_PI_MESSAGES_FIXTURE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let client = Arc::new(HttpClient::new());
    let mut cases = Vec::new();
    for row in fixture["cases"].as_array().unwrap() {
        cases.push(observe(&fixture, row, &peer, &client).await);
    }
    let mut models = Models::new();
    register_builtin_radius(
        &mut models,
        OwnedRecordingContext::new(&[]),
        Arc::new(RadiusGateway::new(opi_ai::providers::pi_messages::BASE_URL, client).unwrap()),
    )
    .unwrap();
    let mut catalog: Vec<_> = models
        .get_models(Some("radius"))
        .into_iter()
        .map(|model| (model.id, model.wire_api.as_str()))
        .collect();
    catalog.sort();
    println!(
        "PI_MESSAGES {}",
        json!({"public":{"catalog":catalog}, "cases":cases})
    );
}
