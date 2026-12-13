use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use opi_ai::AwsSigV4Credentials;
use opi_ai::auth::AuthScheme;
use opi_ai::http::HttpClient;
use opi_ai::provider::{ModelInfo, Provider};
use opi_ai::providers::bedrock::BedrockProvider;
use opi_ai::retry::smithy::SmithyRetryConfig;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

#[path = "../../support/bedrock_frames.rs"]
mod bedrock_frames;
use bedrock_frames::frame;

pub(super) const CASES: &[&str] = &[
    "success",
    "endpoint_prefix",
    "validation",
    "retry",
    "cut",
    "cut_alternate_id",
    "cut_oversize_id",
    "stream_error",
    "error_after_stop",
    "header_error",
    "indexed_blocks",
    "metrics_tail",
    "wrong_role",
];

pub(super) fn provider(base: &str, client: Arc<HttpClient>, model: ModelInfo) -> Box<dyn Provider> {
    Box::new(
        BedrockProvider::new(Some(base.to_owned()), client)
            .with_models(vec![model])
            .with_retry_config(SmithyRetryConfig {
                max_attempts: 2,
                ..Default::default()
            }),
    )
}

pub(super) fn auth() -> AuthScheme {
    AuthScheme::AwsSigV4(
        AwsSigV4Credentials::new(
            "FIXTURESCOPEDKEY".into(),
            "fixture-scoped-secret".into(),
            "us-west-2",
        )
        .with_session_token(Some("fixture-scoped-session".into())),
    )
}

pub(super) fn stable_authorization(value: &str) -> String {
    if let Some(value) = value.strip_prefix("AWS4-HMAC-SHA256 Credential=") {
        let credential = value.split(',').next().unwrap();
        let (key, scope) = credential.split_once('/').unwrap();
        let (_, region_service) = scope.split_once('/').unwrap();
        format!("SigV4 {key}/{region_service}")
    } else {
        value.to_owned()
    }
}

pub(super) fn stream_response(case: &str) -> ResponseTemplate {
    let mut body = Vec::new();
    let mut events = vec![
        ("messageStart", json!({"role": "assistant"})),
        (
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"text": "Hello"}}),
        ),
        ("contentBlockStop", json!({"contentBlockIndex": 0})),
        ("messageStop", json!({"stopReason": "end_turn"})),
        (
            "metadata",
            json!({
                "usage": {"inputTokens": 17, "outputTokens": 4, "cacheReadInputTokens": 5,
                          "cacheWriteInputTokens": 2, "totalTokens": 29}, "metrics": {"latencyMs": 8},
            }),
        ),
    ];
    let count = match case {
        "wrong_role" => 1,
        "cut" | "cut_alternate_id" | "cut_oversize_id" | "stream_error" | "header_error" => 2,
        "error_after_stop" => 4,
        _ => 5,
    };
    events.truncate(count);
    match case {
        "wrong_role" => events[0].1["role"] = "user".into(),
        "metrics_tail" => events.push(("metadata", json!({"metrics": {"latencyMs": 9}}))),
        "indexed_blocks" => {
            events.splice(1..3, [
                ("contentBlockDelta", json!({"contentBlockIndex": 15, "delta": {"text": "Hel"}})),
                ("contentBlockDelta", json!({"contentBlockIndex": 9, "delta": {"reasoningContent": {"text": "thought"}}})),
                ("contentBlockDelta", json!({"contentBlockIndex": 15, "delta": {"text": "lo"}})),
                ("contentBlockDelta", json!({"contentBlockIndex": 5, "delta": {}})),
                ("contentBlockStop", json!({"contentBlockIndex": 15})),
                ("contentBlockStop", json!({"contentBlockIndex": 9})),
            ]);
        }
        _ => {}
    }
    for (name, payload) in events {
        frame(
            &mut body,
            &[
                (":message-type", "event"),
                (":event-type", name),
                (":content-type", "application/json"),
            ],
            payload,
        );
    }
    if case == "header_error" {
        frame(
            &mut body,
            &[
                (":message-type", "error"),
                (":error-code", "FixtureTransportException"),
                (":error-message", "fixture-only stream metadata"),
            ],
            json!({}),
        );
    } else if matches!(case, "stream_error" | "error_after_stop") {
        frame(
            &mut body,
            &[
                (":message-type", "exception"),
                (":exception-type", "modelStreamErrorException"),
                (":content-type", "application/json"),
            ],
            json!({"message": "fixture-only stream metadata", "originalStatusCode": 424}),
        );
    }
    let ok = ResponseTemplate::new(200)
        .insert_header("x-wire-fixture", "accepted")
        .set_body_raw(body, "application/vnd.amazon.eventstream");
    match case {
        "cut_alternate_id" => ok
            .insert_header("x-amzn-request-id", "fixture-request-alternate")
            .insert_header("x-amz-request-id", "fixture-request-lower-priority"),
        "cut_oversize_id" => ok
            .insert_header("x-amzn-requestid", "R".repeat(201))
            .insert_header("x-amzn-request-id", "fixture-request-lower-priority"),
        _ => ok.insert_header("x-amzn-requestid", "fixture-request"),
    }
}

