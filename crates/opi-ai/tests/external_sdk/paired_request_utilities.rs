//! SDK consumer for the published Pi request utility comparison.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use http::header::{HeaderMap, HeaderName, HeaderValue};
use opi_ai::api::openai_completions::{OpenAiCompletionsChatApi, OpenAiCompletionsOptions};
use opi_ai::auth::{AuthResolver, AuthScheme, ChatAuthOptions, ResolvedAuth, ResolvedChatAuth};
use opi_ai::catalog::CatalogModel;
use opi_ai::http::HttpClient;
use opi_ai::identity::{UuidV7Error, UuidV7Generator, short_hash};
use opi_ai::provider::{CacheRetention, ProviderError, Request, ThinkingConfig};
use opi_ai::providers::{
    anthropic::AnthropicProvider, openai::OpenAiChatProvider,
    openai_responses::OpenAiResponsesProvider,
};
use opi_ai::request_options as opt;
use opi_ai::retry::AcquisitionPolicy;
use opi_ai::stream::{CallFailure, ChatStream};
use opi_ai::{
    AssistantStreamEvent, AuthProvenanceSource, BoxAuthFuture, CallbackError, ChatModelRecord,
    ModelInfo, Models, NativeOptions, Provider, RequestCallbacks, SamplingParams, SimpleOptions,
    ThinkingLevel, WireApi, headers_to_record, merge_provider_header_sources, message,
};
use serde_json::{Value, json};

use super::fixtures::{message_text, user_request};

type HeaderOptions = Vec<(String, Option<String>)>;

fn table(rows: &Value, render: impl Fn(&Value) -> Value) -> Value {
    Value::Object(
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| (row["id"].as_str().unwrap().to_owned(), render(row)))
            .collect(),
    )
}

fn options(row: &Value) -> Option<SamplingParams> {
    row.as_object().cloned()
}

