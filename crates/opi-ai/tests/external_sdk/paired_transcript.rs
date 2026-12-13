//! Public SDK driver for the frozen Pi transcript fixtures.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_ai::auth::{AuthResolver, AuthScheme, ResolvedAuth};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::catalog::CatalogModel;
use opi_ai::http::HttpClient;
use opi_ai::message::{self, Message, ToolDef};
use opi_ai::provider::{CacheRetention, ProviderError, Request};
use opi_ai::providers::{
    anthropic::AnthropicProvider, gemini::google_provider, openai::OpenAiChatProvider,
    openai_responses::OpenAiResponsesProvider,
};
use opi_ai::replay::{ReplayProjection, ReplayRoute, project_replay};
use opi_ai::transcript::{self as tr, Context, SystemMessage, TranscriptProjection};
use opi_ai::{
    AuthProvenanceSource, BoxAuthFuture, ChatModelRecord, Models, Provider, SimpleOptions, WireApi,
};
use serde_json::{Value, json};

use super::fixtures::{base_request, message_text};

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|value| value.as_str().unwrap())
}

fn declarations(keys: &Value, tools: &Value) -> Vec<ToolDef> {
    strings(keys)
        .map(|key| {
            let row = &tools[key];
            serde_json::from_value(json!({
                "name": row["name"], "description": row["description"], "input_schema": row["parameters"],
            })).unwrap()
        })
        .collect()
}

fn declaration(tool: &ToolDef) -> Value {
    json!({"name": tool.name, "description": tool.description, "parameters": tool.input_schema})
}

fn input_content(content: &Value) -> Vec<Value> {
    if let Some(text) = content.as_str() {
        return vec![json!({"type":"text", "text":text})];
    }
    content.as_array().unwrap().iter().map(|block| {
        if block["type"] == "image" {
            json!({"type":"image", "media_type":block["mimeType"], "source":{"type":"base64", "data":block["data"]}})
        } else {
            block.clone()
        }
    }).collect()
}

pub(super) fn history(source: &Value, tools: &Value) -> Context {
    let messages = source["messages"].as_array().unwrap().iter().enumerate().map(|(index, msg)| {
        let timestamp = index + 1;
        let value = match msg["role"].as_str().unwrap() {
            "system" => json!({"role":"system", "timestamp_ms":timestamp, "content":msg["content"],
                "sections":msg.get("sections").cloned().unwrap_or(json!({})),
                "tools_added":declarations(&msg["add"], tools),
                "tools_removed":strings(&msg["remove"]).map(|name| json!({"name":name})).collect::<Vec<_>>()
            }),
            "user" => json!({"role":"user", "timestamp_ms":timestamp, "content":input_content(&msg["content"])}),
            "toolResult" => json!({"role":"tool_result", "timestamp_ms":timestamp, "tool_call_id":msg["toolCallId"],
                "tool_name":msg["toolName"], "content":input_content(&msg["content"]), "is_error":msg["isError"].as_bool().unwrap_or(false)}),
            "assistant" => {
                let content: Vec<_> = msg["content"].as_array().unwrap().iter().map(|block| match block["type"].as_str().unwrap() {
                    "text" => json!({"type":"text", "text":block["text"], "signature":block["textSignature"]}),
                    "thinking" if block["redacted"] == true => json!({"type":"redacted_thinking", "data":block["thinkingSignature"]}),
                    "thinking" => json!({"type":"thinking", "thinking":block["thinking"], "signature":block["thinkingSignature"]}),
                    "toolCall" => json!({"type":"tool_call", "tool_call":{
                        "id":block["id"], "name":block["name"], "arguments":block["arguments"].to_string(),
                        "signature":block["thoughtSignature"], "namespace":block["namespace"],
                    }}),
                    other => panic!("unexpected fixture block {other}"),
                }).collect();
                let api = match msg["api"].as_str().unwrap() {
                    "openai-completions" | "openai-responses" => "OpenAi",
                    "anthropic-messages" => "Anthropic",
                    "google-generative-ai" => "Google",
                    "mistral-conversations" => "Mistral",
                    other => panic!("unexpected fixture API {other}"),
                };
                json!({"role":"assistant", "timestamp_ms":timestamp, "content":content, "api":api, "wire":msg["api"],
                    "provider":msg["provider"], "model":msg["model"], "usage":opi_ai::stream::Usage::default(),
                    "stop_reason":if msg["stopReason"] == "toolUse" { json!("tool_use") } else { msg["stopReason"].clone() }})
            }
            other => panic!("unexpected fixture role {other}"),
        };
        serde_json::from_value(value).unwrap()
    }).collect();
    Context {
        system_prompt: source["systemPrompt"].as_str().map(str::to_owned),
        tools: declarations(&source["tools"], tools),
        messages,
    }
}

