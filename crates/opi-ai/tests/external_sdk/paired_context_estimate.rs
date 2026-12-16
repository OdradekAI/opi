//! Published context-estimate comparison through consumer-facing request budgets.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_ai::api::openai_completions::{OpenAiCompletionsChatApi, OpenAiCompletionsOptions};
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::catalog::CatalogModel;
use opi_ai::context::{
    ContextUsageEstimate, TextAndImageContent, calculate_context_tokens, estimate_context_tokens,
    estimate_message_tokens, estimate_text_and_image_content_tokens, estimate_text_tokens,
};
use opi_ai::http::HttpClient;
use opi_ai::message::{AssistantMessage, InputContent, Message, OutputContent, ToolDef};
use opi_ai::provider::CacheRetention;
use opi_ai::providers::{
    anthropic::AnthropicProvider, openai::OpenAiChatProvider,
    openai_responses::OpenAiResponsesProvider,
};
use opi_ai::request_options::clamp_max_tokens_to_context;
use opi_ai::stream::Usage;
use opi_ai::transcript::{Context, TranscriptContext, normalize_context};
use opi_ai::{
    ApiKind, AuthProvenanceSource, ChatModelRecord, ModelInfo, Models, Provider, RequestCallbacks,
    SimpleOptions,
};
use serde_json::{Value, json};

use super::fixtures::{base_request, message_text};

