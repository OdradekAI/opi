use std::time::Duration;

use super::*;

const BEDROCK_MEMORY: &str = "bedrock-strict-memory-retry";

fn session_request(session: &str) -> Request {
    let mut request = strict_tool_request(true);
    request.session_id = Some(session.to_owned());
    request.model = format!("bedrock:{STRICT_MODEL}");
    request
}

fn assert_bedrock_tools(body: &serde_json::Value, prefer_is_strict: bool) {
    let tools = &body["toolConfig"]["tools"];
    assert_eq!(tools[0]["toolSpec"]["name"], "prefer");
    assert_eq!(
        tools[0]["toolSpec"]["strict"].as_bool(),
        prefer_is_strict.then_some(true)
    );
    assert_eq!(tools[1]["toolSpec"]["strict"], true);
    assert!(tools[2]["toolSpec"].get("strict").is_none());
}

#[tokio::test]
async fn complete_keeps_strict_diagnostic_when_rebuilt_command_backoff_is_cancelled() {
    let peer = MockServer::start().await;
    mount_rejection(&peer, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    mount_rejection(
        &peer,
        ResponseTemplate::new(429)
            .insert_header("x-amzn-errortype", "ThrottlingException")
            .insert_header("x-amz-retry-after", "1500")
            .set_body_json(json!({"message": "fixture throttle"})),
    )
    .await;
    mount_success(&peer).await;
    let provider = provider(
        peer.uri(),
        SmithyRetryConfig {
            max_attempts: 2,
            ..Default::default()
        },
    );
    let model = provider
        .models()
        .iter()
        .find(|entry| entry.id == STRICT_MODEL)
        .unwrap();
    let record = ChatModelRecord::new("bedrock", model.clone());
    let (models, _, handle, resolutions) = registered_collection(provider);
    let mut request = session_request("registered-strict-backoff-cancel");
    let cancel = request.cancel.clone();
    request.callbacks = request.callbacks.with_async_on_response(move |status, _| {
        let cancel = cancel.clone();
        async move {
            if status == 429 {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    cancel.cancel();
                });
            }
            Ok(())
        }
    });

    let failure = models
        .complete(record, request, handle.options(BedrockOptions::default()))
        .await
        .expect_err("the rebuild retry was cancelled");
    assert!(
        matches!(failure.cause(), ProviderError::Cancelled),
        "{failure:?}"
    );
    assert_eq!(
        failure.message().error_message,
        Some(ProviderError::Cancelled.to_string())
    );
    assert_eq!(failure.message().diagnostics.len(), 1);
    assert_eq!(failure.message().diagnostics[0].kind, FALLBACK_DIAGNOSTIC);
    assert!(failure.message().content.is_empty());
    assert_eq!(resolutions.load(Ordering::SeqCst), 1);
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].headers["amz-sdk-request"], "attempt=1; max=2");
    assert_eq!(sent[1].headers["amz-sdk-request"], "attempt=1; max=2");
    assert_ne!(
        sent[0].headers["amz-sdk-invocation-id"],
        sent[1].headers["amz-sdk-invocation-id"]
    );
    for (request, strict) in sent.iter().zip([true, false]) {
        assert_bedrock_tools(&serde_json::from_slice(&request.body).unwrap(), strict);
    }
}