fn system(msg: &SystemMessage) -> Value {
    let mut row = json!({"role":"system", "content":msg.content, "timestamp":msg.timestamp_ms});
    if !msg.sections.is_empty() {
        row["sections"] = msg
            .sections
            .iter()
            .map(|section| (section.name.clone(), json!(section.value)))
            .collect();
    }
    if !msg.tools_added.is_empty() {
        row["toolsAdded"] = msg.tools_added.iter().map(declaration).collect();
    }
    if !msg.tools_removed.is_empty() {
        row["toolsRemoved"] = json!(msg.tools_removed);
    }
    row
}

pub(super) fn observed_blocks(value: &Value) -> Vec<Value> {
    value.as_array().unwrap().iter().map(|block| {
        let (mut value, field, signature) = match block["type"].as_str().unwrap() {
            "image" => return json!({"type":"image", "data":block["source"]["data"], "mimeType":block["media_type"]}),
            "tool_call" => {
                let call = &block["tool_call"];
                let mut row = json!({"type":"toolCall", "id":call["id"], "name":call["name"],
                    "arguments":serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap()});
                if let Some(name) = call["namespace"].as_str() {
                    row["namespace"] = json!(name);
                }
                (row, "thoughtSignature", &call["signature"])
            }
            "thinking" => (json!({"type":"thinking", "thinking":block["thinking"]}), "thinkingSignature", &block["signature"]),
            "redacted_thinking" => return json!({"type":"thinking", "thinking":"", "redacted":true, "thinkingSignature":block["data"]}),
            "text" => (json!({"type":"text", "text":block["text"]}), "textSignature", &block["signature"]),
            other => panic!("unexpected projected block {other}"),
        };
        if !signature.is_null() {
            value[field] = signature.clone();
        }
        value
    }).collect()
}

fn projected(messages: &[Message]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            if let Message::System(msg) = message {
                return system(msg);
            }
            let raw = serde_json::to_value(message).unwrap();
            let mut content = json!(observed_blocks(&raw["content"]));
            let mut role = raw["role"].clone();
            let mut timestamp = raw["timestamp_ms"].clone();
            if matches!(message, Message::User(_))
                && content.as_array().is_some_and(|items| items.len() == 1)
                && content[0]["type"] == "text"
            {
                content = content[0]["text"].clone();
            }
            if let Message::ToolResult(result) = message {
                role = json!("toolResult");
                if result.timestamp_ms == 0 {
                    timestamp = json!("synthetic");
                }
            }
            let mut row = json!({"role":role, "content":content, "timestamp":timestamp});
            if let Message::ToolResult(result) = message {
                row["toolCallId"] = json!(result.tool_call_id);
                row["toolName"] = json!(result.tool_name);
                row["isError"] = json!(result.is_error);
            }
            row
        })
        .collect()
}

