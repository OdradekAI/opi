//! Session continuation at the Anthropic Messages HTTP and Models boundaries.

use super::*;
use opi_ai::message::{OutputContent, ToolResultMessage};
use opi_ai::providers::anthropic::AnthropicProvider;
use opi_ai::types::transcript::SystemMessage;
use wiremock::matchers::path;

use super::anthropic_auth::{is_output_format_conflict, output_fields};

const THREAD_CASES: &str = include_str!("../../data/pi-1.6.1-anthropic-threads.json");
const BETA: &str = "message-threads-2026-08-12";
const MODEL: &str = "claude-haiku-4-5";
const KEY: &str = "fixture-thread-api-key";
const OAUTH: &str = "sk-ant-oat-fixture-thread";

#[tokio::test]
async fn anthropic_message_threads() {
    let _cache = super::super::fixtures::ANTHROPIC_THREAD_CACHE.lock().await;
    let fixture: Value = serde_json::from_str(THREAD_CASES).unwrap();
    let snapshot = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT").map(PathBuf::from);
    let mut rows = Vec::new();
    for (name, spec) in fixture.as_object().unwrap() {
        let peer = loopback_peer().await;
        mount_threads(&peer, spec).await;
        let calls = observe_threads(name, &peer, spec).await;
        let requests = capture_threads(&peer).await;
        if snapshot.is_some() {
            peer.reset().await;
            mount_threads(&peer, spec).await;
        }
        rows.push((
            name.clone(),
            peer,
            json!({"calls": calls, "requests": requests}),
        ));
    }
    let upstream = if let Some(snapshot) = snapshot {
        let inputs: Vec<_> = rows
            .iter()
            .map(|(name, peer, _)| (name, peer.uri()))
            .collect();
        Some(
            upstream_observer(
                snapshot,
                "observe_anthropic_threads.mjs",
                [json!(inputs).to_string()],
            )
            .await,
        )
    } else {
        None
    };
    let mut regressions = Vec::new();
    for (name, peer, rust) in &rows {
        let pi = if let Some(upstream) = &upstream {
            Some(json!({"calls": upstream[name], "requests": capture_threads(peer).await}))
        } else {
            None
        };
        println!(
            "PROVIDER_WIRE {}",
            json!({"provider": "anthropic-threads", "case": name, "rust": rust, "pi": pi})
        );
        check_threads(name, &fixture[name], rust, &mut regressions);
    }
    // MockServer's synchronous destructor verifies expectations by polling a
    // Tokio lock. Drop the finished peers outside the async task's budget.
    tokio::task::spawn_blocking(move || drop(rows))
        .await
        .unwrap();
    assert!(regressions.is_empty(), "{}", regressions.join("\n"));
}

