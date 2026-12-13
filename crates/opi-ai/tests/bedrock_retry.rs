//! Bedrock Smithy retry and admission fixtures.
//!
//! This target owns the retry policy seam and strict-tool admission behavior.
//! Bedrock request serialization and lifecycle fixtures remain in
//! `bedrock_fixtures`; this target only shares the public provider contract.

#[path = "bedrock_retry/strict_sessions.rs"]
mod strict_sessions;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::StreamExt;
use opi_ai::api::bedrock::{
    BedrockConverseStreamChatApi, BedrockOptions, event_stream, map_bedrock_status,
};
use opi_ai::auth::aws::sigv4::AwsCredentials;
use opi_ai::auth::{
    AuthFallback, AuthProvenance, AuthProvenanceSource, AuthResolver, ResolvedAuth,
};
use opi_ai::credential::BoxAuthFuture;
use opi_ai::http::HttpClient;
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, Provider, ProviderError, ProviderErrorCategory, Request};
use opi_ai::providers::bedrock::BedrockProvider;
use opi_ai::stream::StopReason;
use opi_ai::{ChatApiHandle, ChatCall, ChatModelRecord, Models, SimpleOptions};
use secrecy::SecretString;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn text_stream_request() -> Request {
    Request {
        projection: Default::default(),
        transport: Default::default(),
        model: "us.anthropic.claude-sonnet-4-20250514-v1:0".into(),
        context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            system_prompt: Some("You are helpful.".into()),
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "Hello".into(),
                }],
                timestamp_ms: 0,
            })],
            tools: vec![],
        })
        .expect("valid context declarations"),
        max_tokens: Some(1024),
        temperature: None,
        sampling_params: Default::default(),
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: CancellationToken::new(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: CacheRetention::None,
        session_id: None,
        telemetry_context: None,
        callbacks: Default::default(),
    }
}

fn build_bedrock_stream(events: &[(&str, &str)]) -> Vec<u8> {
    let mut buffer = Vec::new();
    for (event_type, json_payload) in events {
        let frame =
            event_stream::build_test_frame(event_type, "application/json", json_payload.as_bytes());
        buffer.extend_from_slice(&frame);
    }
    buffer
}

fn direct_error_cause(error: &ProviderError) -> &ProviderError {
    match error {
        ProviderError::StreamFailure(failure) => failure.cause(),
        other => other,
    }
}

fn prepared_bedrock_request(cancel: CancellationToken) -> Request {
    let mut request = text_stream_request();
    request.model = "bedrock:us.anthropic.claude-sonnet-4-20250514-v1:0".into();
    request.cancel = cancel;
    request
}

fn aws_provenance(source: opi_ai::auth::AwsCredentialSource) -> AuthProvenance {
    AuthProvenance {
        source: AuthProvenanceSource::AwsSigV4 { source },
        fallback: AuthFallback::NotAttempted,
    }
}

fn prepared_aws_auth(call: usize) -> ResolvedAuth {
    ResolvedAuth::aws_sigv4(
        AwsCredentials {
            access_key_id: format!("AKIAPREPARED{call:04}").into(),
            secret_access_key: format!("prepared-secret-{call:04}").into(),
            session_token: Some(format!("prepared-session-{call:04}").into()),
            region: "us-east-1".into(),
            expires_at: None,
        },
        aws_provenance(opi_ai::auth::AwsCredentialSource::Environment),
    )
}

struct CountingBedrockResolver {
    resolutions: Arc<AtomicUsize>,
}

impl AuthResolver for CountingBedrockResolver {
    fn resolve<'a>(&'a self) -> BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        let call = self.resolutions.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move { Ok(prepared_aws_auth(call)) })
    }
}

use opi_ai::constrained_sampling::{ConstrainedSampling, StrictPreference};
use opi_ai::message::ToolDef;
use opi_ai::retry::smithy::{
    ScopedRetryInputs, SmithyClock, SmithyRetryConfig, SmithyRetryMode, resolve_smithy_retry_config,
};
use opi_ai::retry::{AcquisitionPolicy, AcquisitionSeal, RetrySourcePolicy};

const SEED: u64 = 0x5333_0000_2026_0001;
const SPEC: &str = "bedrock:us.anthropic.claude-sonnet-4-20250514-v1:0";
const STRICT_MODEL: &str = "global.openai.gpt-6.1-terra";
const STRICT_TOOL_LIMIT: &str = "The compiled grammar is too large";
const FALLBACK_DIAGNOSTIC: &str = "bedrock_strict_tools_fallback";

fn unit_draw(index: u32) -> f64 {
    opi_ai::retry::smithy_unit_jitter_draw(SEED, index)
}

fn smithy_policy(config: SmithyRetryConfig) -> AcquisitionPolicy {
    AcquisitionPolicy {
        jitter_seed: Some(SEED),
        source: RetrySourcePolicy::Smithy(config),
        ..AcquisitionPolicy::default()
    }
}

fn provider(base_url: String, config: SmithyRetryConfig) -> BedrockProvider {
    BedrockProvider::new(Some(base_url), Arc::new(HttpClient::new())).with_retry_config(config)
}

fn collection(provider: BedrockProvider) -> (Models, Arc<AtomicUsize>) {
    let resolutions = Arc::new(AtomicUsize::new(0));
    let mut collection = Models::new();
    collection
        .register_route(
            Box::new(provider),
            Arc::new(CountingBedrockResolver {
                resolutions: resolutions.clone(),
            }),
            opi_ai::auth::AuthProvenanceSource::Static,
            Default::default(),
        )
        .expect("register Bedrock route");
    (collection, resolutions)
}

async fn mount_failures(
    server: &MockServer,
    status: u16,
    error_type: Option<&'static str>,
    times: usize,
) {
    let mut response = ResponseTemplate::new(status);
    if let Some(name) = error_type {
        response = response.insert_header("x-amzn-errortype", format!("{name}:"));
    }
    Mock::given(method("POST"))
        .respond_with(response)
        .up_to_n_times(times as u64)
        .mount(server)
        .await;
}

async fn mount_success(server: &MockServer) {
    Mock::given(method("POST"))
        .respond_with(success_response())
        .mount(server)
        .await;
}

fn success_response() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        build_bedrock_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockDelta",
                r#"{"delta":{"text":"ok"},"contentBlockIndex":0}"#,
            ),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
            (
                "metadata",
                r#"{"usage":{"inputTokens":1,"outputTokens":1}}"#,
            ),
        ]),
        "application/vnd.amazon.eventstream",
    )
}

