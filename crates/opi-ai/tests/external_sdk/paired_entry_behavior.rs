//! Consumer-side observations for Pi AI's compatibility and utility entries.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_ai::api::openai_completions::{OpenAiCompletionsChatApi, OpenAiCompletionsOptions};
use opi_ai::auth::oauth::page::{oauth_error_html, oauth_success_html};
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::catalog::CatalogModel;
use opi_ai::http::HttpClient;
use opi_ai::identity::{
    Attribution, ClientAttribution, ClientIdentity, SDK_VERSION, UserAgentMode,
};
use opi_ai::message::{AssistantContent, AssistantMessage};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::retry::classify_whole_call_retry;
use opi_ai::{ChatModelRecord, Models, ProviderHeaders, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

use super::fixtures::{OwnedRecordingContext, message_text, user_request};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    provider: Option<String>,
    entry: Option<String>,
    auth: Option<String>,
    units: Option<Vec<u16>>,
    identity: Option<Value>,
    call_identity: Option<Value>,
    session_id: Option<String>,
    wire: Option<String>,
    model: Option<String>,
    #[serde(default)]
    model_headers: Vec<(String, Option<String>)>,
    #[serde(default)]
    call_headers: Vec<(String, Option<String>)>,
}

fn client_identity(value: Value) -> ClientIdentity {
    let user_agent = value.get("userAgent").map(|mode| match mode.as_str() {
        Some("short") => UserAgentMode::Short,
        Some("detailed") => UserAgentMode::Detailed,
        _ => UserAgentMode::Custom(mode["custom"].as_str().unwrap().into()),
    });
    let attribution = match value.get("attribution") {
        None => Attribution::Inherit,
        Some(Value::Null) => Attribution::Disabled,
        Some(app) => Attribution::App(ClientAttribution {
            name: app["name"].as_str().unwrap().into(),
            url: app["url"].as_str().unwrap().into(),
            categories: app
                .get("categories")
                .map(|list| serde_json::from_value(list.clone()).unwrap())
                .unwrap_or_default(),
        }),
    };
    ClientIdentity {
        user_agent,
        attribution,
        version: value["version"].as_str().map(str::to_owned),
    }
}

fn summary(message: &AssistantMessage) -> Value {
    json!({
        "stop": message.stop_reason.as_str(),
        "responseId": message.response_id,
        "rawStop": message.raw_stop_reason,
        "error": message.error_message,
        "retry": format!("{:?}", classify_whole_call_retry(message)).to_lowercase(),
        "text": message_text(message),
        "reasoning": message.content.iter().filter_map(|block| match block {
            AssistantContent::Thinking { thinking, .. } => Some(thinking.as_str()),
            _ => None,
        }).collect::<String>(),
        "tools": message.content.iter().filter_map(|block| match block {
            AssistantContent::ToolCall { tool_call } => Some(json!({
                "id": tool_call.id,
                "name": tool_call.name,
                "args": serde_json::from_str::<Value>(&tool_call.arguments).unwrap(),
            })),
            _ => None,
        }).collect::<Vec<_>>(),
    })
}

async fn observe(case: Case, models: &mut Models, client: &Arc<HttpClient>, peer: &str) -> Value {
    let input = match case.units {
        Some(units) => match String::from_utf16(&units) {
            Ok(value) => value,
            Err(error) => {
                return json!({"id": case.id, "boundary": "utf16", "error": error.to_string()});
            }
        },
        None => "entry probe".into(),
    };
    let provider = case.provider.as_deref().unwrap_or("openrouter");
    let entry = case.entry.as_deref().unwrap_or("models");
    let model = case.model.as_deref().unwrap_or("gpt-4o-mini");
    let wire = case.wire.as_deref().unwrap_or("openai-completions");
    let base_url = format!("{peer}/{}/v1", case.id);
    let info = CatalogModel::parse(
        provider,
        &json!({
            "type": "chat", "api": wire, "id": model, "name": "Fixture chat",
            "provider": provider, "baseUrl": base_url, "input": ["text"], "reasoning": false,
            "contextWindow": 128000, "maxTokens": 4096,
            "cost": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
            "headers": case.model_headers.iter().cloned().collect::<BTreeMap<_,_>>(),
            "compat": match wire {
                "openai-completions" => json!({"supportsStore":false, "supportsDeveloperRole":false, "maxTokensField":"max_tokens"}),
                "openai-responses" => json!({"supportsMidConvoSystemMessages":false}),
                _ => json!({}),
            },
        }),
    ).unwrap().to_chat_model_info().unwrap();
    let record = ChatModelRecord::new(provider, info.clone());
    let order = Arc::new(Mutex::new(Vec::new()));
    let payload = order.clone();
    let response = order.clone();
    let raw = order.clone();
    let mut request = user_request(model, &input);
    request.session_id = case.session_id;
    request.cache_retention = opi_ai::provider::CacheRetention::Disabled;
    request.callbacks = RequestCallbacks::default()
        .with_on_payload(Arc::new(move |_| {
            payload.lock().unwrap().push("payload");
            Ok(None)
        }))
        .with_on_response(Arc::new(move |_, _| {
            response.lock().unwrap().push("response");
            Ok(())
        }))
        .with_on_raw(Arc::new(move |_| {
            raw.lock().unwrap().push("raw");
            Ok(())
        }))
        .with_chat_headers(case.call_headers);
    if case.auth.as_deref() == Some("explicit") {
        request = request.with_auth_api_key("synthetic-explicit".into());
    }
    if let Some(identity) = case.call_identity {
        request = request.with_client_identity(client_identity(identity));
    }
    models.set_chat_identity(case.identity.map(client_identity));
    let mut native = Models::new();
    let mut call = if entry == "compatNative" || entry == "alias" {
        let route = Arc::new(OpenAiChatProvider::for_route(
            Some(base_url),
            provider.into(),
            ProviderHeaders::default(),
            vec![info.clone()],
            client.clone(),
        ));
        let api = OpenAiCompletionsChatApi::new(route, info).unwrap();
        let handle = native
            .register_chat_api_route(
                Arc::new(api),
                Arc::new(StaticAuthResolver::new(
                    AuthScheme::Bearer,
                    "synthetic-explicit".into(),
                )),
                opi_ai::AuthProvenanceSource::Static,
            )
            .unwrap();
        native.stream(
            record,
            request,
            handle.options(OpenAiCompletionsOptions::default()),
        )
    } else {
        models.stream_simple(record, request, SimpleOptions::default())
    };
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        events.push(match event {
            Ok(event) => serde_json::to_value(event).unwrap()["type"].clone(),
            Err(_) => json!("error"),
        });
    }
    let (result, failure_kind) = match call.result_after_cleanup().await {
        Ok(message) => (summary(&message), None),
        Err(failure) => (
            summary(failure.message()),
            Some(format!("{:?}", failure.cause().category())),
        ),
    };
    json!({"id": case.id, "events": events, "order": *order.lock().unwrap(),
        "result": result, "failureKind": failure_kind})
}

