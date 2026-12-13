//! Observe the native and compatible Mistral routes through the public SDK.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt as _;
use opi_ai::api::mistral::{
    MistralConversationsChatApi, MistralOptions, MistralPromptMode, MistralReasoningEffort,
    MistralToolChoice,
};
use opi_ai::auth::{AuthResolver, AuthScheme, ResolvedAuth, StaticAuthResolver};
use opi_ai::catalog::{Catalog, CatalogModel, CatalogOperation, CatalogRecord};
use opi_ai::http::HttpClient;
use opi_ai::identity::{ClientIdentity, UserAgentMode};
use opi_ai::provider::{CacheRetention, ProviderError, ThinkingConfig};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::providers::mistral::{MistralConversationsProvider, mistral_provider};
use opi_ai::{
    AssistantStreamEvent, AuthProvenanceSource, BoxAuthFuture, ChatModelRecord, Models,
    Provider as _, RequestCallbacks, SimpleOptions, SimpleToolChoice, ThinkingLevel,
};
use serde_json::{Value, json};

use super::fixtures::{OwnedRecordingContext, user_request};
use super::paired_transcript::history;

const ENV_KEY: &str = "fixture-mistral-env";
const CALL_KEY: &str = "fixture-mistral-request";

struct MissingKey;

impl AuthResolver for MissingKey {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::CredentialNeeded {
                provider_id: "mistral".into(),
            })
        })
    }
}

#[derive(Default)]
struct Observation {
    phases: Vec<Value>,
    payloads: Vec<Value>,
    chunks: Vec<Value>,
}

fn tool_call(call: &Value) -> Value {
    let original = call["arguments"].as_str().unwrap();
    let mut result = json!({
        "type": "toolCall", "id": call["id"], "name": call["name"],
        "arguments": serde_json::from_str::<Value>(original).ok(),
        "invalid": call["arguments_error"].is_string(),
    });
    if result["invalid"] == true {
        result["argumentsRaw"] = json!(original);
    }
    result
}

fn event(row: &AssistantStreamEvent) -> Value {
    let row = serde_json::to_value(row).unwrap();
    let kind = row["type"]
        .as_str()
        .unwrap()
        .replace("tool_call_", "toolcall_");
    let content = if kind == "toolcall_end" {
        tool_call(&row["tool_call"])
    } else if let Some(value) = row
        .get("delta")
        .or(row.get("content"))
        .or(row.get("reason"))
    {
        if value == "tool_use" {
            json!("toolUse")
        } else {
            value.clone()
        }
    } else {
        Value::Null
    };
    json!([kind, row["content_index"], content])
}

fn native_options(row: &Value) -> MistralOptions {
    let choice = match &row["toolChoice"] {
        Value::Null => None,
        Value::Object(_) => Some(MistralToolChoice::Named(
            row["toolChoice"]["function"]["name"]
                .as_str()
                .unwrap()
                .into(),
        )),
        value => Some(match value.as_str().unwrap() {
            "auto" => MistralToolChoice::Auto,
            "none" => MistralToolChoice::None_,
            "any" => MistralToolChoice::Any,
            "required" => MistralToolChoice::Required,
            other => panic!("unknown native choice: {other}"),
        }),
    };
    MistralOptions::native(
        choice,
        (row["effort"] == "max").then_some(MistralReasoningEffort::Max),
        (row["promptMode"] == "reasoning").then_some(MistralPromptMode::Reasoning),
    )
}