fn enum_schema(row: &Value) -> Value {
    let values: Vec<_> = row["values"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    message::string_enum(
        &values,
        row["description"].as_str(),
        row["default"].as_str(),
    )
}

fn selection(route: &str) -> (&'static str, WireApi, &'static str) {
    match route {
        "chat" => ("openai", WireApi::OpenAiCompletions, "gpt-4o-mini"),
        "responses" => ("openai", WireApi::OpenAiResponses, "gpt-4o-mini"),
        "anthropic" => ("anthropic", WireApi::AnthropicMessages, "claude-sonnet-4-5"),
        other => panic!("unknown route {other}"),
    }
}

fn model(fixture: &Value, row: &Value, route: &str, base_url: &str) -> ModelInfo {
    let (provider, wire, id) = selection(route);
    let mut data = fixture["model"].as_object().unwrap().clone();
    let mut fields = json!({"type":"chat", "id":id, "name":id, "api":wire,
        "provider":provider, "baseUrl":base_url, "input":["text"], "reasoning":false,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
    });
    let sampling = row["samplingModel"].as_str().unwrap_or("absent");
    fields.as_object_mut().unwrap().extend(
        fixture["samplingModels"][sampling]
            .as_object()
            .unwrap()
            .clone(),
    );
    if row["level"].is_string() && row["samplingModel"].is_null() {
        fields["reasoning"] = json!(true);
        fields["thinkingLevelMap"] = json!({"xhigh":"xhigh"});
    }
    if row["headers"] == true {
        fields["headers"] = json!({"X-Fixture-Key":"catalog", "X-Fixture-Drop":"catalog",
            "X-Fixture-Keep":"catalog", "X-Fixture-Auth":"catalog"});
    }
    if route == "chat" {
        fields["compat"] = json!({"supportsStore":false, "maxTokensField":"max_tokens", "supportsDeveloperRole":false});
        if row["budgetField"] == true {
            fields["compat"]["thinkingTokenBudgetField"] = json!("thinking_token_budget");
        }
    }
    if row["window"].as_u64().is_some_and(|tokens| tokens > 0) {
        fields["contextWindow"] = row["window"].clone();
    }
    if row["modelMax"].is_u64() {
        fields["maxTokens"] = row["modelMax"].clone();
    }
    data.extend(fields.as_object().unwrap().clone());
    CatalogModel::parse(provider, &Value::Object(data))
        .unwrap()
        .to_chat_model_info()
        .unwrap()
}

fn utility(fixture: &Value, peer: &str) -> Value {
    let mut generator = UuidV7Generator::new();
    let ids: Vec<_> = fixture["uuid"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let ms = row["ms"].as_u64().unwrap();
            let result: Result<String, UuidV7Error> = if row["mode"] == "ordinary" {
                generator.generate(ms)
            } else {
                generator.generate_at(ms)
            };
            match result {
                Ok(value) => json!({"value": value}),
                Err(error) => json!({"error": format!("{error:?}"), "detail":error.to_string()}),
            }
        })
        .collect();
    let default = SimpleOptions::default();
    let budgets: BTreeMap<&str, u64> = opt::DEFAULT_THINKING_BUDGETS
        .into_iter()
        .map(|(level, budget)| (level.wire_name().unwrap(), budget))
        .collect();
    json!({
        "baseDefaults": {"temperature":default.temperature,"maxTokens":default.max_tokens,
            "timeout":default.timeout,"toolChoice":default.tool_choice.map(|choice| format!("{choice:?}")),"stopSequences":default.stop_sequences},
        "constants": {"minAnswer":opt::MIN_ANSWER_TOKENS,"budgets":budgets},
        "clamps": table(&fixture["clamps"], |test| {
            let mut model = model(fixture, &Value::Null, "chat", peer);
            model.capabilities.context_window = test["window"].as_u64().unwrap();
            let text = "x".repeat(test["chars"].as_u64().unwrap() as usize);
            let request = user_request(&model.id, &text);
            json!(opt::clamp_max_tokens_to_context(&model, &request.context, test["asked"].as_u64().unwrap()))
        }),
        "budgets": table(&fixture["budgets"], |test| {
            let requested: ThinkingLevel = test["level"].as_str().unwrap().parse().unwrap();
            let overrides = test["custom"].as_object().map(|map| map.iter().map(|(level, value)| {
                (level.parse().unwrap(), value.as_u64().unwrap())
            }).collect());
            let budget = opt::thinking_budget_for_level(requested, overrides.as_ref()).unwrap();
            let (max_tokens, thinking_budget) = opt::adjust_max_tokens_for_thinking(
                test["base"].as_u64(), test["max"].as_u64().unwrap(), budget,
            );
            json!({"level":opt::clamp_reasoning(requested).wire_name(), "budget":budget,
                "answerRoom":opt::clamp_thinking_budget_to_answer_room(budget, test["ceiling"].as_u64().unwrap()),
                "adjust":{"maxTokens":max_tokens,"thinkingBudget":thinking_budget}})
        }),
        "offBudget": opt::thinking_budget_for_level(ThinkingLevel::None, None),
        "sampling": table(&fixture["sampling"], |test| {
            let model = model(fixture, &json!({"samplingModel":test["model"]}), "chat", peer);
            json!(opt::resolve_sampling_params(&model, test["level"].as_str().unwrap().parse().unwrap(), options(&test["request"]).as_ref()))
        }),
        "entries": table(&fixture["headerEntries"], |test| {
            let mut headers = HeaderMap::new();
            for pair in test["pairs"].as_array().unwrap() {
                let name = HeaderName::from_bytes(pair[0].as_str().unwrap().as_bytes()).unwrap();
                let bytes: Vec<_> = pair[1].as_str().unwrap().chars().map(|character| u8::try_from(u32::from(character)).unwrap()).collect();
                headers.append(name, HeaderValue::from_bytes(&bytes).unwrap());
            }
            json!(headers_to_record(&headers))
        }),
        "merges": table(&fixture["headerMerges"], |test| {
            let sources: Vec<HeaderOptions> = test["sources"].as_array().unwrap().iter()
                .map(|source| if source.is_null() { vec![] } else { serde_json::from_value(source.clone()).unwrap() }).collect();
            json!(merge_provider_header_sources(&sources.iter().map(Vec::as_slice).collect::<Vec<_>>()))
        }),
        "hashes": fixture["hashes"].as_array().unwrap().iter().map(|input| short_hash(input.as_str().unwrap())).collect::<Vec<_>>(),
        "enums": table(&fixture["enums"], enum_schema),
        "ids": ids,
    })
}