fn recall(fixture: &Value) -> Value {
    let tools = &fixture["tools"];
    let context = history(&fixture["histories"]["chronology"], tools);
    let initial =
        tr::create_initial_system_message(context.system_prompt.as_deref(), &context.tools)
            .unwrap();
    let canonical = tr::normalize_context(context.clone()).unwrap();
    let messages = canonical.messages();
    let current = tr::get_current_system_message(messages).unwrap();
    let no_head = tr::normalize_context(history(&fixture["histories"]["noHead"], tools)).unwrap();
    let decls = |tools: Vec<ToolDef>| tools.iter().map(declaration).collect::<Vec<_>>();
    let delta = tr::get_tool_state_changes(
        &context.tools,
        &declarations(&json!(["lookup2", "late"]), tools),
    );
    let mut reordered = context.tools[0].clone();
    reordered.input_schema = serde_json::from_str(r#"{"properties":{},"type":"object"}"#).unwrap();
    let Message::Assistant(assistant) =
        &history(&fixture["histories"]["gemini"], tools).messages[1]
    else {
        unreachable!()
    };
    let split = |support| {
        let value = tr::resolve_transcript_tool_placement(messages, support);
        json!({"requestTools":decls(value.request_tools), "foldedSystemMessages":value.folded_system_messages})
    };
    let repeated = [messages[0].clone(), messages[0].clone()];
    let error_images = history(&fixture["histories"]["errorImages"], tools);
    let Message::ToolResult(error_result) = &error_images.messages[2] else {
        unreachable!()
    };
    let split_error = opi_ai::replay::split_error_tool_result_images(error_result).unwrap();
    let mut success_result = error_result.clone();
    success_result.is_error = false;
    use tr::TranscriptToolSupport::{Additions, Changes, None as NoSupport};
    json!({
        "initial":system(&initial), "getInitial":system(tr::get_initial_system_message(messages).unwrap()),
        "empty":tr::create_initial_system_message(Some(""), &[]),
        "normalized":projected(messages), "withoutHead":projected(&tr::without_initial_system_message(messages)),
        "currentTools":decls(tr::get_current_tools(messages)), "declaredTools":decls(tr::get_declared_tools(messages)),
        "current":system(&current), "prompt":tr::get_current_system_prompt(messages),
        "noHeadCurrent":system(&tr::get_current_system_message(no_head.messages()).unwrap()),
        "noHeadCollapsed":projected(tr::resolve_transcript(&no_head, false, TranscriptProjection::NativeOrCollapse).unwrap().context.messages()),
        "collapsed":projected(tr::collapse_system_messages(&canonical).messages()),
        "resolveNative":projected(tr::resolve_transcript(&canonical, true, TranscriptProjection::NativeOrCollapse).unwrap().context.messages()),
        "resolveCollapse":projected(tr::resolve_transcript(&canonical, false, TranscriptProjection::NativeOrCollapse).unwrap().context.messages()),
        "declaration":declaration(&tr::to_tool_declaration(&context.tools[0])),
        "equal":tr::declarations_equal(&context.tools[0], &tr::to_tool_declaration(&context.tools[0])),
        "different":tr::declarations_equal(&context.tools[0], &delta.tools_added[0]),
        "reorderedSchema":tr::declarations_equal(&context.tools[0], &reordered),
        "delta":{"toolsAdded":decls(delta.tools_added), "toolsRemoved":delta.tools_removed},
        "nonAdditive":tr::has_non_additive_tool_changes(messages),
        "redefined":tr::has_tool_redefinitions(messages),
        "repeated":{"nonAdditive":tr::has_non_additive_tool_changes(&repeated), "redefined":tr::has_tool_redefinitions(&repeated)},
        "splits":{"none":split(NoSupport), "additions":split(Additions), "changes":split(Changes)},
        "errorImages":{"content":split_error.content.iter().map(|text| json!({"type":"text","text":text})).collect::<Vec<_>>(),
            "caption":split_error.caption,
            "images":split_error.images.iter().map(|(source, media_type)| json!({
                "type":"image","data":serde_json::to_value(source).unwrap()["data"],"mimeType":media_type.as_str()
            })).collect::<Vec<_>>()},
        "noSplit":opi_ai::replay::split_error_tool_result_images(&success_result).map(|value| value.caption),
        "text":{
            "input":message::content_text(&serde_json::from_value::<Vec<message::InputContent>>(json!(input_content(&json!([
                {"type":"text","text":"one"},{"type":"image","data":"YQ==","mimeType":"image/png"},{"type":"text","text":"two"}
            ])))).unwrap()),
            "assistant":message::assistant_content_text(&assistant.content),
            "head":tr::system_message_text(&current),
            "update":tr::render_system_message_update(match &messages[4] {Message::System(msg) => msg, _ => unreachable!()}),
        },
    })
}

struct Auth {
    scheme: AuthScheme,
    stages: Arc<Mutex<Vec<String>>>,
}

impl AuthResolver for Auth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            self.stages.lock().unwrap().push("auth".into());
            Ok(ResolvedAuth {
                scheme: self.scheme.clone(),
                secret: "synthetic-transcript".into(),
                env: Default::default(),
                base_url: None,
                account_id: None,
                provenance: Default::default(),
            })
        })
    }
}