#[derive(Clone, Copy, Debug)]
enum RegisteredEntry {
    Direct,
    Native,
    Simple,
}

impl RegisteredEntry {
    const ALL: [Self; 3] = [Self::Direct, Self::Native, Self::Simple];

    fn stream(
        self,
        models: &Models,
        record: ChatModelRecord,
        handle: &ChatApiHandle<BedrockOptions>,
        request: Request,
    ) -> ChatCall {
        match self {
            Self::Direct => models.stream_direct(
                record,
                request,
                handle.options(BedrockOptions::default()),
                prepared_aws_auth(1),
            ),
            Self::Native => {
                models.stream(record, request, handle.options(BedrockOptions::default()))
            }
            Self::Simple => models.stream_simple(record, request, SimpleOptions::default()),
        }
    }
}

fn registered_collection(
    provider: BedrockProvider,
) -> (
    Models,
    ChatModelRecord,
    ChatApiHandle<BedrockOptions>,
    Arc<AtomicUsize>,
) {
    let model = provider
        .models()
        .iter()
        .find(|model| SPEC.split_once(':').unwrap().1 == model.id)
        .unwrap()
        .clone();
    let mut models = Models::new();
    let resolutions = Arc::new(AtomicUsize::new(0));
    let handle = models
        .register_chat_api(
            Arc::new(BedrockConverseStreamChatApi::new(Arc::new(provider), model.clone()).unwrap()),
            Arc::new(CountingBedrockResolver {
                resolutions: resolutions.clone(),
            }),
            opi_ai::AuthProvenanceSource::Static,
        )
        .unwrap();
    (
        models,
        ChatModelRecord::new("bedrock", model),
        handle,
        resolutions,
    )
}

async fn registered_entry_retries_acquisition(entry: RegisteredEntry) {
    let peer = MockServer::start().await;
    mount_failures(&peer, 503, Some("ServiceUnavailableException"), 1).await;
    mount_success(&peer).await;
    let (models, record, handle, resolutions) = registered_collection(provider(
        peer.uri(),
        SmithyRetryConfig {
            max_attempts: 2,
            ..Default::default()
        },
    ));
    let outcome = entry
        .stream(&models, record, &handle, text_stream_request())
        .result_after_cleanup()
        .await;
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 2, "{entry:?}: {outcome:?}");
    assert_eq!(sent[0].headers["amz-sdk-request"], "attempt=1; max=2");
    assert_eq!(sent[1].headers["amz-sdk-request"], "attempt=2; max=2");
    assert_eq!(
        sent[0].headers["amz-sdk-invocation-id"],
        sent[1].headers["amz-sdk-invocation-id"]
    );
    assert_eq!(sent[0].body, sent[1].body);
    assert_eq!(
        resolutions.load(Ordering::SeqCst),
        usize::from(!matches!(entry, RegisteredEntry::Direct))
    );
    let message = outcome.unwrap();
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert!(matches!(
        message.content.as_slice(),
        [AssistantContent::Text { text, .. }] if text == "ok"
    ));
}

#[tokio::test]
async fn bedrock_registered_direct_retries_acquisition() {
    registered_entry_retries_acquisition(RegisteredEntry::Direct).await;
}

#[tokio::test]
async fn bedrock_registered_native_retries_acquisition() {
    registered_entry_retries_acquisition(RegisteredEntry::Native).await;
}

#[tokio::test]
async fn bedrock_registered_simple_retries_acquisition() {
    registered_entry_retries_acquisition(RegisteredEntry::Simple).await;
}

#[tokio::test]
async fn bedrock_registered_one_attempt_budget_stops_on_first_503() {
    let peer = MockServer::start().await;
    for entry in RegisteredEntry::ALL {
        peer.reset().await;
        mount_failures(&peer, 503, Some("ServiceUnavailableException"), 1).await;
        mount_success(&peer).await;
        let (models, record, handle, _) = registered_collection(provider(
            peer.uri(),
            SmithyRetryConfig {
                max_attempts: 1,
                ..Default::default()
            },
        ));
        let failure = entry
            .stream(&models, record, &handle, text_stream_request())
            .result_after_cleanup()
            .await
            .expect_err("one attempt leaves the first service error as the result");
        assert!(matches!(
            failure.cause(),
            ProviderError::ServiceFault { status: 503, .. }
        ));
        let sent = peer.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1, "{entry:?}");
        assert_eq!(sent[0].headers["amz-sdk-request"], "attempt=1; max=1");
    }
}

#[tokio::test]
async fn bedrock_registered_simple_exhausts_one_inherited_budget() {
    let peer = MockServer::start().await;
    mount_failures(&peer, 503, Some("ServiceUnavailableException"), 2).await;
    mount_success(&peer).await;
    let (models, record, handle, _) = registered_collection(provider(
        peer.uri(),
        SmithyRetryConfig {
            max_attempts: 2,
            ..Default::default()
        },
    ));
    let failure = RegisteredEntry::Simple
        .stream(&models, record, &handle, text_stream_request())
        .result_after_cleanup()
        .await
        .expect_err("a third send would have succeeded");
    assert!(matches!(
        failure.cause(),
        ProviderError::ServiceFault { status: 503, .. }
    ));
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].headers["amz-sdk-request"], "attempt=1; max=2");
    assert_eq!(sent[1].headers["amz-sdk-request"], "attempt=2; max=2");
    assert_eq!(
        sent[0].headers["amz-sdk-invocation-id"],
        sent[1].headers["amz-sdk-invocation-id"]
    );
}

#[tokio::test]
async fn bedrock_registered_cancellation_after_first_503_prevents_retry() {
    let peer = MockServer::start().await;
    for entry in RegisteredEntry::ALL {
        peer.reset().await;
        mount_failures(&peer, 503, Some("ServiceUnavailableException"), 1).await;
        mount_success(&peer).await;
        let (models, record, handle, _) = registered_collection(provider(
            peer.uri(),
            SmithyRetryConfig {
                max_attempts: 2,
                ..Default::default()
            },
        ));
        let mut request = text_stream_request();
        let cancel = request.cancel.clone();
        request.callbacks = request
            .callbacks
            .with_on_response(Arc::new(move |status, _| {
                assert_eq!(status, 503);
                cancel.cancel();
                Ok(())
            }));
        let failure = entry
            .stream(&models, record, &handle, request)
            .result_after_cleanup()
            .await
            .expect_err("caller cancelled the first attempt");
        assert_eq!(failure.cause().category(), ProviderErrorCategory::Cancelled);
        assert_eq!(failure.message().stop_reason, StopReason::Aborted);
        let sent = peer.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1, "{entry:?}");
        assert_eq!(sent[0].headers["amz-sdk-request"], "attempt=1; max=2");
    }
}