fn identity_observations() -> Value {
    let configured = ClientIdentity {
        user_agent: Some(UserAgentMode::Short),
        attribution: Attribution::App(ClientAttribution {
            name: "fixture".into(),
            url: "https://example.invalid/fixture".into(),
            categories: vec!["cli-agent".into(), "test".into()],
        }),
        version: Some("custom-version".into()),
    };
    let targets = [
        ("openrouter", "https://openrouter.ai/api/v1"),
        ("nvidia", "https://integrate.api.nvidia.com/v1"),
        ("opencode", "https://opencode.ai/zen/v1"),
        ("generic", "https://example.invalid/v1"),
    ]
    .into_iter()
    .map(|(id, url)| {
        (
            id,
            configured
                .attribution_headers("alias", url)
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
        )
    })
    .collect::<BTreeMap<_, _>>();
    let combined = configured.clone().overlay(ClientIdentity {
        attribution: Attribution::Disabled,
        ..Default::default()
    });
    let lookalike =
        configured.attribution_headers("alias", "https://example.invalid/openrouter.ai");
    json!({
        "defaultUserAgent": ClientIdentity::default().user_agent(),
        "combined": {"userAgent":combined.user_agent(), "version":combined.version(),
                     "headers": combined.headers("openrouter", "https://openrouter.ai")},
        "targets":targets, "pathLookalike":lookalike,
    })
}

async fn sleep_observations() -> Value {
    use opi_ai::cancel::sleep_cancel;
    use std::future::poll_fn;
    use std::task::Poll;
    use tokio_util::sync::CancellationToken;

    let token = CancellationToken::new();
    sleep_cancel(2, &token).await.unwrap();
    token.cancel();
    let pre_cancel = sleep_cancel(60_000, &token).await.is_err();

    let token = CancellationToken::new();
    let wait = sleep_cancel(60_000, &token);
    tokio::pin!(wait);
    poll_fn(|cx| {
        assert!(wait.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    token.cancel();
    let mid_cancel = wait.await.is_err();
    json!({"completed":true, "preCancelled":pre_cancel, "midCancelled":mid_cancel})
}

#[tokio::test]
#[ignore = "requires the shared Pi 1.6.1 entry-behavior peer"]
async fn observe_pi_1_6_1_entry_behavior() {
    let fixture = std::fs::read(std::env::var_os("OPI_ENTRY_FIXTURE").unwrap()).unwrap();
    let cases: Vec<Case> =
        serde_json::from_value(serde_json::from_slice::<Value>(&fixture).unwrap()["cases"].clone())
            .unwrap();
    let peer = std::env::var("OPI_ENTRY_PEER").unwrap();
    let origin = url::Url::parse(&peer).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    let client = Arc::new(HttpClient::new());
    let context = OwnedRecordingContext::new(&[
        ("OPENAI_API_KEY", "synthetic-ambient"),
        ("OPENROUTER_API_KEY", "synthetic-ambient"),
        ("NVIDIA_API_KEY", "synthetic-ambient"),
        ("OPENCODE_API_KEY", "synthetic-ambient"),
        ("ANTHROPIC_API_KEY", "synthetic-ambient"),
        ("GEMINI_API_KEY", "synthetic-ambient"),
    ]);
    let mut models = Models::new();
    register_builtin(
        &mut models,
        context,
        client.clone(),
        &BuiltinOverrides::default(),
    )
    .unwrap();
    let mut rows = Vec::new();
    for case in cases {
        rows.push(observe(case, &mut models, &client, &peer).await);
    }
    let inventory = json!({
        "providers": models.provider_ids(),
        "exampleCount": models.get_models(Some("openai")).len(),
        "exampleApi": models.get_model("openai", "gpt-4o-mini").unwrap().wire_api.as_str(),
        "missing": models.get_model("openai", "entry-missing").is_none(),
    });
    println!(
        "ENTRY_BEHAVIOR {}",
        json!({
            "rows": rows, "inventory": inventory, "sleep": sleep_observations().await,
            "version": SDK_VERSION, "identity": identity_observations(),
            "pages": {
                "success": oauth_success_html("登录 <complete> & 'quoted' \"text\""),
                "error": oauth_error_html("登录 <failed> & 'quoted' \"text\"", Some("detail <sample>\nnext line")),
                "emptyDetails": oauth_error_html("no details", Some("")),
            },
        })
    );
}