async fn observe(fixture: &Value, row: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let id = row["id"].as_str().unwrap();
    let entry = row["entry"].as_str().unwrap_or("simple");
    let model_key =
        row["model"]
            .as_str()
            .unwrap_or(if entry == "chat" { "chat" } else { "mapped" });
    let model_id = fixture["models"][model_key].as_str().unwrap();
    let base = format!("{peer}/{id}{}", row["baseSuffix"].as_str().unwrap_or(""));
    let env: &[(&str, &str)] = if row["auth"] == "absent" {
        &[]
    } else {
        &[("MISTRAL_API_KEY", ENV_KEY)]
    };
    let context = OwnedRecordingContext::new(env);
    let mut models = Models::new();
    let mut builtin = BuiltinOverrides::default();
    builtin.base_urls.insert("mistral".into(), base.clone());
    register_builtin(&mut models, context, client.clone(), &builtin).unwrap();
    let resolver = Arc::new(StaticAuthResolver::new(
        AuthScheme::Bearer,
        ENV_KEY.to_owned().into(),
    ));
    let mut model = models.get_model("mistral", model_id).unwrap();
    if entry == "chat" {
        let adapter = mistral_provider(Some(base.clone()));
        model = adapter
            .models()
            .iter()
            .find(|model| model.id == model_id)
            .unwrap()
            .clone();
        let auth: Arc<dyn AuthResolver> = if row["auth"] == "absent" {
            Arc::new(MissingKey)
        } else {
            resolver.clone()
        };
        models
            .register_route(
                Box::new(adapter),
                auth,
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
    } else {
        model = model.with_base_url(&base);
    }
    if row["model"] == "mapless" {
        model.thinking_level_map = opi_ai::model_info::ThinkingLevelMap::reasoning_default();
    }
    if row["headers"] == "overrides" || row["headers"] == "remove" {
        model.headers = [
            ("X-Affinity", "model-affinity"),
            ("X-Fixture-Drop", "remove-me"),
            ("X-Fixture-Keep", "model-keep"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), Some(value.to_owned())))
        .collect();
    }
    if row["headers"] == "direct-case" || row["headers"] == "direct-remove" {
        model.headers = vec![
            ("X-Affinity".into(), Some("model-first".into())),
            ("x-affinity".into(), Some("model-last".into())),
        ];
    }
    if row["modelStrict"] == true || row["nativeSystem"] == true {
        // Parse the same public source compatibility fields as a migrated catalog.
        let mut source = Catalog::builtin()
            .unwrap()
            .model("mistral", CatalogOperation::Chat, model_id)
            .unwrap()
            .raw
            .clone();
        source["baseUrl"] = json!(base);
        source["compat"] = json!({
            "supportsStrictMode": row["modelStrict"],
            "supportsMidConvoSystemMessages": row["nativeSystem"],
        });
        model = CatalogModel::parse("mistral", &source)
            .unwrap()
            .to_chat_model_info()
            .unwrap();
    }
    let mut request = user_request(model_id, "Continue");
    let mut source = if row["history"] == true {
        history(&fixture["history"], &Value::Null)
    } else {
        opi_ai::transcript::Context {
            messages: request.context.messages().to_vec(),
            ..Default::default()
        }
    };
    if row["tool"] == true {
        let tool = &fixture["tool"];
        let constrained = row["strict"]
            .as_str()
            .map(|strict| json!({"type":"json_schema", "strict": strict}));
        source.tools.push(serde_json::from_value(json!({
            "name": tool["name"], "description": tool["description"], "input_schema": tool["parameters"],
            "constrained_sampling": constrained,
        })).unwrap());
    }
    request.context = opi_ai::transcript::normalize_context(source).unwrap();
    if row["strictReplay"] == true {
        request.projection.replay = opi_ai::replay::ReplayProjection::Strict;
    }
    request.max_tokens = (!row.get("maxTokens").is_some_and(Value::is_null)).then_some(96);
    request.temperature = Some(0.25);
    request.timeout = Some(Duration::from_millis(if row["timeout"].is_string() {
        140
    } else {
        5000
    }));
    request.cache_retention = if row["cacheRetention"] == "none" {
        CacheRetention::Disabled
    } else {
        CacheRetention::None
    };
    request.session_id = row["session"].as_str().map(str::to_owned);
    if row["thinking"] == "high" {
        request.thinking = ThinkingConfig {
            enabled: true,
            level: ThinkingLevel::High,
            ..Default::default()
        };
    }
    let recording = Arc::new(Mutex::new(Observation::default()));
    let cancel = request.cancel.clone();
    let payload_behavior = row["payload"].clone();
    let cancel_response = row["cancel"] == "response";
    let reject_second_raw = row["observer"] == "reject";
    let mut callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new({
            let recording = recording.clone();
            move |body| {
                let mut observed = recording.lock().unwrap();
                observed.phases.push(json!(["payload"]));
                observed.payloads.push(body.clone());
                match payload_behavior.as_str() {
                    Some("reject") => {
                        Err(opi_ai::CallbackError::new("synthetic payload rejection"))
                    }
                    Some("replace") => {
                        let mut replacement = body.clone();
                        replacement["temperature"] = json!(0.5);
                        Ok(Some(replacement))
                    }
                    _ => Ok(None),
                }
            }
        }))
        .with_on_response(Arc::new({
            let recording = recording.clone();
            let cancel = cancel.clone();
            move |status, headers| {
                let tag = headers
                    .iter()
                    .find(|(name, _)| name == "x-mistral-fixture")
                    .map(|(_, value)| value);
                recording
                    .lock()
                    .unwrap()
                    .phases
                    .push(json!(["response", status, tag]));
                if cancel_response {
                    cancel.cancel();
                }
                Ok(())
            }
        }))
        .with_async_on_raw({
            let recording = recording.clone();
            move |chunk| {
                let recording = recording.clone();
                async move {
                    let mut observed = recording.lock().unwrap();
                    observed.phases.push(json!(["raw"]));
                    observed.chunks.push(chunk);
                    if reject_second_raw && observed.chunks.len() == 2 {
                        return Err(opi_ai::CallbackError::new("synthetic raw rejection"));
                    }
                    Ok(())
                }
            }
        });
    match row["headers"].as_str() {
        Some("overrides") => {
            callbacks = callbacks.with_chat_headers(vec![
                ("x-affinity".into(), Some("call-affinity".into())),
                ("x-fixture-drop".into(), None),
            ]);
        }
        Some("remove") => {
            callbacks = callbacks.with_chat_headers(vec![("x-affinity".into(), None)])
        }
        Some("direct-remove") => {
            callbacks = callbacks.with_chat_headers(vec![
                ("X-Affinity".into(), Some("call-first".into())),
                ("x-affinity".into(), None),
            ]);
        }
        Some("protected") => {
            callbacks = callbacks.with_chat_headers(vec![(
                "authorization".into(),
                Some("Bearer fixture-mistral-header".into()),
            )])
        }
        _ => {}
    }
    request.callbacks = callbacks;
    if row["auth"] == "request" {
        request = request.with_auth_api_key(CALL_KEY.to_owned().into());
    }
    if row["headers"] == "overrides" {
        request = request.with_client_identity(ClientIdentity {
            user_agent: Some(UserAgentMode::Custom("fixture-mistral-client/1".into())),
            ..Default::default()
        });
    }
    if row["cancel"] == "before" {
        cancel.cancel();
    }
    let record = ChatModelRecord::new("mistral", model.clone());
    let mut call = if matches!(entry, "native" | "direct") && row["auth"] != "absent" {
        let route = MistralConversationsProvider::new(Some(base));
        let api = MistralConversationsChatApi::new(route, model).unwrap();
        let handle = models
            .register_chat_api(Arc::new(api), resolver, AuthProvenanceSource::Static)
            .unwrap();
        let options = handle.options(native_options(row));
        if entry == "direct" {
            let auth = ResolvedAuth {
                scheme: AuthScheme::Bearer,
                secret: CALL_KEY.to_owned().into(),
                base_url: None,
                account_id: None,
                env: Default::default(),
                provenance: Default::default(),
            };
            models.stream_direct(record, request, options, auth)
        } else {
            models.stream(record, request, options)
        }
    } else {
        let simple = SimpleOptions {
            tool_choice: (row["toolChoice"] == "auto").then_some(SimpleToolChoice::Auto),
            ..Default::default()
        };
        models.stream_simple(record, request, simple)
    };
    let mut events = Vec::new();
    while let Some(item) = call.next().await {
        let item = match item {
            Ok(ref event_) => event(event_),
            Err(ref failure) => json!(["error", null, failure.message().stop_reason.as_str()]),
        };
        recording
            .lock()
            .unwrap()
            .phases
            .push(json!(["event", item[0]]));
        if (row["cancel"] == "delta" && item[0] == "text_delta")
            || (row["cancel"] == "start" && item[0] == "start")
        {
            cancel.cancel();
        }
        events.push(item);
    }
    let (message, cause) = match call.result_after_cleanup().await {
        Ok(message) => (message, None),
        Err(error) => {
            let (message, cause) = error.into_parts();
            (message, Some(format!("{:?}", cause.category())))
        }
    };
    let cleanup: Value = if matches!(row["cancel"].as_str(), Some("response" | "delta" | "start")) {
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
    let content = serde_json::to_value(&message.content).unwrap();
    let content: Vec<_> = content
        .as_array()
        .unwrap()
        .iter()
        .map(|block| match block["type"].as_str().unwrap() {
            "tool_call" => tool_call(&block["tool_call"]),
            "text" => json!({"type":"text","text":block["text"]}),
            "thinking" => json!({"type":"thinking","thinking":block["thinking"]}),
            _ => block.clone(),
        })
        .collect();
    let usage = &message.usage;
    let recorded = recording.lock().unwrap();
    let stop = serde_json::to_value(message.stop_reason).unwrap();
    json!({
        "id": id, "phases": recorded.phases, "payloads": recorded.payloads, "chunks": recorded.chunks,
        "events": events, "syncError": null, "cleanup": cleanup,
        "result": {
            "api": message.wire.map(|wire| wire.as_str()),
            "provider": message.provider, "model": message.model, "content": content,
            "usage": [u64::from(usage.input_tokens), u64::from(usage.output_tokens),
                u64::from(usage.cache_read_tokens), u64::from(usage.cache_write_tokens), usage.total_tokens.unwrap_or(0)],
            "usageReported": usage.is_reported(), "reportedTotal": usage.total_tokens, "cost": usage.cost.total,
            "stop": if stop == "tool_use" { json!("toolUse") } else { stop },
            "rawStop": message.raw_stop_reason, "responseId": message.response_id, "error": message.error_message,
            "cause": cause,
        },
    })
}