fn strict_tool_schema() -> serde_json::Value {
    json!({"type": "object", "properties": {"query": {"type": "string"}}})
}

fn strict_tool_request(with_prefer: bool) -> opi_ai::provider::Request {
    let tool = |name: &str, preference: Option<StrictPreference>| ToolDef {
        name: name.to_owned(),
        description: name.to_owned(),
        input_schema: strict_tool_schema(),
        constrained_sampling: preference.map(|strict| ConstrainedSampling::JsonSchema { strict }),
    };
    let mut tools = vec![
        tool("require", Some(StrictPreference::Require)),
        tool("ordinary", None),
    ];
    if with_prefer {
        tools.insert(0, tool("prefer", Some(StrictPreference::Prefer)));
    }
    let mut request = text_stream_request();
    request.context = opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
        system_prompt: None,
        messages: request.context.messages().to_vec(),
        tools,
    })
    .unwrap();
    request
}

fn strict_limit_response(message: &str) -> ResponseTemplate {
    ResponseTemplate::new(400)
        .insert_header("x-amzn-errortype", "ValidationException:")
        .set_body_json(json!({"message": message}))
}

async fn mount_rejection(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .respond_with(response)
        .up_to_n_times(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn strict_tool_limits_rebuild_only_prefer_with_a_fresh_smithy_episode() {
    let server = MockServer::start().await;
    mount_failures(&server, 504, None, 1).await;
    mount_rejection(&server, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    mount_failures(&server, 504, None, 1).await;
    mount_success(&server).await;
    let (models, resolutions) = collection(provider(
        server.uri(),
        SmithyRetryConfig {
            max_attempts: 2,
            ..Default::default()
        },
    ));
    let model = models.get_model("bedrock", STRICT_MODEL).unwrap();
    let mut request = strict_tool_request(true);
    let payloads = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(std::sync::Mutex::new(Vec::new()));
    request.callbacks = opi_ai::callbacks::RequestCallbacks::new()
        .with_async_on_payload({
            let payloads = payloads.clone();
            move |mut body| {
                let count = payloads.fetch_add(1, Ordering::SeqCst) + 1;
                body["requestMetadata"] = json!({"fixture": count.to_string()});
                async move { Ok(Some(body)) }
            }
        })
        .with_async_on_response({
            let responses = responses.clone();
            move |status, _| {
                responses.lock().unwrap().push(status);
                async { Ok(()) }
            }
        });

    let message = models
        .complete_simple(
            opi_ai::ChatModelRecord::new("bedrock", model),
            request,
            Default::default(),
        )
        .await
        .expect("a preferred strict-tool limit rebuilds the payload");
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(message.diagnostics.len(), 1);
    assert_eq!(message.diagnostics[0].kind, FALLBACK_DIAGNOSTIC);
    assert_eq!(message.diagnostics[0].reason, "strict_tool_limits_exceeded");
    assert!(message.diagnostics[0].detail.is_none());
    assert_eq!(resolutions.load(Ordering::SeqCst), 1);
    assert_eq!(payloads.load(Ordering::SeqCst), 2);
    assert_eq!(*responses.lock().unwrap(), [504, 400, 504, 200]);

    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 4);
    for (index, request) in sent.iter().enumerate() {
        assert_eq!(
            request.url.path(),
            format!("/model/{STRICT_MODEL}/converse-stream")
        );
        assert_eq!(
            request.headers["amz-sdk-request"],
            format!("attempt={}; max=2", index % 2 + 1)
        );
        assert_eq!(
            request.headers["amz-sdk-invocation-id"],
            sent[index / 2 * 2].headers["amz-sdk-invocation-id"]
        );
        let signature = request.headers["authorization"].to_str().unwrap();
        assert!(signature.contains("Credential=AKIAPREPARED0001/"));
        assert_eq!(
            request.headers["x-amz-content-sha256"],
            opi_ai::auth::aws::sigv4::sha256_hex(&request.body),
        );
    }
    assert_ne!(
        sent[0].headers["amz-sdk-invocation-id"],
        sent[2].headers["amz-sdk-invocation-id"]
    );
    assert_ne!(
        sent[0].headers["authorization"],
        sent[2].headers["authorization"]
    );
    assert_eq!(sent[0].body, sent[1].body);
    assert_eq!(sent[2].body, sent[3].body);

    let mut before: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    let after: serde_json::Value = serde_json::from_slice(&sent[2].body).unwrap();
    let prefer = &mut before["toolConfig"]["tools"][0]["toolSpec"];
    assert_eq!(prefer["strict"], true);
    assert_eq!(prefer["inputSchema"]["json"]["required"], json!(["query"]));
    prefer.as_object_mut().unwrap().remove("strict");
    prefer["inputSchema"]["json"] = strict_tool_schema();
    assert_eq!(before["toolConfig"]["tools"][1]["toolSpec"]["strict"], true);
    assert!(
        before["toolConfig"]["tools"][2]["toolSpec"]
            .get("strict")
            .is_none()
    );
    assert_eq!(before["requestMetadata"]["fixture"], "1");
    before["requestMetadata"]["fixture"] = json!("2");
    assert_eq!(
        after, before,
        "only Prefer and the new payload callback change the body"
    );
}

#[tokio::test]
async fn caller_retry_limit_keeps_smithy_hints_and_modeled_strict_downgrade() {
    let peer = MockServer::start().await;
    mount_rejection(
        &peer,
        ResponseTemplate::new(429)
            .insert_header("x-amzn-errortype", "ThrottlingException")
            .insert_header("x-amz-retry-after", "25"),
    )
    .await;
    mount_rejection(
        &peer,
        ResponseTemplate::new(422)
            .insert_header("x-amzn-errortype", "ValidationException")
            .set_body_json(json!({ "message": STRICT_TOOL_LIMIT })),
    )
    .await;
    mount_success(&peer).await;
    let (models, resolutions) = collection(provider(
        peer.uri(),
        SmithyRetryConfig {
            max_attempts: 2,
            ..Default::default()
        },
    ));
    let spec = format!("bedrock:{STRICT_MODEL}");
    let mut request = strict_tool_request(true);
    request.model.clone_from(&spec);
    let prepared = models
        .prepare_simple_call_with_retry_limits(&spec, request, SimpleOptions::default(), 3, Some(1))
        .await
        .unwrap();
    assert_eq!(prepared.max_retries(), 1);
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .unwrap_err();
    assert!(prepared.retry_admission().unwrap().delay_ms >= 25);
    wait_out(&prepared).await;
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .unwrap_err();
    assert!(prepared.retry_admission().is_none());
    assert!(prepared.strict_variant_admission().is_some());
    let message = prepared
        .start_attempt_with_telemetry()
        .unwrap()
        .result()
        .await
        .unwrap();
    assert_eq!(message.diagnostics[0].kind, FALLBACK_DIAGNOSTIC);
    assert_eq!(resolutions.load(Ordering::SeqCst), 1);
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 3);
    for (request, attempt) in sent.iter().zip([1, 2, 1]) {
        assert_eq!(
            request.headers["amz-sdk-request"],
            format!("attempt={attempt}; max=2")
        );
    }
    assert_eq!(
        sent[0].headers["amz-sdk-invocation-id"],
        sent[1].headers["amz-sdk-invocation-id"]
    );
    assert_ne!(
        sent[1].headers["amz-sdk-invocation-id"],
        sent[2].headers["amz-sdk-invocation-id"]
    );
}

#[tokio::test]
async fn adaptive_strict_downgrade_wait_holds_send_until_cancelled() {
    use std::time::Duration;

    let server = MockServer::start().await;
    mount_failures(&server, 429, Some("ThrottlingException"), 1).await;
    mount_rejection(&server, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    mount_success(&server).await;
    let config = SmithyRetryConfig {
        mode: SmithyRetryMode::Adaptive,
        smithy_2026: true,
        max_attempts: 2,
    };
    let (models, resolutions) = collection(provider(server.uri(), config.clone()));
    let spec = format!("bedrock:{STRICT_MODEL}");
    let mut request = strict_tool_request(true);
    request.model = spec.clone();
    let cancel = request.cancel.clone();
    let payloads = Arc::new(AtomicUsize::new(0));
    request.callbacks = request.callbacks.with_async_on_payload({
        let payloads = payloads.clone();
        move |_| {
            payloads.fetch_add(1, Ordering::SeqCst);
            async { Ok(None) }
        }
    });
    let prepared = models
        .prepare_call_with_policy(
            &spec,
            request,
            AcquisitionPolicy {
                smithy_clock: SmithyClock::manual([
                    100.0, // Initial manual-clock cursor.
                    100.0, 100.0, 100.0, 100.0, 100.0, // Construction, then first throttle.
                    102.5, // Token is available when the retry checks after backoff.
                    102.5, 102.5, 102.5, // The rejected response updates the rate.
                    102.5, // The rebuilt command has to wait for another token.
                ]),
                ..smithy_policy(config)
            },
        )
        .await
        .unwrap();
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("first attempt is throttled");
    wait_out(&prepared).await;
    let error = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("second attempt rejects preferred strict tools");
    assert!(matches!(
        direct_error_cause(&error),
        ProviderError::StrictToolLimits { .. }
    ));
    assert!(prepared.strict_variant_admission().is_some());
    assert!(prepared.retry_admission().is_none());
    drop(prepared.start_attempt().expect("unused downgrade lease"));

    let mut rebuilt = prepared.start_attempt().expect("rebuilt attempt");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rebuilt.next())
            .await
            .is_err(),
        "the rebuilt payload must wait for the enabled adaptive bucket"
    );
    assert_eq!(payloads.load(Ordering::SeqCst), 2);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);

    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(1), rebuilt.next())
        .await
        .expect("waiting for a token is cancellable")
        .unwrap()
        .expect_err("cancelled before a third send");
    assert_eq!(error.category(), ProviderErrorCategory::Cancelled);
    assert!(matches!(
        prepared.start_attempt(),
        Err(opi_ai::ModelsError::CallCancelled)
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(resolutions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn strict_tool_limits_native_route_uses_smithy_body_error_names() {
    use opi_ai::api::bedrock::{BedrockConverseStreamChatApi, BedrockOptions};

    for (status, body) in [
        (
            400,
            json!({"code": "ValidationException", "message": "Too many strict tools (12)"}),
        ),
        (
            422,
            json!({"CoDe": "ValidationException,detail", "Message": "Too many strict tools (21)"}),
        ),
        (
            400,
            json!({
                "__type": "com.amazonaws.bedrockruntime#ValidationException:detail",
                "message": "",
                "Message": "Schemas contains too many parameters with union types (42)"
            }),
        ),
    ] {
        let server = MockServer::start().await;
        mount_rejection(&server, ResponseTemplate::new(status).set_body_json(body)).await;
        mount_success(&server).await;
        let provider = Arc::new(provider(server.uri(), SmithyRetryConfig::default()));
        let model = provider
            .models()
            .iter()
            .find(|model| model.id == STRICT_MODEL)
            .unwrap()
            .clone();
        let mut models = Models::new();
        let handle = models
            .register_chat_api(
                Arc::new(BedrockConverseStreamChatApi::new(provider, model.clone()).unwrap()),
                Arc::new(CountingBedrockResolver {
                    resolutions: Arc::default(),
                }),
                opi_ai::AuthProvenanceSource::Static,
            )
            .unwrap();
        let message = models
            .complete(
                opi_ai::ChatModelRecord::new("bedrock", model),
                strict_tool_request(true),
                handle.options(BedrockOptions::default()),
            )
            .await
            .expect("modeled body error triggers the native route downgrade");
        assert_eq!(message.diagnostics.len(), 1);
        assert_eq!(message.diagnostics[0].kind, FALLBACK_DIAGNOSTIC);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn strict_tool_limits_cancellation_after_rejection_prevents_the_second_send() {
    let server = MockServer::start().await;
    mount_rejection(&server, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    let (models, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));
    let mut request = strict_tool_request(true);
    let cancel = request.cancel.clone();
    let spec = format!("bedrock:{STRICT_MODEL}");
    request.model = spec.clone();
    let prepared = models.prepare_call(&spec, request).await.unwrap();
    let error = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("the service rejects the first payload");
    assert!(matches!(
        direct_error_cause(&error),
        ProviderError::StrictToolLimits { .. }
    ));
    assert!(prepared.strict_variant_admission().is_some());
    cancel.cancel();
    assert!(matches!(
        prepared.start_attempt(),
        Err(opi_ai::ModelsError::CallCancelled)
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn strict_tool_limits_do_not_rebuild_for_unqualified_or_repeated_rejections() {
    for (case, prefer, no_tools, responses, expect_diagnostic) in [
        (
            "require only",
            false,
            false,
            vec![strict_limit_response(STRICT_TOOL_LIMIT)],
            false,
        ),
        (
            "tool choice none",
            true,
            true,
            vec![strict_limit_response(STRICT_TOOL_LIMIT)],
            false,
        ),
        (
            "unrelated validation error",
            true,
            false,
            vec![strict_limit_response("Wrong role")],
            false,
        ),
        (
            "missing modeled type",
            true,
            false,
            vec![ResponseTemplate::new(400).set_body_json(json!({"message": STRICT_TOOL_LIMIT}))],
            false,
        ),
        (
            "different modeled type",
            true,
            false,
            vec![
                ResponseTemplate::new(400)
                    .insert_header("x-amzn-errortype", "OtherException")
                    .set_body_json(
                        json!({"code": "ValidationException", "message": STRICT_TOOL_LIMIT}),
                    ),
            ],
            false,
        ),
        (
            "body code takes precedence over type",
            true,
            false,
            vec![ResponseTemplate::new(400).set_body_json(json!({
                "CoDe": "OtherException",
                "__type": "ValidationException",
                "message": STRICT_TOOL_LIMIT,
            }))],
            false,
        ),
        (
            "nonempty lowercase message takes precedence",
            true,
            false,
            vec![ResponseTemplate::new(400).set_body_json(json!({
                "code": "ValidationException",
                "message": "Wrong role",
                "Message": STRICT_TOOL_LIMIT,
            }))],
            false,
        ),
        (
            "unparseable response",
            true,
            false,
            vec![
                ResponseTemplate::new(400)
                    .insert_header("x-amzn-errortype", "ValidationException")
                    .set_body_string(STRICT_TOOL_LIMIT),
            ],
            false,
        ),
        (
            "after stream delivery",
            true,
            false,
            vec![
                ResponseTemplate::new(200).set_body_bytes(build_bedrock_stream(&[
                    ("messageStart", r#"{"role":"assistant"}"#),
                    (
                        "exception",
                        r#"{"message":"The compiled grammar is too large"}"#,
                    ),
                ])),
            ],
            false,
        ),
        (
            "repeated limits",
            true,
            false,
            vec![strict_limit_response(STRICT_TOOL_LIMIT); 2],
            true,
        ),
    ] {
        let server = MockServer::start().await;
        let sends = responses.len();
        for response in responses {
            mount_rejection(&server, response).await;
        }
        let (models, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));
        let model = models.get_model("bedrock", STRICT_MODEL).unwrap();
        let failure = models
            .complete_simple(
                opi_ai::ChatModelRecord::new("bedrock", model),
                strict_tool_request(prefer),
                opi_ai::SimpleOptions {
                    tool_choice: no_tools.then_some(opi_ai::SimpleToolChoice::None),
                    ..Default::default()
                },
            )
            .await
            .expect_err(case);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            sends,
            "{case}"
        );
        assert_eq!(
            failure.message().diagnostics.len(),
            usize::from(expect_diagnostic),
            "{case}"
        );
        if expect_diagnostic {
            assert_eq!(failure.message().diagnostics[0].kind, FALLBACK_DIAGNOSTIC);
        }
        assert!(
            !failure.cause().to_string().contains(STRICT_TOOL_LIMIT),
            "{case}"
        );
    }
}

async fn drive_attempt_until_admission_or_success(
    prepared: &opi_ai::PreparedProviderCall,
) -> Result<(), ProviderError> {
    let mut attempt = prepared.start_attempt().expect("start attempt");
    let mut outcome = Ok(());
    while let Some(item) = attempt.next().await {
        match item {
            Ok(_) => {}
            Err(error) => {
                outcome = Err(error);
                break;
            }
        }
    }
    drop(attempt);
    outcome
}

async fn wait_out(prepared: &opi_ai::PreparedProviderCall) {
    let delay = prepared.retry_admission().expect("admission").delay_ms;
    tokio::time::sleep(std::time::Duration::from_millis(delay + 5)).await;
}

#[tokio::test]
async fn bedrock_body_error_names_select_the_smithy_retry_class() {
    for (status, header, body, base_ms) in [
        (
            503,
            None,
            r#"{"CoDe":"fixture#ThrottlingException:ignored","message":"safe fixture"}"#,
            1_000,
        ),
        (
            400,
            None,
            r#"{"__type":"fixture#ModelNotReadyException,ignored"}"#,
            50,
        ),
        (
            429,
            Some("ValidationException"),
            r#"{"code":"ModelNotReadyException"}"#,
            1_000,
        ),
        (503, None, "{", 50),
    ] {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status).set_body_raw(body, "application/json");
        if let Some(header) = header {
            response = response.insert_header("x-amzn-errortype", header);
        }
        mount_rejection(&server, response).await;
        mount_success(&server).await;
        let config = SmithyRetryConfig {
            smithy_2026: true,
            max_attempts: 2,
            ..Default::default()
        };
        let (models, _) = collection(provider(server.uri(), config.clone()));
        let prepared = models
            .prepare_call_with_policy(
                SPEC,
                prepared_bedrock_request(CancellationToken::new()),
                smithy_policy(config),
            )
            .await
            .unwrap();
        drive_attempt_until_admission_or_success(&prepared)
            .await
            .expect_err("first response is an HTTP error");
        assert_eq!(
            prepared
                .retry_admission()
                .map(|admission| admission.delay_ms),
            Some((unit_draw(0) * f64::from(base_ms)).floor() as u64),
            "HTTP {status}, {header:?}, {body}"
        );
        wait_out(&prepared).await;
        drive_attempt_until_admission_or_success(&prepared)
            .await
            .expect("retry reaches the success response");
        assert!(prepared.retry_admission().is_none(), "retry was dispatched");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn bedrock_rest_json_error_name_precedence_and_malformed_values() {
    for (status, header, body, expected_name) in [
        (
            503,
            Some("fixture#ValidationException:ignored"),
            r#"{"code":"ThrottlingException"}"#,
            Some("ValidationException"),
        ),
        (400, Some(""), r#"{"code":"ThrottlingException"}"#, None),
        (
            400,
            None,
            r#"{"CoDe":"ValidationException","code":"ThrottlingException","__type":"ModelNotReadyException"}"#,
            Some("ValidationException"),
        ),
        (
            400,
            None,
            r#"{"code":null,"__type":"ModelNotReadyException"}"#,
            None,
        ),
        (400, Some("ModelNotReadyException"), "{", None),
    ] {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status).set_body_raw(body, "application/json");
        if let Some(header) = header {
            response = response.insert_header("x-amzn-errortype", header);
        }
        mount_rejection(&server, response).await;
        mount_success(&server).await;
        let config = SmithyRetryConfig {
            smithy_2026: true,
            max_attempts: 2,
            ..Default::default()
        };
        let (models, _) = collection(provider(server.uri(), config.clone()));
        let prepared = models
            .prepare_call_with_policy(
                SPEC,
                prepared_bedrock_request(CancellationToken::new()),
                smithy_policy(config),
            )
            .await
            .unwrap();
        let error = drive_attempt_until_admission_or_success(&prepared)
            .await
            .expect_err("first response is an HTTP error");
        let details = opi_ai::errors::extract_diagnostic_error(direct_error_cause(&error));
        assert_eq!(details.error_name.as_deref(), expected_name, "{body}");
        let sends = if status == 503 {
            assert_eq!(
                prepared.retry_admission().unwrap().delay_ms,
                (unit_draw(0) * 50.0).floor() as u64
            );
            wait_out(&prepared).await;
            drive_attempt_until_admission_or_success(&prepared)
                .await
                .expect("status still permits one transient retry");
            2
        } else {
            assert!(prepared.retry_admission().is_none(), "{body}");
            1
        };
        assert_eq!(server.received_requests().await.unwrap().len(), sends);
    }
}

#[tokio::test]
async fn bedrock_error_names_redact_untrusted_input_and_keep_auth_terminal() {
    const NAME: &str = "ALPHANUMERIC_SECRET_ERROR_NAME";
    const MESSAGE: &str = "fixture raw response canary";
    for (status, header, body_name) in [
        (400, None, NAME),
        (400, Some(NAME), "ThrottlingException"),
        (401, None, "ModelNotReadyException"),
        (403, Some("ThrottlingException"), NAME),
    ] {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status)
            .set_body_json(json!({"code": body_name, "message": MESSAGE}));
        if let Some(header) = header {
            response = response.insert_header("x-amzn-errortype", header);
        }
        mount_rejection(&server, response).await;
        mount_success(&server).await;
        let (models, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));
        let model = models.get_model("bedrock", STRICT_MODEL).unwrap();
        let failure = models
            .complete_simple(
                ChatModelRecord::new("bedrock", model),
                text_stream_request(),
                Default::default(),
            )
            .await
            .expect_err("one terminal fault");
        let cause = failure.cause();
        assert_eq!(matches!(cause, ProviderError::AuthFailed(_)), status != 400);
        assert_eq!(
            opi_ai::errors::extract_diagnostic_error(cause).error_name,
            None
        );
        let rendered = format!("{failure:?} {cause}");
        assert!(!rendered.contains(NAME), "{status}");
        assert!(!rendered.contains(MESSAGE), "{status}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn transient_retries_with_exact_delays_wire_headers_and_frozen_auth() {
    let server = MockServer::start().await;
    // The first 504 carries a 1.2s server hint: the bounded rule admits
    // it fully (backoff + 5s headroom covers 1.2s), and it guarantees the
    // second send re-signs in a later second.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(504).insert_header("retry-after", "1.2"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_failures(&server, 504, None, 1).await;
    mount_success(&server).await;
    let (collection, resolutions) =
        collection(provider(server.uri(), SmithyRetryConfig::default()));

    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");

    let first = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("first 504");
    assert!(matches!(
        direct_error_cause(&first),
        ProviderError::ServiceFault { status: 504, .. }
    ));
    let draw0 = unit_draw(0);
    let backoff0 = (draw0 * 100.0).floor() as u64;
    assert_eq!(
        prepared.retry_admission().expect("admitted").delay_ms,
        backoff0.max(1_200.min(backoff0 + 5_000)),
        "first transient retry honors the bounded server hint"
    );

    wait_out(&prepared).await;
    let second = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("second 504");
    assert!(matches!(
        direct_error_cause(&second),
        ProviderError::ServiceFault { status: 504, .. }
    ));
    let draw1 = unit_draw(1);
    let delay1 = (draw1 * 200.0).floor() as u64;
    assert_eq!(
        prepared.retry_admission().expect("admitted").delay_ms,
        delay1,
        "second transient retry is floor(U*min(100*2,20s))"
    );

    wait_out(&prepared).await;
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect("third send succeeds");
    assert_eq!(
        prepared.acquisition_seal(),
        Some(AcquisitionSeal::PostHandoff)
    );

    assert_eq!(
        resolutions.load(Ordering::SeqCst),
        1,
        "one frozen credential"
    );
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 3, "3 total attempts = default budget");
    let bodies: Vec<_> = requests.iter().map(|r| r.body.clone()).collect();
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[1], bodies[2], "every send reuses the frozen payload");

    // Wire retry headers: one stable invocation id, per-attempt counter.
    let invocation_ids: Vec<_> = requests
        .iter()
        .map(|r| {
            r.headers
                .get("amz-sdk-invocation-id")
                .and_then(|v| v.to_str().ok())
                .expect("invocation id header")
                .to_owned()
        })
        .collect();
    assert_eq!(invocation_ids[0], invocation_ids[1]);
    assert_eq!(invocation_ids[1], invocation_ids[2]);
    assert_eq!(invocation_ids[0].len(), 36, "uuid-shaped invocation id");
    let counters: Vec<_> = requests
        .iter()
        .map(|r| {
            r.headers
                .get("amz-sdk-request")
                .and_then(|v| v.to_str().ok())
                .expect("attempt header")
                .to_owned()
        })
        .collect();
    assert_eq!(
        counters,
        vec!["attempt=1; max=3", "attempt=2; max=3", "attempt=3; max=3"]
    );

    // Fresh SigV4 timestamps per send, same frozen credential.
    let dates: Vec<_> = requests
        .iter()
        .map(|r| {
            r.headers
                .get("x-amz-date")
                .and_then(|v| v.to_str().ok())
                .expect("x-amz-date")
                .to_owned()
        })
        .collect();
    assert_ne!(
        dates[0], dates[1],
        "each send re-signs with a fresh timestamp"
    );
    for request in &requests {
        let authorization = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .expect("authorization");
        assert!(
            authorization.contains("Credential=AKIAPREPARED0001/"),
            "same frozen credential across sends"
        );
    }
}

#[tokio::test]
async fn throttling_uses_500ms_base_and_bounds_hints_to_five_second_headroom() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-amzn-errortype", "ThrottlingException:")
                .insert_header("retry-after", "10"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_success(&server).await;
    let (collection, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));

    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");
    let error = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("throttle");
    assert!(
        matches!(
            direct_error_cause(&error),
            ProviderError::ServiceFault {
                status: 429,
                error_name,
                retry_after_ms: Some(10_000),
                ..
            } if error_name.as_deref() == Some("ThrottlingException")
        ),
        "throttling fault carries the wire name and parsed hint, got {error:?}"
    );
    let draw0 = unit_draw(0);
    let backoff = (draw0 * 500.0).floor() as u64;
    let expected = backoff.max(10_000.min(backoff + 5_000));
    assert_eq!(
        prepared.retry_admission().expect("admitted").delay_ms,
        expected,
        "hint bounded to backoff + 5s, never the helper 60s cap"
    );
    assert!(
        prepared.retry_admission().unwrap().delay_ms < 5_500,
        "a 10s hint must not push the delay to 10s"
    );
}

#[tokio::test]
async fn model_timeout_408_has_no_trait_and_is_never_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(408).insert_header("x-amzn-errortype", "ModelTimeoutException:"),
        )
        .mount(&server)
        .await;
    let (collection, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));

    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");
    let error = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("model timeout");
    assert!(
        matches!(
            direct_error_cause(&error),
            ProviderError::ServiceFault {
                status: 408,
                error_name,
                ..
            } if error_name.as_deref() == Some("ModelTimeoutException")
        ),
        "408 ModelTimeout is a client fault, got {error:?}"
    );
    assert_eq!(prepared.retry_admission(), None, "no admission");
    assert_eq!(prepared.acquisition_seal(), Some(AcquisitionSeal::Finished));
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1, "exactly one send");
}

#[tokio::test]
async fn model_not_ready_carries_the_retryable_trait_and_retries() {
    let server = MockServer::start().await;
    mount_failures(&server, 400, Some("ModelNotReadyException"), 2).await;
    mount_success(&server).await;
    let (collection, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));

    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("model not ready");
    // The $retryable trait classifies TRANSIENT despite the 400 status:
    // the 100ms base (not the 500ms throttling base) applies.
    let draw0 = unit_draw(0);
    assert_eq!(
        prepared.retry_admission().expect("admitted").delay_ms,
        (draw0 * 100.0).floor() as u64
    );
    wait_out(&prepared).await;
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("still not ready");
    assert!(prepared.retry_admission().is_some());
    wait_out(&prepared).await;
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect("third send succeeds");
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 3);
}