#[derive(Default)]
pub(super) struct Trace {
    pub stages: Arc<Mutex<Vec<String>>>,
    pub payload: Mutex<Vec<Value>>,
    pub http: Mutex<Vec<Value>>,
}

impl Trace {
    pub fn push(&self, stage: impl Into<String>) {
        self.stages.lock().unwrap().push(stage.into());
    }

    async fn observe(&self, stage: &str, fail: bool) -> Result<(), CallbackError> {
        self.push(format!("{stage}:enter"));
        tokio::task::yield_now().await;
        if fail {
            return Err(CallbackError::new(format!("fixture-{stage}-failure")));
        }
        self.push(format!("{stage}:exit"));
        Ok(())
    }
}

struct Auth {
    route: AuthScheme,
    headers: HeaderOptions,
    absent: bool,
    supplied_key: Option<secrecy::SecretString>,
    trace: Arc<Trace>,
}

impl Auth {
    fn resolved(&self, key: Option<secrecy::SecretString>) -> Result<ResolvedAuth, ProviderError> {
        self.trace.push("auth");
        if self.absent {
            return Err(ProviderError::AuthFailed(
                opi_ai::provider::ProviderErrorSummary::sanitized("fixture-missing-auth"),
            ));
        }
        Ok(ResolvedAuth {
            scheme: self.route.clone(),
            secret: key
                .or_else(|| self.supplied_key.clone())
                .unwrap_or_else(|| "synthetic-default".into()),
            env: Default::default(),
            base_url: None,
            account_id: None,
            provenance: Default::default(),
        })
    }
}

impl AuthResolver for Auth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async { self.resolved(None) })
    }

    fn resolve_chat_lookup<'a>(
        &'a self,
        _: Option<&'a ModelInfo>,
        options: ChatAuthOptions<'a>,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            Ok(ResolvedChatAuth::new(
                self.resolved(options.api_key.cloned())?,
                self.headers.clone(),
            ))
        })
    }
}

fn callbacks(row: &Value, trace: &Arc<Trace>) -> RequestCallbacks {
    let fail = row["fail"].as_str().unwrap_or("");
    let payload_error = fail == "payload";
    let response_error = fail == "response";
    let raw_error = fail == "raw";
    let headers_error = fail == "headers";
    let replace = row["payloadReplace"] == true;
    let mut callbacks = RequestCallbacks::new()
        .with_async_on_payload({
            let trace = trace.clone();
            move |mut body| {
                let trace = trace.clone();
                async move {
                    trace.payload.lock().unwrap().push(body.clone());
                    trace.observe("payload", payload_error).await?;
                    if replace {
                        body["fixture_marker"] = json!("replaced");
                        Ok(Some(body))
                    } else {
                        Ok(None)
                    }
                }
            }
        })
        .with_async_on_response({
            let trace = trace.clone();
            move |status, mut headers| {
                let trace = trace.clone();
                async move {
                    headers.retain(|(name, _)| {
                        name.starts_with("x-fixture-")
                            || matches!(name.as_str(), "set-cookie" | "retry-after-ms")
                    });
                    trace
                        .http
                        .lock()
                        .unwrap()
                        .push(json!({"status":status,"headers":headers}));
                    trace
                        .observe(&format!("response:{status}"), response_error)
                        .await
                }
            }
        })
        .with_async_on_raw({
            let trace = trace.clone();
            move |event| {
                let trace = trace.clone();
                async move {
                    let name = event["type"].as_str().unwrap_or_else(|| {
                        if event["choices"][0]["delta"]["content"]
                            .as_str()
                            .is_some_and(|text| !text.is_empty())
                        {
                            "chat:text"
                        } else {
                            "chat:other"
                        }
                    });
                    trace.observe(&format!("raw:{name}"), raw_error).await
                }
            }
        });
    if row["transform"] == true {
        let trace = trace.clone();
        callbacks = callbacks.with_chat_header_transform(move |mut headers| {
            let trace = trace.clone();
            async move {
                let key = headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("x-fixture-key"))
                    .and_then(|(_, value)| value.as_deref())
                    .unwrap_or("missing");
                trace.push(format!("header-option:{key}"));
                trace.observe("headers", headers_error).await?;
                headers.push(("x-fixture-transform".into(), Some("applied".into())));
                Ok(headers)
            }
        });
    }
    if row["headers"] == true {
        callbacks = callbacks.with_chat_headers(vec![
            ("x-fixture-key".into(), Some("call".into())),
            ("x-fixture-drop".into(), None),
            ("x-fixture-empty".into(), Some(String::new())),
        ]);
    }
    callbacks
}