pub(super) async fn mount(server: &MockServer, case: &str) {
    let ok = stream_response(case);
    let hits = Arc::new(AtomicUsize::new(0));
    let validation = case == "validation";
    let retry = case == "retry";
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let first = hits.fetch_add(1, Ordering::SeqCst) == 0;
            let failure = if validation {
                Some((400, "ValidationException"))
            } else if retry && first {
                Some((503, "ServiceUnavailableException"))
            } else {
                None
            };
            if let Some((status, name)) = failure {
                return ResponseTemplate::new(status)
                    .insert_header("x-amzn-errortype", name)
                    .insert_header("x-amzn-requestid", "fixture-request")
                    .insert_header("x-wire-fixture", "rejected")
                    .set_body_json(json!({"message": "controlled AWS rejection"}));
            }
            ok.clone()
        })
        .mount(server)
        .await;
}

pub(super) fn check(case: &str, run: &Value) -> Vec<String> {
    let call = &run["call"];
    let statuses: Vec<_> = call["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row[0] == "response")
        .map(|row| row[1].as_u64().unwrap())
        .collect();
    let expected = match case {
        "validation" => vec![400],
        "retry" => vec![503, 200],
        _ => vec![200],
    };
    let success = matches!(
        case,
        "success" | "endpoint_prefix" | "retry" | "indexed_blocks" | "metrics_tail"
    );
    let expected_text = if matches!(case, "validation" | "wrong_role") {
        ""
    } else {
        "Hello"
    };
    let mut failures = Vec::new();
    if statuses != expected || run["requests"].as_array().unwrap().len() != expected.len() {
        failures.push(format!(
            "{case}: unexpected response statuses {statuses:?} or request count"
        ));
    }
    if call["result"]["stop"] != if success { "stop" } else { "error" }
        || call["result"]["text"] != expected_text
    {
        failures.push(format!("{case}: wrong terminal {}", call["result"]));
    }
    if success && call["result"]["usage"][2] != 29 {
        failures.push(format!("{case}: missing wire total"));
    }
    if case == "indexed_blocks" && call["result"]["thinking"] != json!(["thought"]) {
        failures.push(format!("{case}: reasoning was assigned to the wrong index"));
    }
    if case == "endpoint_prefix" {
        let request = &run["requests"][0];
        if request["path"]
            != "/fixture/model/arn%3Aaws%3Abedrock%3Aus-west-2%3A123456789012%3Ainference-profile%2Ffixture%3A1/converse-stream"
            || !request["query"].is_null()
            || request["host_matches_peer"] != true
        {
            failures.push(format!(
                "{case}: wrong authority, scope or operation {request}"
            ));
        }
    }
    if matches!(case, "stream_error" | "error_after_stop" | "header_error")
        && call["result"]["diagnostics"][0]["kind"] != "bedrock_stream_error"
    {
        failures.push(format!("{case}: missing Smithy frame diagnostic"));
    }
    let request_id = call["result"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["kind"] == "bedrock_response_failure" && entry["reason"] == "request_id"
        })
        .and_then(|entry| entry["detail"].as_str());
    let expected_id = match case {
        "cut_oversize_id" => None,
        "cut_alternate_id" => Some("fixture-request-alternate"),
        _ => (!success).then_some("fixture-request"),
    };
    if request_id != expected_id {
        failures.push(format!(
            "{case}: wrong Bedrock failure request ID {request_id:?}"
        ));
    }
    failures
}