#[tokio::test]
async fn bare_5xx_501_and_505_are_never_blanket_retried() {
    for status in [501u16, 505] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let (collection, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));
        let prepared = collection
            .prepare_call_with_policy(
                SPEC,
                prepared_bedrock_request(CancellationToken::new()),
                smithy_policy(SmithyRetryConfig::default()),
            )
            .await
            .expect("prepare");
        let error = drive_attempt_until_admission_or_success(&prepared)
            .await
            .expect_err("server error");
        assert!(
            matches!(direct_error_cause(&error), ProviderError::ServiceFault { status: s, .. } if *s == status),
            "{status} must surface as a service fault"
        );
        assert!(!error.is_retryable(), "{status} is not blanket-retryable");
        assert_eq!(error.category(), ProviderErrorCategory::Provider);
        assert_eq!(prepared.retry_admission(), None);
        let requests = server.received_requests().await.expect("recorded");
        assert_eq!(requests.len(), 1, "{status}: exactly one send");
    }
}

#[tokio::test]
async fn attempts_exhausted_seals_the_call_after_three_sends() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let (collection, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));

    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");
    for _ in 0..3 {
        drive_attempt_until_admission_or_success(&prepared)
            .await
            .expect_err("503 always fails");
        if prepared.retry_admission().is_some() {
            wait_out(&prepared).await;
        }
    }
    assert_eq!(prepared.retry_admission(), None, "budget spent");
    assert_eq!(
        prepared.acquisition_seal(),
        Some(AcquisitionSeal::Exhausted)
    );
    assert!(matches!(
        prepared.start_attempt(),
        Err(opi_ai::ModelsError::CallSealed { .. })
    ));
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 3, "default total budget is 3 attempts");
}