async fn events<S>(stream: &mut S, trace: &Trace) -> Vec<Value>
where
    S: Stream<Item = Result<AssistantStreamEvent, CallFailure>> + Unpin,
{
    let mut result = Vec::new();
    while let Some(event) = stream.next().await {
        let event = match event {
            Ok(event) => serde_json::to_value(event).unwrap()["type"].clone(),
            Err(_) => json!("error"),
        };
        trace.push(format!("event:{}", event.as_str().unwrap()));
        result.push(event);
    }
    result
}

pub(super) struct RequestCase {
    pub models: Models,
    pub record: ChatModelRecord,
    pub request: Request,
    pub simple: SimpleOptions,
    pub trace: Arc<Trace>,
    pub native: Option<NativeOptions<OpenAiCompletionsOptions>>,
    pub registration_error: Option<String>,
}

pub(super) fn request_case(
    row: &Value,
    fixture: &Value,
    client: &Arc<HttpClient>,
    peer: &str,
    agent: bool,
) -> RequestCase {
    let id = row["id"].as_str().unwrap();
    let route = row["route"].as_str().unwrap();
    let (provider, _, model_id) = selection(route);
    let base_url = format!(
        "{peer}/{id}{}",
        if route == "anthropic" { "" } else { "/v1" }
    );
    let clamp = fixture["clamps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == row["clamp"]);
    let mut chosen = row.clone();
    if let Some(cap) = clamp {
        chosen["window"] = cap["window"].clone();
    }
    let mut info = model(fixture, &chosen, route, &base_url);
    let mut request_model = info.clone();
    if chosen["window"] == 0 {
        // A caller-supplied invalid record proves admission fails before auth.
        request_model.capabilities.context_window = 0;
    }
    if agent {
        info = request_model.clone();
    }
    let record = ChatModelRecord::new(provider, request_model);
    let spec = format!("{provider}:{model_id}");
    let mut request = user_request(
        &spec,
        &clamp.map_or_else(
            || "hello".into(),
            |cap| "x".repeat(cap["chars"].as_u64().unwrap() as usize),
        ),
    );
    request.max_tokens = row["initialMaxTokens"].as_u64();
    request.temperature = row["initialTemperature"].as_f64();
    request.timeout = row["initialTimeoutMs"].as_u64().map(Duration::from_millis);
    request.sampling_params = options(&row["requestSampling"]);
    request.cache_retention = if id.ends_with("-default") {
        CacheRetention::None
    } else {
        CacheRetention::Disabled
    };
    request.metadata = row.get("metadata").cloned();
    if row["tool"] == true {
        request.context = opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            messages: request.context.messages().to_vec(), system_prompt: None,
            tools: vec![serde_json::from_value(json!({"name":"calculate", "description":"Calculate",
                "input_schema":{"type":"object","properties":{"operation":enum_schema(&fixture["enums"][0])},"required":["operation"]},
            })).unwrap()],
        }).unwrap();
    }
    if let Some(level) = row["level"].as_str() {
        request.thinking = ThinkingConfig {
            enabled: true,
            level: level.parse().unwrap(),
            budget_tokens: row["budget"].as_u64(),
        };
    }
    if row["fail"] == "abort" {
        request.cancel.cancel();
    }
    if row["fail"] == "protected-header" {
        request
            .extra_headers
            .push(("Authorization".into(), "Bearer synthetic-header".into()));
    }
    let trace = Arc::new(Trace::default());
    request.callbacks = callbacks(row, &trace);
    if row["fail"] == "invalid-header" {
        request.callbacks = request
            .callbacks
            .with_chat_headers(vec![("not a header".into(), Some("value".into()))]);
    }
    let explicit_key = row["apiKey"].as_str();
    if let Some(key) = explicit_key.filter(|_| !agent) {
        request = request.with_auth_api_key(key.to_owned().into());
    }
    let headers = if row["headers"] == true {
        vec![
            ("X-Fixture-Auth".into(), Some("resolver".into())),
            ("X-Fixture-Key".into(), Some("resolver".into())),
        ]
    } else {
        Vec::new()
    };
    let auth = Arc::new(Auth {
        route: if route == "anthropic" {
            AuthScheme::ApiKey
        } else {
            AuthScheme::Bearer
        },
        headers,
        absent: row["fail"] == "auth",
        supplied_key: explicit_key
            .filter(|_| agent)
            .map(|key| key.to_owned().into()),
        trace: trace.clone(),
    });
    let mut models = Models::new();
    let mut registration_error = None;
    let chat_adapter = || {
        OpenAiChatProvider::for_route(
            Some(base_url.clone()),
            provider.into(),
            Default::default(),
            vec![info.clone()],
            client.clone(),
        )
    };
    let native = if let Some(budgets) = row["nativeBudgets"].as_object() {
        let adapter = OpenAiCompletionsChatApi::new(Arc::new(chat_adapter()), info).unwrap();
        let handle = models
            .register_chat_api(Arc::new(adapter), auth, AuthProvenanceSource::Static)
            .unwrap();
        let mut options = OpenAiCompletionsOptions::default();
        options.reasoning_effort = Some(row["level"].as_str().unwrap().parse().unwrap());
        options.thinking_budgets = budgets
            .iter()
            .map(|(level, budget)| (level.parse().unwrap(), budget.as_u64().unwrap()))
            .collect();
        Some(handle.options(options))
    } else {
        let adapter: Box<dyn Provider> = match route {
            "chat" => Box::new(chat_adapter()),
            "responses" => Box::new(OpenAiResponsesProvider::for_route(
                Some(base_url),
                provider.into(),
                Default::default(),
                vec![info],
                client.clone(),
            )),
            "anthropic" => Box::new(AnthropicProvider::for_route(
                provider.into(),
                vec![info],
                Some(base_url),
                Default::default(),
                client.clone(),
                false,
            )),
            _ => unreachable!(),
        };
        if let Err(error) = models.register_route(
            adapter,
            auth,
            AuthProvenanceSource::Static,
            Default::default(),
        ) {
            assert!(agent && chosen["window"] == 0, "{error}");
            registration_error = Some(error.to_string());
        }
        None
    };
    let simple = SimpleOptions {
        max_tokens: row["maxTokens"]
            .as_u64()
            .or_else(|| clamp.and_then(|cap| cap["asked"].as_u64())),
        temperature: row["temperature"].as_f64(),
        timeout: row["timeoutMs"].as_u64().map(Duration::from_millis),
        ..SimpleOptions::default()
    };
    RequestCase {
        models,
        record,
        request,
        simple,
        trace,
        native,
        registration_error,
    }
}