#[tokio::test]
#[ignore = "requires the pinned Pi Mistral comparison and a loopback peer"]
async fn observe_pi_1_6_1_mistral() {
    let peer = std::env::var("OPI_MISTRAL_PEER").unwrap();
    let origin = url::Url::parse(&peer).unwrap();
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.origin().ascii_serialization(), peer);
    let path = std::env::var_os("OPI_MISTRAL_FIXTURE").unwrap();
    let data: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let client = Arc::new(HttpClient::new());
    let mut models = Models::new();
    register_builtin(
        &mut models,
        OwnedRecordingContext::new(&[]),
        client.clone(),
        &Default::default(),
    )
    .unwrap();
    let catalog: Vec<_> = models
        .get_all_models(Some("mistral"))
        .into_iter()
        .filter_map(|record| match record {
            CatalogRecord::Chat(model) => Some((model.id, model.wire_api.as_str())),
            _ => None,
        })
        .collect();
    let chat = mistral_provider(None);
    let legacy: Vec<_> = chat
        .models()
        .iter()
        .map(|model| [model.id.as_str(), model.wire_api.as_str()])
        .collect();
    let mut cases = Vec::new();
    for row in data["cases"].as_array().unwrap() {
        cases.push(observe(&data, row, &peer, &client).await);
    }
    println!(
        "MISTRAL {}",
        json!({"public":{"provider":"mistral", "catalog":catalog, "legacy":legacy}, "cases":cases})
    );
}