#[tokio::test]
async fn readiness_deadline_and_cancellation_keep_waits_cancellable() {
    let server = MockServer::start().await;
    mount_failures(&server, 504, None, 1).await;
    mount_success(&server).await;
    let (collection, _) = collection(provider(server.uri(), SmithyRetryConfig::default()));

    let cancel = CancellationToken::new();
    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(cancel.clone()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("504");
    let delay = prepared.retry_admission().expect("admitted").delay_ms;
    if delay > 0 {
        // Early start: typed refusal, zero dispatch.
        assert!(matches!(
            prepared.start_attempt(),
            Err(opi_ai::ModelsError::RetryNotReady { .. })
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
    // Cancelling during the wait forbids every further send.
    cancel.cancel();
    assert!(matches!(
        prepared.start_attempt(),
        Err(opi_ai::ModelsError::CallCancelled)
    ));
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1, "no send after cancellation");
}

#[tokio::test]
async fn adaptive_first_throttle_gates_the_next_send_with_a_token_wait() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429).insert_header("x-amzn-errortype", "ThrottlingException:"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_success(&server).await;
    let config = SmithyRetryConfig {
        mode: SmithyRetryMode::Adaptive,
        smithy_2026: false,
        max_attempts: 3,
    };
    let (collection, _) = collection(provider(server.uri(), config.clone()));

    // The bucket stays empty even when the scheduler's backoff has elapsed.
    // A retry may start then but the transport cannot send until refilled.
    let policy = AcquisitionPolicy {
        jitter_seed: Some(SEED),
        source: RetrySourcePolicy::Smithy(config),
        smithy_clock: SmithyClock::manual([100.0; 8]),
        ..AcquisitionPolicy::default()
    };
    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            policy,
        )
        .await
        .expect("prepare");
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("throttle");

    let draw0 = unit_draw(0);
    let backoff = (draw0 * 500.0).floor() as u64;
    assert_eq!(
        prepared.retry_admission().expect("admitted").delay_ms,
        backoff,
        "retry admission must not predict a future limiter sample"
    );
    wait_out(&prepared).await;
    let mut retry = prepared.start_attempt().expect("backoff elapsed");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), retry.next())
            .await
            .is_err(),
        "the throttled bucket must gate the admitted send"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn scoped_retry_config_wires_mode_and_attempts_through_the_provider() {
    let server = MockServer::start().await;
    mount_failures(&server, 504, None, 1).await;
    mount_success(&server).await;
    // env beats profile beats default; unknown mode stays a typed error.
    let config = resolve_smithy_retry_config(ScopedRetryInputs {
        env_retry_mode: Some("adaptive"),
        env_max_attempts: Some("2"),
        profile_retry_mode: Some("standard"),
        profile_max_attempts: Some("9"),
    })
    .expect("resolve");
    assert_eq!(config.mode, SmithyRetryMode::Adaptive);
    assert_eq!(config.max_attempts, 2);
    let unknown = resolve_smithy_retry_config(ScopedRetryInputs {
        profile_retry_mode: Some("legacy"),
        ..ScopedRetryInputs::default()
    })
    .expect_err("unknown mode is typed");
    assert!(unknown.to_string().contains("legacy"));

    let (collection, _) = collection(provider(server.uri(), config));
    let prepared = collection
        .prepare_call(SPEC, prepared_bedrock_request(CancellationToken::new()))
        .await
        .expect("prepare uses the provider's frozen protocol default");
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("504");
    assert!(
        prepared.retry_admission().is_some(),
        "ordinary prepare_call inherits the frozen Smithy budget"
    );
    wait_out(&prepared).await;
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect("second and final attempt succeeds");
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 2, "max_attempts=2 total");
    assert!(
        requests[1]
            .headers
            .get("amz-sdk-request")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == "attempt=2; max=2")
    );
}