async fn observe(row: &Value, fixture: &Value, client: &Arc<HttpClient>, peer: &str) -> Value {
    let RequestCase {
        models,
        record,
        mut request,
        simple,
        trace,
        native,
        registration_error,
    } = request_case(row, fixture, client, peer, false);
    assert!(registration_error.is_none());
    let id = row["id"].as_str().unwrap();
    let spec = format!("{}:{}", record.provider_id(), record.model_id());
    let advanced_preflight = if id == "anthropic-budget-model-cap" {
        let error = models
            .prepare_call(&spec, request.clone())
            .await
            .expect_err("advanced implicit cap rejects the budget");
        assert!(trace.stages.lock().unwrap().is_empty());
        Some(error.to_string())
    } else {
        None
    };
    let mut admissions = Vec::new();
    let mut attempts = Vec::new();
    let (published, outcome): (_, Result<_, CallFailure>) =
        if row["reply"] == "retry" || row["reply"] == "long-retry" {
            if let Some(retries) = row["maxRetries"].as_u64() {
                let policy = AcquisitionPolicy {
                    max_retry_delay_ms: row["maxRetryDelayMs"].as_u64().unwrap_or(60_000),
                    ..AcquisitionPolicy::with_max_retries(retries.try_into().unwrap())
                };
                let prepared = models
                    .prepare_call_with_policy(&spec, request, policy)
                    .await
                    .unwrap();
                loop {
                    let mut stream = ChatStream::new(prepared.start_attempt().unwrap());
                    let published = events(&mut stream, &trace).await;
                    let result = stream.result().await;
                    attempts.push(published.clone());
                    if let Some(admission) = prepared.retry_admission() {
                        admissions.push(admission.retry_index);
                        tokio::time::sleep(Duration::from_millis(admission.delay_ms + 2)).await;
                    } else {
                        break (published, result);
                    }
                }
            } else {
                let mut call = models.stream_simple(record, request, simple);
                let published = events(&mut call, &trace).await;
                (published, call.result_after_cleanup().await)
            }
        } else {
            let mut call = if let Some(options) = native {
                request.max_tokens = simple.max_tokens;
                models.stream(record, request, options)
            } else {
                models.stream_simple(record, request, simple)
            };
            let published = events(&mut call, &trace).await;
            (published, call.result_after_cleanup().await)
        };
    let (result, category, error) = match outcome {
        Ok(result) => (result, None, None),
        Err(failure) => (
            failure.message().clone(),
            Some(format!("{:?}", failure.cause().category())),
            Some(failure.cause().to_string()),
        ),
    };
    let timeline = trace.stages.lock().unwrap();
    let stages: Vec<_> = timeline
        .iter()
        .filter(|step| !step.starts_with("event:"))
        .collect();
    json!({"id":id,"stages":stages,"timeline":*timeline, "payload":*trace.payload.lock().unwrap(),
        "http":*trace.http.lock().unwrap(), "events":published, "stop":result.stop_reason.as_str(),
        "text":message_text(&result), "model":result.model, "error":error, "category":category,
        "admissions":admissions, "attempts":attempts,"advancedPreflight":advanced_preflight})
}

pub(super) async fn snapshot(fixture: &Value, peer: &str) -> Value {
    let origin = url::Url::parse(peer).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.origin().ascii_serialization(), peer);
    let client = Arc::new(HttpClient::new());
    let mut rows = Vec::new();
    for test in fixture["requests"].as_array().unwrap() {
        rows.push(observe(test, fixture, &client, peer).await);
    }
    json!({"utility": utility(fixture, peer), "rows":rows})
}

#[tokio::test]
#[ignore = "requires the pinned Pi request utilities comparison and a loopback peer"]
async fn observe_pi_1_6_1_request_utilities() {
    let path = std::env::var_os("OPI_REQUEST_UTILITIES_FIXTURE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let peer = std::env::var("OPI_REQUEST_UTILITIES_PEER").unwrap();
    println!("REQUEST_UTILITIES {}", snapshot(&fixture, &peer).await);
}