fn check_threads(name: &str, spec: &Value, rust: &Value, failures: &mut Vec<String>) {
    let requests = rust["requests"].as_array().unwrap();
    for (i, call) in spec["calls"].as_array().unwrap().iter().enumerate() {
        let turn = i + 1;
        let result = &rust["calls"][i];
        let requests: Vec<_> = requests.iter().filter(|row| row["turn"] == turn).collect();
        let mut check = |expected: Value, actual: Value, field| {
            if expected != actual {
                failures.push(format!(
                    "{name}/{turn} {field}: expected {expected}, observed {actual}"
                ));
            }
        };
        let threads: Vec<_> = requests
            .iter()
            .map(|row| match row["body"]["thread"]["type"].as_str() {
                Some("continue") => json!(format!(
                    "continue:{}",
                    row["body"]["thread"]["previous_message_id"]
                        .as_str()
                        .unwrap()
                )),
                Some(kind) => json!(kind),
                None => Value::Null,
            })
            .collect();
        let lengths: Vec<_> = requests
            .iter()
            .map(|row| row["body"]["messages"].as_array().unwrap().len())
            .collect();
        check(call["want"].clone(), json!(threads), "thread");
        check(call["messages"].clone(), json!(lengths), "messages");
        check(
            json!(call["stop"].as_str().unwrap_or("stop")),
            result["stop"].clone(),
            "stop",
        );
        check(
            call["diagnostic"].clone(),
            result["diagnostic"][0][1].clone(),
            "diagnostic",
        );
        check(
            json!(call["payloads"].as_u64().unwrap_or(1)),
            json!(
                result["hooks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|row| row[0] == "payload")
                    .count()
            ),
            "payload callback count",
        );
        check(
            json!(false),
            result["private_error"].clone(),
            "diagnostic redaction",
        );
        if call.get("outputParams").is_some() {
            check(
                json!(call["formatConflict"] == true),
                result["format_conflict"].clone(),
                "output format conflict",
            );
        }
        for row in requests {
            let body = &row["body"];
            if let Some(expected) = call.get("wireOutput") {
                check(
                    expected.clone(),
                    output_fields(body),
                    "output format fields",
                );
            }
            check(json!("POST"), row["method"].clone(), "method");
            check(json!("/v1/messages"), row["path"].clone(), "path");
            check(json!("beta=true"), row["query"].clone(), "query");
            check(
                json!(if spec["oauth"] == true {
                    "oauth"
                } else {
                    "key"
                }),
                row["auth"].clone(),
                "auth",
            );
            check(
                json!(false),
                json!(body.get("betas").is_some()),
                "body betas",
            );
            let continued = body["thread"]["type"] == "continue";
            check(
                json!(!continued),
                json!(body.get("system").is_some()),
                "system presence",
            );
            check(
                json!(!continued),
                json!(body.get("tools").is_some()),
                "tools presence",
            );
            let beta = spec["supports"] != false
                && (spec.get("supports").is_none() || spec["host"] == "api.anthropic.com")
                && call["cache"] != "none"
                && call
                    .get("session")
                    .is_none_or(|session| !session.is_null() && session != "")
                && call.get("headers").is_none();
            check(
                json!(beta),
                json!(has_thread_beta(row["beta"].as_str())),
                "thread beta",
            );
        }
    }
}

fn has_thread_beta(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.split(',').map(str::trim).any(|value| value == BETA))
}

fn user(text: &str) -> Message {
    Message::User(UserMessage {
        content: vec![InputContent::Text { text: text.into() }],
        timestamp_ms: 1,
    })
}

fn tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "Read a value".into(),
        input_schema: json!({"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]}),
        constrained_sampling: None,
    }
}