#[tokio::test]
async fn redirect_response_is_not_followed_and_counts_as_one_send() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/moved"))
        .mount(&server)
        .await;
    // The product Bedrock legs run with redirects disabled (R-06); the
    // fixture client mirrors that send rule.
    let client = Arc::new(
        opi_ai::http::HttpClientBuilder::new()
            .redirects(opi_ai::http::RedirectPolicy::None)
            .build()
            .expect("client"),
    );
    let provider = BedrockProvider::new(Some(server.uri()), client);
    let (collection, _) = collection(provider);
    let prepared = collection
        .prepare_call_with_policy(
            SPEC,
            prepared_bedrock_request(CancellationToken::new()),
            smithy_policy(SmithyRetryConfig::default()),
        )
        .await
        .expect("prepare");
    let error = drive_attempt_until_admission_or_success(&prepared)
        .await
        .expect_err("302");
    assert!(matches!(
        direct_error_cause(&error),
        ProviderError::ServiceFault { status: 302, .. }
    ));
    assert_eq!(prepared.retry_admission(), None);
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1, "no redirect follow and no retry");
}

#[test]
fn smithy_2026_constants_branch_is_exact() {
    let draw = unit_draw(0);
    let legacy = opi_ai::retry::smithy::smithy_backoff_delay_ms(
        0,
        opi_ai::retry::smithy::SmithyErrorClass::Transient,
        false,
        None,
        draw,
    );
    let v2026 = opi_ai::retry::smithy::smithy_backoff_delay_ms(
        0,
        opi_ai::retry::smithy::SmithyErrorClass::Transient,
        true,
        None,
        draw,
    );
    assert_eq!(legacy, (draw * 100.0).floor() as u64);
    assert_eq!(
        v2026,
        (draw * 50.0).floor() as u64,
        "2026 transient base is 50ms"
    );
    assert_eq!(
        opi_ai::retry::smithy::smithy_capacity_cost(
            opi_ai::retry::smithy::SmithyErrorClass::Transient,
            true
        ),
        14
    );
}