fn table(rows: &Value, render: impl Fn(&str, &Value) -> Value) -> Value {
    Value::Object(
        rows.as_object()
            .unwrap()
            .iter()
            .map(|(key, row)| (key.clone(), render(key, row)))
            .collect(),
    )
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn repeated(value: &Value) -> String {
    text(&value[0]).repeat(value[1].as_u64().unwrap().try_into().unwrap())
}

fn usage(spec: &Value) -> Usage {
    let bucket = |key: &str| spec[key].as_u64().unwrap_or_default().try_into().unwrap();
    let mut usage = Usage::reported(
        bucket("input"),
        bucket("output"),
        bucket("cacheRead"),
        bucket("cacheWrite"),
        spec["cacheWrite1h"].as_u64(),
        spec["reasoning"].as_u64(),
    )
    .with_total_tokens(spec["totalTokens"].as_u64());
    usage.reported = spec["reported"] != false;
    usage
}

fn estimate_values(estimate: ContextUsageEstimate) -> Value {
    json!({"tokens":estimate.tokens,"usageTokens":estimate.usage_tokens,
        "trailingTokens":estimate.trailing_tokens,"lastUsageIndex":estimate.last_usage_index})
}

pub(super) fn estimate(transcript: &TranscriptContext) -> Value {
    estimate_values(estimate_context_tokens(None, transcript.messages(), &[]))
}

fn tools(refs: &Value, fixture: &Value) -> Vec<ToolDef> {
    array(refs)
        .iter()
        .map(|key| {
            let tool = &fixture["tools"][text(key)];
            let constraint = &tool["constrainedSampling"];
            let constraint = if constraint["type"] == "grammar" {
                json!({"type":"grammar","openaiLark":constraint["variants"]["openai_lark"],
                    "openaiRegex":constraint["variants"]["openai_regex"]})
            } else {
                constraint.clone()
            };
            serde_json::from_value(
                json!({"name":tool["name"],"description":tool["description"],
                "input_schema":tool["parameters"],"constrained_sampling":constraint}),
            )
            .unwrap()
        })
        .collect()
}

fn input_blocks(content: &Value) -> Value {
    if let Some(value) = content.as_str() {
        return json!([{"type":"text","text":value}]);
    }
    Value::Array(
        array(content)
            .iter()
            .map(|block| {
                if block["type"] == "image" {
                    json!({"type":"image","media_type":block["mimeType"],
                        "source":{"type":"base64","data":block["data"]}})
                } else {
                    block.clone()
                }
            })
            .collect(),
    )
}

fn assistant_blocks(content: &Value) -> Vec<Value> {
    array(content)
        .iter()
        .map(|block| match text(&block["type"]) {
            "text" => {
                json!({"type":"text","text":block["text"],"signature":block["textSignature"]})
            }
            "thinking" if block["redacted"] == true => {
                json!({"type":"redacted_thinking","data":repeated(&block["signatureRepeat"])})
            }
            "thinking" => json!({"type":"thinking","thinking":block["thinking"],
                "signature":block["thinkingSignature"]}),
            "toolCall" => {
                json!({"type":"tool_call","tool_call":{"id":block["id"],"name":block["name"],
                "arguments":block["argumentsText"],"arguments_error":block["argumentsError"]}})
            }
            other => panic!("unknown assistant block {other}"),
        })
        .collect()
}

pub(super) fn message(key: &str, fixture: &Value) -> Message {
    let row = &fixture["messages"][key];
    let timestamp = &row["timestamp"];
    let content = if let Some(name) = row["contentRef"].as_str() {
        fixture["content"][name].clone()
    } else if row["repeat"].is_array() {
        json!(repeated(&row["repeat"]))
    } else {
        row["content"].clone()
    };
    let value = match text(&row["role"]) {
        "system" => {
            let body = content.as_str().map(str::to_owned).unwrap_or_else(|| {
                let blocks: Vec<InputContent> =
                    serde_json::from_value(input_blocks(&content)).unwrap();
                opi_ai::message::content_text(&blocks)
            });
            json!({"role":"system","content":body,"timestamp_ms":timestamp,"sections":row.get("sections").cloned().unwrap_or_else(||json!({})),
                "tools_added":tools(&row["toolsAdded"],fixture),"tools_removed":array(&row["toolsRemoved"])})
        }
        "user" => json!({"role":"user","content":input_blocks(&content),"timestamp_ms":timestamp}),
        "toolResult" => {
            json!({"role":"tool_result","content":input_blocks(&content),"timestamp_ms":timestamp,
            "tool_call_id":row["toolCallId"],"tool_name":row["toolName"],"is_error":row["isError"],"details":row["details"]})
        }
        "assistant" => {
            let wire = row["api"].as_str().unwrap_or("openai-completions");
            let api = if wire == "anthropic-messages" {
                ApiKind::Anthropic
            } else {
                ApiKind::OpenAi
            };
            let reported = row["usage"]
                .as_str()
                .map_or_else(Usage::unknown, |id| usage(&fixture["usage"][id]));
            let stop = match row["stopReason"].as_str().unwrap_or("stop") {
                "toolUse" => "tool_use",
                other => other,
            };
            json!({"role":"assistant","content":assistant_blocks(&content),"api":api,"wire":wire,
                "provider":row["provider"].as_str().unwrap_or("openai"),
                "model":row["model"].as_str().unwrap_or("gpt-4o-mini"),
                "timestamp_ms":timestamp,"usage":reported,"stop_reason":stop})
        }
        role => panic!("unknown role {role}"),
    };
    serde_json::from_value(value).unwrap_or_else(|error| panic!("{key}: {error}"))
}

pub(super) fn context(history: &str, fixture: &Value) -> Context {
    let row = &fixture["histories"][history];
    Context {
        system_prompt: row["systemPrompt"].as_str().map(str::to_owned),
        messages: array(&row["messages"])
            .iter()
            .map(|key| message(text(key), fixture))
            .collect(),
        tools: tools(&row["tools"], fixture),
    }
}

fn content_estimates(content: &Value) -> Value {
    let blocks = input_blocks(content);
    let input: Vec<InputContent> = serde_json::from_value(blocks.clone()).unwrap();
    let output: Vec<OutputContent> = serde_json::from_value(blocks).unwrap();
    let standalone = estimate_text_and_image_content_tokens(content.as_str().map_or(
        TextAndImageContent::Input(&input),
        TextAndImageContent::Text,
    ));
    assert_eq!(
        standalone,
        estimate_text_and_image_content_tokens(TextAndImageContent::Output(&output))
    );
    let user =
        serde_json::from_value(json!({"role":"user","content":input,"timestamp_ms":1})).unwrap();
    let result = serde_json::from_value(
        json!({"role":"tool_result","content":output,"timestamp_ms":1,
        "tool_call_id":"unused","tool_name":"unused","is_error":true}),
    )
    .unwrap();
    let user = estimate_message_tokens(&user);
    json!({"standalone":standalone,"user":user,"result":estimate_message_tokens(&result)})
}

fn utilities(fixture: &Value) -> Value {
    json!({
        "text":table(&fixture["text"], |_, value| json!(estimate_text_tokens(text(value)))),
        "content":table(&fixture["content"], |_, value| content_estimates(value)),
        "usage":table(&fixture["usage"], |_, value| json!(calculate_context_tokens(&usage(value)))),
        "message":table(&fixture["messages"], |key, _| json!(estimate_message_tokens(&message(key,fixture)))),
        "history":table(&fixture["histories"], |key, _| estimate(&normalize_context(context(key,fixture)).unwrap())),
    })
}

fn selection(route: &str) -> (&'static str, &'static str, &'static str) {
    match route {
        "chat" => ("openai", "openai-completions", "gpt-4o-mini"),
        "responses" => ("openai", "openai-responses", "gpt-4o-mini"),
        "anthropic" => ("anthropic", "anthropic-messages", "claude-sonnet-4-5"),
        other => panic!("unknown route {other}"),
    }
}

fn model(
    test: &Value,
    route: &str,
    provider: &str,
    api: &str,
    id: &str,
    base_url: &str,
) -> ModelInfo {
    let mut catalog = json!({"type":"chat","provider":provider,"api":api,"id":id,"name":id,"baseUrl":base_url,
        "contextWindow":test["window"].as_u64().unwrap_or(10_000),
        "maxTokens":test["modelMax"].as_u64().unwrap_or(8_000),
        "input":["text","image"],"reasoning":false,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}});
    if route == "chat" {
        catalog["compat"] = json!({"supportsStore":false,"maxTokensField":"max_tokens","supportsDeveloperRole":false});
    }
    CatalogModel::parse(provider, &catalog)
        .unwrap()
        .to_chat_model_info()
        .unwrap()
}