async fn observe_threads(name: &str, peer: &MockServer, spec: &Value) -> Vec<Value> {
    let mut builder = HttpClientBuilder::new().redirects(opi_ai::http::RedirectPolicy::None);
    let base_url = if let Some(host) = spec["host"].as_str() {
        builder = builder.proxy(ProxyConfig {
            url: Some(peer.uri()),
            no_proxy: None,
        });
        fixture_host(&peer.uri(), host)
    } else {
        peer.uri()
    };
    let managed_effort = spec["managedEffort"] == true;
    let native_tools = spec["nativeTools"] == true;
    let compat = AnthropicMessagesCompat {
        supports_message_threads: spec.get("supports").map_or(Some(true), Value::as_bool),
        supports_mid_convo_effort: managed_effort,
        force_adaptive_thinking: managed_effort,
        supports_mid_convo_system_messages: native_tools,
        supports_mid_convo_tool_changes: native_tools,
        supports_strict_tools: spec["calls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|call| call["strict"] == true),
        ..Default::default()
    };
    let model = ModelInfo::new(
        MODEL,
        "Fixture Claude",
        WireApi::AnthropicMessages,
        ModelCapabilities::new(200_000, 8192)
            .with_streaming(true)
            .with_thinking(managed_effort)
            .with_cache_control(true),
    )
    .with_base_url(base_url.clone())
    .with_compat(WireCompat::AnthropicMessages(compat))
    .unwrap();
    let route = AnthropicProvider::for_route(
        "anthropic".into(),
        vec![model.clone()],
        Some(base_url),
        Default::default(),
        Arc::new(builder.build().unwrap()),
        false,
    );
    let record = ChatModelRecord::new("anthropic", model.clone());
    let secret = if spec["oauth"] == true { OAUTH } else { KEY };
    let auth = Arc::new(StaticAuthResolver::new(AuthScheme::ApiKey, secret.into()));
    let mut models = Models::new();
    let native = if spec["registered"] == true {
        let api = AnthropicMessagesChatApi::new(Arc::new(route), model).unwrap();
        let handle = models
            .register_chat_api(Arc::new(api), auth, AuthProvenanceSource::Static)
            .unwrap();
        Some(handle.options(AnthropicMessagesOptions::default()))
    } else {
        models
            .register_route(
                Box::new(route),
                auth,
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
        None
    };
    let mut histories = std::collections::HashMap::<String, Vec<Message>>::new();
    let mut calls = Vec::new();
    for (i, step) in spec["calls"].as_array().unwrap().iter().enumerate() {
        let mut request = base_request(&format!("anthropic:{MODEL}"));
        request.max_tokens = Some(step["maxTokens"].as_u64().unwrap_or(128));
        request.timeout = Some(Duration::from_secs(5));
        request
            .extra_headers
            .push(("x-fixture-turn".into(), (i + 1).to_string()));
        request.cache_retention = if step["cache"] == "none" {
            CacheRetention::Disabled
        } else {
            CacheRetention::Short
        };
        request.projection.disable_continuation = step["warm"] == true;
        if let Some(effort) = step["effort"].as_str() {
            request.thinking.enabled = true;
            request.thinking.level = if effort == "low" {
                opi_ai::ThinkingLevel::Low
            } else {
                opi_ai::ThinkingLevel::High
            };
        }
        let session = match step.get("session") {
            Some(Value::Null) => None,
            Some(value) if value == "" => Some(String::new()),
            Some(value) => Some(format!("threads-{name}-{}", value.as_str().unwrap())),
            None => Some(format!("threads-{name}")),
        };
        match step["cleanup"].as_str() {
            Some("session") => {
                models
                    .cleanup_session_resources(session.as_deref())
                    .await
                    .unwrap();
            }
            Some("all") => {
                models.cleanup_session_resources(None).await.unwrap();
            }
            Some("empty") => assert_eq!(
                models
                    .cleanup_session_resources(Some(""))
                    .await
                    .unwrap_err(),
                opi_ai::codex_resources::CleanupError::EmptySessionId,
            ),
            _ => {}
        }
        let history = histories
            .entry(session.clone().unwrap_or_default())
            .or_default();
        request.session_id = session;
        if step["editFirst"] == true {
            history[0] = user("replacement");
        }
        if step["addTool"] == true {
            history.push(Message::System(SystemMessage {
                content: "Mid-conversation update".into(),
                tools_added: vec![tool("other")],
                timestamp_ms: 2,
                ..Default::default()
            }));
        }
        if let Some(text) = step["user"].as_str() {
            history.push(user(text));
        }
        if step["toolResult"] == true {
            history.push(Message::ToolResult(ToolResultMessage {
                tool_call_id: "toolu_fixture".into(),
                tool_name: "read".into(),
                content: vec![OutputContent::Text {
                    text: "fixture result".into(),
                }],
                details: None,
                is_error: false,
                not_executed: None,
                truncated: false,
                timestamp_ms: 1,
            }));
        }
        let mut tool = tool(if step["changeTool"] == true {
            "other"
        } else {
            "read"
        });
        if step["strict"] == true {
            tool.constrained_sampling = Some(ConstrainedSampling::JsonSchema {
                strict: StrictPreference::Prefer,
            });
        }
        request.context = normalize_context(Context {
            system_prompt: Some(step["system"].as_str().unwrap_or("Fixture system").into()),
            messages: if step["warm"] == true {
                history[..1].to_vec()
            } else {
                history.clone()
            },
            tools: vec![tool],
        })
        .unwrap();

        let hooks = Arc::new(Mutex::new(Vec::new()));
        let (payload, response) = (hooks.clone(), hooks.clone());
        let signal = request.cancel.clone();
        let cancel_on_response = signal.clone();
        let abort = step["abort"] == true;
        let abort_status = step["abortOnStatus"].as_u64();
        let shorten_payload = step["shortenPayload"] == true;
        let replace_system = step["replaceSystem"] == true;
        let output_params = step["outputParams"].as_object().cloned();
        request.callbacks = RequestCallbacks::new()
            .with_on_payload(Arc::new(move |body| {
                payload.lock().unwrap().push(json!([
                    "payload",
                    body["messages"].as_array().unwrap().len(),
                    body["betas"],
                    body.get("thread").is_some()
                ]));
                if shorten_payload || replace_system || output_params.is_some() {
                    let mut replacement = body.clone();
                    if shorten_payload {
                        replacement["messages"][0]["content"] = json!("first");
                    }
                    if replace_system {
                        replacement["system"][0]["text"] = json!("payload system update");
                    }
                    if let Some(fields) = &output_params {
                        replacement.as_object_mut().unwrap().extend(fields.clone());
                    }
                    Ok(Some(replacement))
                } else {
                    Ok(None)
                }
            }))
            .with_on_response(Arc::new(move |status, _| {
                response.lock().unwrap().push(json!(["response", status]));
                if abort_status == Some(u64::from(status)) {
                    cancel_on_response.cancel();
                }
                Ok(())
            }))
            .with_on_raw(Arc::new(move |row| {
                if abort && row["type"] == "content_block_stop" {
                    signal.cancel();
                }
                Ok(())
            }));
        if let Some(headers) = step["headers"].as_object() {
            request.callbacks = request.callbacks.with_chat_headers(
                headers
                    .iter()
                    .map(|(name, value)| (name.to_owned(), value.as_str().map(str::to_owned)))
                    .collect(),
            );
        }
        let retries = step["retries"].as_u64().unwrap_or(0) as u32;
        let result = if retries > 0 {
            let prepared = models
                .prepare_call_with_policy(
                    &request.model.clone(),
                    request,
                    AcquisitionPolicy::with_max_retries(retries),
                )
                .await
                .unwrap();
            loop {
                let result = ChatStream::new(prepared.start_attempt().unwrap())
                    .result()
                    .await;
                if let Some(retry) = prepared.retry_admission().filter(|_| result.is_err()) {
                    tokio::time::sleep(Duration::from_millis(retry.delay_ms)).await;
                } else {
                    break result;
                }
            }
        } else {
            let call = match &native {
                Some(native) => models.stream(record.clone(), request, native.clone()),
                None => models.stream_simple(record.clone(), request, Default::default()),
            };
            call.result_after_cleanup().await
        };
        let (message, error) = match result {
            Ok(message) => (message, String::new()),
            Err(failure) => (failure.message().clone(), failure.cause().to_string()),
        };
        let diagnostic: Vec<_> = message
            .diagnostics
            .iter()
            .map(|entry| json!([entry.kind, entry.reason]))
            .collect();
        let private_error = error.contains("fixture-private")
            || message.diagnostics.iter().any(|entry| {
                entry
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("fixture-private"))
            });
        let mut observation = json!({
            "hooks": *hooks.lock().unwrap(), "stop": message.stop_reason,
            "text": message_text(&message), "id": message.response_id,
            "diagnostic": diagnostic, "private_error": private_error,
        });
        if step.get("outputParams").is_some() {
            observation["format_conflict"] = json!(is_output_format_conflict(&error));
        }
        calls.push(observation);
        if step["save"] != false {
            history.push(Message::Assistant(message));
        }
    }
    calls
}

async fn mount_threads(peer: &MockServer, spec: &Value) {
    let calls = spec["calls"].as_array().unwrap().clone();
    let attempts = Mutex::new(vec![0; calls.len()]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |request: &wiremock::Request| {
            let turn = request.headers["x-fixture-turn"]
                .to_str()
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let attempt = {
                let mut attempts = attempts.lock().unwrap();
                attempts[turn - 1] += 1;
                attempts[turn - 1]
            };
            let step = &calls[turn - 1];
            let reply = &step["replies"][attempt - 1];
            let body: Value = request.body_json().unwrap();
            if step["rejectMissingBeta"] == true
                && body.get("thread").is_some()
                && !has_thread_beta(
                    request
                        .headers
                        .get("anthropic-beta")
                        .and_then(|beta| beta.to_str().ok()),
                )
            {
                return thread_error(
                    400,
                    "thread: Extra inputs are not permitted fixture-private",
                    None,
                );
            }
            if let Some(status) = reply["status"].as_u64() {
                return thread_error(
                    status as u16,
                    reply["message"].as_str().unwrap(),
                    reply["code"].as_str(),
                );
            }
            let model = reply["model"]
                .as_str()
                .unwrap_or_else(|| body["model"].as_str().unwrap());
            thread_reply(turn, attempt, model, reply)
        })
        .mount(peer)
        .await;
}

fn thread_error(status: u16, message: &str, code: Option<&str>) -> ResponseTemplate {
    let mut error = json!({"type": if status == 404 { "not_found_error" } else { "invalid_request_error" }, "message": message});
    if let Some(code) = code {
        error["details"] = json!({"error_code": code});
    }
    ResponseTemplate::new(status)
        .insert_header("retry-after-ms", "0")
        .set_body_json(json!({"type": "error", "error": error}))
}

fn thread_reply(turn: usize, attempt: usize, model: &str, reply: &Value) -> ResponseTemplate {
    let mut events = vec![
        json!({"type": "message_start", "message": {"id": format!("msg_{turn}_{attempt}"), "model": model, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": format!("answer {turn}")}}),
        json!({"type": "content_block_stop", "index": 0}),
    ];
    let stop_reason = if let Some(name) = reply["tool"].as_str() {
        events.extend([
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_fixture", "name": name, "input": {}}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"value\":\"x\"}"}}),
            json!({"type": "content_block_stop", "index": 1}),
        ]);
        "tool_use"
    } else if reply["end"] == "refusal" {
        "refusal"
    } else {
        "end_turn"
    };
    match reply["end"].as_str() {
        Some("cut") => {}
        Some("error_event") => events.push(json!({"type": "error", "error": {"type": "overloaded_error", "message": "fixture overload"}})),
        _ => events.extend([
            json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": 1}}),
            json!({"type": "message_stop"}),
        ]),
    }
    let body = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

async fn capture_threads(peer: &MockServer) -> Vec<Value> {
    peer.received_requests().await.unwrap().iter().map(|request| {
        let authorization = wire_header(&request.headers, "authorization");
        let api_key = wire_header(&request.headers, "x-api-key");
        let auth = if authorization.is_none() && api_key.as_ref().and_then(Value::as_str) == Some(KEY) {
            "key"
        } else if api_key.is_none() && authorization == Some(json!(format!("Bearer {OAUTH}"))) {
            "oauth"
        } else {
            "unexpected"
        };
        json!({
            "method": request.method.as_str(), "path": request.url.path(), "query": request.url.query(),
            "turn": request.headers["x-fixture-turn"].to_str().unwrap().parse::<usize>().unwrap(),
            "beta": wire_header(&request.headers, "anthropic-beta"),
            "auth": auth, "body": request.body_json::<Value>().unwrap(),
        })
    }).collect()
}