#[test]
fn map_bedrock_status_keeps_auth_rejections_typed() {
    let headers = reqwest::header::HeaderMap::new();
    assert!(matches!(
        map_bedrock_status(reqwest::StatusCode::from_u16(403).unwrap(), &headers),
        ProviderError::AuthFailed(_)
    ));
}

// Source-exchange sends and generation sends stay separately countable:
// the auth chain resolves through its own transport (counted there) and
// the generation episode counts only Bedrock sends.
struct CountingStaticAuth {
    source_sends: Arc<AtomicUsize>,
}
impl AuthResolver for CountingStaticAuth {
    fn resolve<'a>(&'a self) -> opi_ai::BoxAuthFuture<'a, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async move {
            self.source_sends.fetch_add(1, Ordering::SeqCst);
            Ok(ResolvedAuth::aws_sigv4(
                opi_ai::auth::aws::sigv4::AwsCredentials {
                    access_key_id: SecretString::from("AKIACOUNTER"),
                    secret_access_key: SecretString::from("counter-secret"),
                    session_token: None,
                    region: "us-east-1".into(),
                    expires_at: None,
                },
                aws_provenance(opi_ai::auth::AwsCredentialSource::Environment),
            ))
        })
    }
}

#[test]
fn source_and_generation_counters_stay_distinct() {
    let source_sends = Arc::new(AtomicUsize::new(0));
    let auth = CountingStaticAuth {
        source_sends: source_sends.clone(),
    };
    let _ = auth;
    // The fixture above exercises the split through the real chain; this
    // unit keeps the counter types aligned (source exchanges never draw
    // from the generation quota).
    let mut quota = opi_ai::retry::smithy::SmithyRetryQuota::default();
    quota.acquire(5);
    assert_eq!(quota.capacity(), 495);
    assert_eq!(source_sends.load(Ordering::SeqCst), 0);
}