async fn send(
    test: &Value,
    id: &str,
    history: Context,
    feed: Option<&str>,
    client: &Arc<HttpClient>,
    peer: &str,
) -> (AssistantMessage, Value) {
    let route = text(&test["route"]);
    let (provider, api, model_id) = selection(route);
    let base_url = format!(
        "{peer}/{id}{}",
        if route == "anthropic" { "" } else { "/v1" }
    );
    let model = model(test, route, provider, api, model_id, &base_url);
    let record = ChatModelRecord::new(provider, model.clone());
    let spec = format!("{provider}:{model_id}");
    let mut request = base_request(&spec);
    request.context = normalize_context(history).unwrap();
    request.max_tokens = None;
    request.cache_retention = CacheRetention::Disabled;
    let maximum = test["maxTokens"].as_u64();
    let occupied = estimate(&request.context);
    let cap = clamp_max_tokens_to_context(
        &model,
        &request.context,
        maximum.unwrap_or(model.capabilities.max_output_tokens),
    );
    let payload = Arc::new(Mutex::new(Vec::new()));
    let response = Arc::new(Mutex::new(Vec::new()));
    request.callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new({
            let payload = payload.clone();
            move |body| {
                payload.lock().unwrap().push(body.clone());
                Ok(None)
            }
        }))
        .with_on_response(Arc::new({
            let response = response.clone();
            move |status, _| {
                response.lock().unwrap().push(status);
                Ok(())
            }
        }));
    let cancel = request.cancel.clone();
    let mut models = Models::new();
    let scheme = if route == "anthropic" {
        AuthScheme::ApiKey
    } else {
        AuthScheme::Bearer
    };
    let auth = Arc::new(StaticAuthResolver::new(
        scheme,
        "synthetic-context-estimate".to_owned().into(),
    ));
    let chat = || {
        OpenAiChatProvider::for_route(
            Some(base_url.clone()),
            provider.into(),
            Default::default(),
            vec![model.clone()],
            client.clone(),
        )
    };
    let mut call = if test["native"] == true {
        let adapter = OpenAiCompletionsChatApi::new(Arc::new(chat()), model).unwrap();
        let handle = models
            .register_chat_api(Arc::new(adapter), auth, AuthProvenanceSource::Static)
            .unwrap();
        request.max_tokens = maximum;
        models.stream(
            record,
            request,
            handle.options(OpenAiCompletionsOptions::default()),
        )
    } else {
        let adapter: Box<dyn Provider> = match route {
            "chat" => Box::new(chat()),
            "responses" => Box::new(OpenAiResponsesProvider::for_route(
                Some(base_url),
                provider.into(),
                Default::default(),
                vec![model],
                client.clone(),
            )),
            "anthropic" => Box::new(AnthropicProvider::for_route(
                provider.into(),
                vec![model],
                Some(base_url),
                Default::default(),
                client.clone(),
                false,
            )),
            _ => unreachable!(),
        };
        models
            .register_route(
                adapter,
                auth,
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
        models.stream_simple(
            record,
            request,
            SimpleOptions {
                max_tokens: maximum,
                ..Default::default()
            },
        )
    };
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        let kind = match event {
            Ok(event) => serde_json::to_value(event).unwrap()["type"].clone(),
            Err(_) => json!("error"),
        };
        if feed == Some("cancel") && kind == "text_delta" {
            cancel.cancel();
        }
        events.push(kind);
    }
    let result = call
        .result_after_cleanup()
        .await
        .unwrap_or_else(|error| error.message().clone());
    let usage = &result.usage;
    let row = json!({"id":id,"estimate":occupied,"cap":cap,"events":events,"stop":result.stop_reason.as_str(),
        "payload":*payload.lock().unwrap(),"response":*response.lock().unwrap(),"text":message_text(&result),
        "usage":{"input":usage.input_tokens,"output":usage.output_tokens,"cacheRead":usage.cache_read_tokens,
            "cacheWrite":usage.cache_write_tokens,"cacheWrite1h":usage.cache_write_1h_tokens,"reasoning":usage.reasoning_tokens,
            "totalTokens":usage.total_tokens,"computed":calculate_context_tokens(usage),"reported":usage.is_reported()}});
    (result, row)
}

