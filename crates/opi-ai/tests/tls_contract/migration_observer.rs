//! Fresh-process SDK observer for the Pi 1.6.1 TLS migration replay.

use std::{
    env, fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::StreamExt;
use opi_ai::{
    ChatModelRecord, Models, SimpleOptions,
    auth::AmbientAuthContext,
    callbacks::RequestCallbacks,
    http::{HttpClient, HttpClientBuildError, HttpClientBuilder, RedirectPolicy, TlsOptions},
    message::{AssistantContent, InputContent, Message, UserMessage},
    provider::CacheRetention,
    providers::collection::{BuiltinOverrides, register_builtin},
    stream::AssistantStreamEvent,
    transcript::{Context, normalize_context},
};
use serde_json::{Value, json};

use super::fixtures::chat_request;

const PROVIDER: &str = "zai-coding-cn";
const MODEL: &str = "glm-5.3-flash";
const LIVE_BASE: &str = "https://open.bigmodel.cn/api/coding/paas/v4";
const PATH: &str = "/api/coding/paas/v4";
const SESSION: &str = "opi-tls-migration";
const PROMPT: &str = "Reply with only the word OK.";

fn client(profile: &str) -> Result<HttpClient, HttpClientBuildError> {
    let builder = HttpClientBuilder::new().redirects(RedirectPolicy::None);
    let options = TlsOptions::new();
    let tls = match profile {
        "default" => return builder.build(),
        "http1" => options.http1_only(),
        "system" => options.use_host_system_roots(),
        "system-http1" => options.use_host_system_roots().http1_only(),
        "extra" => options.with_extra_roots_pem(&read_ca())?,
        "explicit" => options.with_explicit_roots_pem(&read_ca())?,
        _ => panic!("unsupported TLS profile"),
    };
    builder.tls(tls).build()
}

fn read_ca() -> Vec<u8> {
    fs::read(env::var_os("OPI_TLS_MIGRATION_CA").expect("select a CA")).expect("read fixture CA")
}

async fn head_observer() -> Value {
    let mut results = Vec::new();
    for profile in ["default", "http1", "system", "system-http1"] {
        let response = client(profile)
            .expect("HEAD client setup")
            .client()
            .head(format!("{LIVE_BASE}/chat/completions"))
            .timeout(Duration::from_secs(8))
            .send()
            .await;
        let row = match response {
            Ok(response) => json!({
                "profile": profile, "status": response.status().as_u16(),
                "http": format!("{:?}", response.version()),
            }),
            Err(error) => {
                let mut causes = Vec::new();
                let mut cause: Option<&dyn std::error::Error> = Some(&error);
                while let Some(error) = cause {
                    causes.push(error.to_string());
                    cause = error.source();
                }
                json!({"profile":profile, "causes":causes})
            }
        };
        results.push(row);
    }
    json!(results)
}

async fn model_observer(base: &str, profile: &str) -> Value {
    let client = match client(profile) {
        Ok(client) => client,
        Err(HttpClientBuildError::Tls(error)) => {
            return json!({"trace": [], "setup": format!("{error:?}")});
        }
        Err(error) => panic!("HTTP client setup: {error}"),
    };
    let mut overrides = BuiltinOverrides::default();
    if base != LIVE_BASE {
        let url = url::Url::parse(base).expect("fixture endpoint");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.port().is_some());
        assert_eq!(url.path(), PATH);
        assert!(url.username().is_empty() && url.password().is_none());
        assert!(url.query().is_none() && url.fragment().is_none());
        overrides.base_urls.insert(PROVIDER.into(), base.into());
    }
    let mut models = Models::new();
    register_builtin(
        &mut models,
        Arc::new(AmbientAuthContext),
        Arc::new(client),
        &overrides,
    )
    .expect("builtin registration");
    let info = models.get_model(PROVIDER, MODEL).expect("pinned model");
    if base == LIVE_BASE {
        assert_eq!(info.base_url.as_deref(), Some(LIVE_BASE));
    }
    let record = ChatModelRecord::new(PROVIDER, info);
    let mut request = chat_request();
    request.model = format!("{PROVIDER}:{MODEL}");
    request.context = normalize_context(Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: PROMPT.into(),
            }],
            timestamp_ms: 0,
        })],
        tools: Vec::new(),
    })
    .expect("prompt");
    request.cache_retention = CacheRetention::Disabled;
    request.session_id = Some(SESSION.into());
    request.timeout = Some(Duration::from_secs(22));

    let trace = Arc::new(Mutex::new(Vec::new()));
    let payload_trace = trace.clone();
    let response_trace = trace.clone();
    request.callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new(move |payload| {
            payload_trace.lock().unwrap().push(json!({
                "event": "payload",
                "model": payload["model"],
                "stream": payload["stream"],
                "max_tokens": payload["max_tokens"],
            }));
            Ok(None)
        }))
        .with_on_response(Arc::new(move |status, _| {
            response_trace
                .lock()
                .unwrap()
                .push(json!({"event":"response", "status":status}));
            Ok(())
        }));
    let mut call = models.stream_simple(
        record,
        request,
        SimpleOptions {
            max_tokens: Some(96),
            ..SimpleOptions::default()
        },
    );
    while let Some(event) = call.next().await {
        let name = match event {
            Ok(AssistantStreamEvent::Start { .. }) => "start",
            Ok(AssistantStreamEvent::TextStart { .. }) => "text_start",
            Ok(AssistantStreamEvent::TextDelta { .. }) => "text_delta",
            Ok(AssistantStreamEvent::TextEnd { .. }) => "text_end",
            Ok(AssistantStreamEvent::Done { .. }) => "done",
            Ok(_) => "unexpected_event",
            Err(_) => "error",
        };
        trace.lock().unwrap().push(json!({"event":name}));
    }
    let result = call.result_after_cleanup().await;
    let message = result.as_ref().unwrap_or_else(|error| error.message());
    let text: String = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let failure = result
        .as_ref()
        .err()
        .map(|error| format!("{:?}", error.cause().category()));
    let cleanup = models
        .cleanup_session_resources(Some(SESSION))
        .await
        .is_ok();
    json!({
        "trace": *trace.lock().unwrap(), "stop": message.stop_reason.as_str(),
        "expected_text": text.trim() == "OK", "failure": failure, "cleanup": cleanup,
        "response_id": if base != LIVE_BASE { message.response_id.as_deref() } else { None },
    })
}

#[tokio::test]
#[ignore = "opt-in subprocess observer; see the TLS migration replay"]
async fn public_sdk_trust() {
    let profile = env::var("OPI_TLS_MIGRATION_PROFILE").expect("select a TLS profile");
    let row = if profile == "head" {
        head_observer().await
    } else {
        let base = env::var("OPI_TLS_MIGRATION_BASE").expect("select an endpoint");
        tokio::time::timeout(Duration::from_secs(28), model_observer(&base, &profile))
            .await
            .expect("TLS model call deadline")
    };
    println!("TLS_MIGRATION {row}");
}