pub(super) struct TranscriptCase {
    pub models: Models,
    pub record: ChatModelRecord,
    pub request: Request,
    pub stages: Arc<Mutex<Vec<String>>>,
}

pub(super) fn transcript_case(
    case: &Value,
    fixture: &Value,
    client: &Arc<HttpClient>,
    peer: &str,
) -> TranscriptCase {
    let case_id = case["id"].as_str().unwrap();
    let route = case["route"].as_str().unwrap();
    let (provider, wire, default) = match route {
        "chat" => ("openai", WireApi::OpenAiCompletions, "gpt-4o-mini"),
        "responses" => ("openai", WireApi::OpenAiResponses, "gpt-4o-mini"),
        "anthropic" => ("anthropic", WireApi::AnthropicMessages, "claude-sonnet-4-5"),
        "gemini" => (
            "google",
            WireApi::GoogleGenerativeAi,
            "gemini-3-pro-preview",
        ),
        other => panic!("unexpected route {other}"),
    };
    let model = case["model"].as_str().unwrap_or(default);
    let mode = case["mode"].as_str().unwrap_or("");
    let strict = case["strict"].as_str().unwrap_or("");
    let supports_images = case["textOnly"] != true;
    let base_url = format!(
        "{peer}/{case_id}{}",
        if route == "anthropic" { "" } else { "/v1" }
    );
    let compat = match route {
        "chat" => {
            json!({"supportsStore":false, "maxTokensField":"max_tokens", "supportsMidConvoSystemMessages":!mode.is_empty(), "supportsMidConvoToolAdditions":mode=="additions"})
        }
        "responses" => {
            json!({"supportsMidConvoSystemMessages":!mode.is_empty(), "supportsAdditionalTools":mode=="changes", "supportsToolSearch":mode=="search"})
        }
        "anthropic" => {
            json!({"supportsMidConvoSystemMessages":!mode.is_empty(), "supportsMidConvoToolChanges":mode=="changes", "supportsMessageThreads":false})
        }
        _ => json!({}),
    };
    let info = CatalogModel::parse(provider, &json!({"type":"chat", "id":model, "name":model, "api":wire,
        "provider":provider, "baseUrl":base_url, "compat":compat, "input":if supports_images {json!(["text","image"])} else {json!(["text"])},
        "reasoning":false, "maxTokens":4096, "contextWindow":128000,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
    })).unwrap().to_chat_model_info().unwrap();
    let catalog = vec![info.clone()];
    let adapter: Box<dyn Provider> = match route {
        "chat" => Box::new(OpenAiChatProvider::for_route(
            Some(base_url),
            provider.into(),
            Default::default(),
            catalog,
            client.clone(),
        )),
        "responses" => Box::new(OpenAiResponsesProvider::for_route(
            Some(base_url),
            provider.into(),
            Default::default(),
            catalog,
            client.clone(),
        )),
        "anthropic" => Box::new(AnthropicProvider::for_route(
            provider.into(),
            catalog,
            Some(base_url),
            Default::default(),
            client.clone(),
            false,
        )),
        "gemini" => Box::new(google_provider(Some(base_url), client.clone()).with_models(catalog)),
        _ => unreachable!(),
    };
    let stages = Arc::new(Mutex::new(Vec::new()));
    let mut models = Models::new();
    models
        .register_route(
            adapter,
            Arc::new(Auth {
                scheme: if matches!(route, "anthropic" | "gemini") {
                    AuthScheme::ApiKey
                } else {
                    AuthScheme::Bearer
                },
                stages: stages.clone(),
            }),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    let canonical = tr::normalize_context(history(
        &fixture["histories"][case["history"].as_str().unwrap()],
        &fixture["tools"],
    ))
    .unwrap();
    let mut request = base_request(&format!("{provider}:{model}"));
    request.context = canonical;
    request.cache_retention = CacheRetention::Disabled;
    request.projection.temporal = if matches!(strict, "temporal" | "both") {
        TranscriptProjection::Strict
    } else {
        TranscriptProjection::NativeOrCollapse
    };
    request.projection.replay = if matches!(strict, "replay" | "both") {
        ReplayProjection::Strict
    } else {
        ReplayProjection::NativeOrCollapse
    };
    let payload = stages.clone();
    let response = stages.clone();
    request.callbacks = RequestCallbacks::default()
        .with_on_payload(Arc::new(move |_| {
            payload.lock().unwrap().push("payload".into());
            Ok(None)
        }))
        .with_on_response(Arc::new(move |_, _| {
            response.lock().unwrap().push("response".into());
            Ok(())
        }));
    TranscriptCase {
        models,
        record: ChatModelRecord::new(provider, info),
        request,
        stages,
    }
}

async fn observe(case: &Value, fixture: &Value, client: &Arc<HttpClient>, peer: &str) -> Value {
    let TranscriptCase {
        models,
        record,
        request,
        stages,
    } = transcript_case(case, fixture, client, peer);
    let canonical = request.context.clone();
    let original = serde_json::to_value(&canonical).unwrap();
    let supports_system = case["mode"].is_string();
    let replay_route = ReplayRoute {
        wire: record.wire_api(),
        provider: record.provider_id().into(),
        model: record.model_id().into(),
        supports_images: record.info().capabilities.supports_images,
    };
    let collapsed = tr::resolve_transcript(
        &canonical,
        supports_system,
        TranscriptProjection::NativeOrCollapse,
    )
    .unwrap();
    let replay = project_replay(
        collapsed.context.messages(),
        &replay_route,
        ReplayProjection::NativeOrCollapse,
    )
    .map(|view| json!({"messages":projected(&view.messages), "facts":view.facts}))
    .unwrap_or_else(|error| json!({"error":error.to_string()}));
    let strict_temporal =
        tr::resolve_transcript(&canonical, supports_system, TranscriptProjection::Strict)
            .err()
            .map(|error| error.to_string());
    let strict_replay = project_replay(
        collapsed.context.messages(),
        &replay_route,
        ReplayProjection::Strict,
    )
    .err()
    .map(|error| error.to_string());
    let mut call = models.stream_simple(record, request, SimpleOptions::default());
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        events.push(match event {
            Ok(event) => serde_json::to_value(event).unwrap()["type"].clone(),
            Err(_) => json!("error"),
        });
    }
    let (result, error, category) = match call.result_after_cleanup().await {
        Ok(result) => (result, None, None),
        Err(failure) => (
            failure.message().clone(),
            Some(failure.cause().to_string()),
            Some(format!("{:?}", failure.cause().category())),
        ),
    };
    assert_eq!(serde_json::to_value(&canonical).unwrap(), original);
    json!({"id":case["id"], "replay":replay, "strictReplay":strict_replay, "strictTemporal":strict_temporal,
        "stages":*stages.lock().unwrap(), "events":events, "stop":result.stop_reason.as_str(), "error":error,
        "category":category, "text":message_text(&result), "sourceUnchanged":true, "projection":result.projection})
}

pub(super) async fn snapshot(fixture: &Value, peer: &str) -> Value {
    let origin = url::Url::parse(peer).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    let client = Arc::new(HttpClient::new());
    let mut rows = Vec::new();
    for case in fixture["cases"].as_array().unwrap() {
        rows.push(observe(case, fixture, &client, peer).await);
    }
    json!({"recall":recall(fixture), "rows":rows})
}

#[tokio::test]
#[ignore = "requires the pinned Pi transcript fixture and loopback peer"]
async fn observe_pi_1_6_1_transcript() {
    let path = std::env::var_os("OPI_TRANSCRIPT_FIXTURE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let peer = std::env::var("OPI_TRANSCRIPT_PEER").unwrap();
    println!("TRANSCRIPT {}", snapshot(&fixture, &peer).await);
}