#[tokio::test]
async fn remembered_strict_limit_is_frozen_across_retry_and_named_cleanup() {
    let peer = MockServer::start().await;
    mount_rejection(&peer, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    Mock::given(method("POST"))
        .respond_with(success_response())
        .up_to_n_times(1)
        .mount(&peer)
        .await;
    mount_failures(&peer, 503, None, 1).await;
    mount_rejection(&peer, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    mount_success(&peer).await;

    let config = SmithyRetryConfig {
        max_attempts: 2,
        ..Default::default()
    };
    let provider = provider(peer.uri(), config.clone());
    let (models, resolutions) = collection(provider.clone());
    let record = ChatModelRecord::new(
        "bedrock",
        models.get_model("bedrock", STRICT_MODEL).unwrap(),
    );
    let first = models
        .complete_simple(
            record.clone(),
            session_request(BEDROCK_MEMORY),
            SimpleOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(first.diagnostics.len(), 1);
    assert_eq!(first.diagnostics[0].kind, FALLBACK_DIAGNOSTIC);

    let request = session_request(BEDROCK_MEMORY);
    let preview = provider.build_converse_body(&request).unwrap();
    let spec = request.model.clone();
    let prepared = models
        .prepare_call_with_policy(&spec, request, smithy_policy(config))
        .await
        .unwrap();
    drive_attempt_until_admission_or_success(&prepared)
        .await
        .unwrap_err();
    assert!(prepared.strict_variant_admission().is_none());
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 3);
    assert_bedrock_tools(&serde_json::from_slice(&sent[2].body).unwrap(), false);
    assert_bedrock_tools(&preview, false);

    models
        .cleanup_session_resources(Some(BEDROCK_MEMORY))
        .await
        .unwrap();
    wait_out(&prepared).await;
    let failed_retry = prepared
        .start_attempt_with_telemetry()
        .unwrap()
        .result()
        .await
        .expect_err("the marker cannot qualify on an already non-strict preferred tool");
    assert!(!matches!(
        failed_retry.cause(),
        ProviderError::StrictToolLimits { .. }
    ));
    assert!(prepared.strict_variant_admission().is_none());
    assert!(failed_retry.message().diagnostics.is_empty());
    let after_cleanup = models
        .complete_simple(
            record,
            session_request(BEDROCK_MEMORY),
            SimpleOptions::default(),
        )
        .await
        .unwrap();
    assert!(after_cleanup.diagnostics.is_empty());

    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 5);
    for (request, prefer) in sent.iter().zip([true, false, false, false, true]) {
        assert_bedrock_tools(&serde_json::from_slice(&request.body).unwrap(), prefer);
    }
    for (request, attempt) in sent.iter().zip([1, 1, 1, 2, 1]) {
        assert_eq!(
            request.headers["amz-sdk-request"],
            format!("attempt={attempt}; max=2")
        );
    }
    let ids: Vec<_> = sent
        .iter()
        .map(|request| &request.headers["amz-sdk-invocation-id"])
        .collect();
    assert_ne!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert_eq!(ids[2], ids[3]);
    assert_eq!(sent[2].body, sent[3].body);
    assert_ne!(ids[3], ids[4]);
    assert_eq!(resolutions.load(Ordering::SeqCst), 3);
}

#[cfg(feature = "provider-anthropic")]
#[tokio::test]
async fn bedrock_rejection_is_remembered_by_anthropic_before_the_rebuild() {
    use opi_ai::auth::{AuthScheme, StaticAuthResolver};
    use opi_ai::model_info::{AnthropicMessagesCompat, WireCompat};
    use opi_ai::providers::anthropic::AnthropicProvider;
    use opi_ai::{ModelCapabilities, ModelInfo, WireApi};
    use wiremock::matchers::{path, path_regex};

    const SESSION: &str = "bedrock-strict-memory-cross-api";
    const SSE: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_memory\",\"role\":\"assistant\",\"content\":[],\"model\":\"strict-model\",\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );

    let peer = MockServer::start().await;
    mount_rejection(&peer, strict_limit_response(STRICT_TOOL_LIMIT)).await;
    Mock::given(method("POST"))
        .and(path_regex("/converse-stream$"))
        .respond_with(success_response())
        .mount(&peer)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE, "text/event-stream"))
        .mount(&peer)
        .await;

    let (bedrock, _) = collection(provider(peer.uri(), SmithyRetryConfig::default()));
    let request = session_request(SESSION);
    let spec = request.model.clone();
    let prepared = bedrock.prepare_call(&spec, request).await.unwrap();
    let error = drive_attempt_until_admission_or_success(&prepared)
        .await
        .unwrap_err();
    assert!(matches!(
        direct_error_cause(&error),
        ProviderError::StrictToolLimits { .. }
    ));
    assert!(prepared.strict_variant_admission().is_some());

    let anthropic_model = ModelInfo::new(
        "strict-model",
        "Strict Model",
        WireApi::AnthropicMessages,
        ModelCapabilities::new(4096, 2048),
    )
    .with_compat(WireCompat::AnthropicMessages(AnthropicMessagesCompat {
        supports_strict_tools: true,
        ..Default::default()
    }))
    .unwrap();
    let mut anthropic = Models::new();
    let provider = AnthropicProvider::for_route(
        "anthropic".into(),
        vec![anthropic_model.clone()],
        Some(peer.uri()),
        Default::default(),
        Arc::new(HttpClient::new()),
        false,
    );
    anthropic
        .register_route(
            Box::new(provider.clone()),
            Arc::new(StaticAuthResolver::new(
                AuthScheme::ApiKey,
                "synthetic".into(),
            )),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    let mut request = session_request(SESSION);
    request.model = "anthropic:strict-model".into();
    let preview = provider.build_request_body(&request).unwrap();
    let result = anthropic
        .complete_simple(
            ChatModelRecord::new("anthropic", anthropic_model),
            request,
            SimpleOptions::default(),
        )
        .await
        .unwrap();
    assert!(result.diagnostics.is_empty());
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 2);
    let body: serde_json::Value = serde_json::from_slice(&sent[1].body).unwrap();
    assert_eq!(body["tools"][0]["name"], "prefer");
    assert!(body["tools"][0].get("strict").is_none());
    assert_eq!(body["tools"][1]["strict"], true);
    assert_eq!(preview["tools"], body["tools"]);

    anthropic
        .cleanup_session_resources(Some(SESSION))
        .await
        .unwrap();
    let bedrock_model = bedrock.get_model("bedrock", STRICT_MODEL).unwrap();
    let result = bedrock
        .complete_simple(
            ChatModelRecord::new("bedrock", bedrock_model),
            session_request(SESSION),
            SimpleOptions::default(),
        )
        .await
        .unwrap();
    assert!(result.diagnostics.is_empty());
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 3);
    assert_bedrock_tools(&serde_json::from_slice(&sent[2].body).unwrap(), true);
}