pub(super) async fn observe_fixture(fixture: &Value, peer: &str) -> Value {
    let client = Arc::new(HttpClient::new());
    let mut rows = Vec::new();
    for test in array(&fixture["wire"]) {
        let id = text(&test["id"]);
        let history_id = text(&test["history"]);
        let feed = test["feed"].as_str();
        let (mut result, row) =
            send(test, id, context(history_id, fixture), feed, &client, peer).await;
        rows.push(row);
        if feed.is_some() {
            let mut next = context(history_id, fixture);
            result.timestamp_ms = 450;
            next.messages.push(Message::Assistant(result));
            next.messages.push(message("tail", fixture));
            rows.push(
                send(test, &format!("{id}-next"), next, None, &client, peer)
                    .await
                    .1,
            );
        }
    }
    json!({"utility":utilities(fixture),"rows":rows})
}

#[tokio::test]
#[ignore = "requires the published Pi estimator and a loopback peer"]
async fn observe_pi_1_6_1_context_estimate() {
    let path = std::env::var_os("OPI_CONTEXT_ESTIMATE_FIXTURE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let peer = std::env::var("OPI_CONTEXT_ESTIMATE_PEER").unwrap();
    let origin = url::Url::parse(&peer).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.origin().ascii_serialization(), peer);
    println!(
        "CONTEXT_ESTIMATE {}",
        observe_fixture(&fixture, &peer).await
    );
}
