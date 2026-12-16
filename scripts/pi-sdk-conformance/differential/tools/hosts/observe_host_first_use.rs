//! Native release consumer. Its dependencies and calls all use the public SDK.
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Stream, StreamExt, future::join_all};
use opi_ai::api::anthropic::{AnthropicMessagesChatApi, AnthropicMessagesOptions};
use opi_ai::api::bedrock::{BedrockConverseStreamChatApi, BedrockOptions};
use opi_ai::auth::oauth::anthropic::{ANTHROPIC_CLIENT_ID, AnthropicOAuthProvider};
use opi_ai::auth::{
    AuthResolver, AuthScheme, AwsSigV4Credentials, BoxAuthFuture, ChatAuthOptions, OAuthCredential,
    ResolvedAuth, StaticAuthResolver,
};
use opi_ai::credential::CredentialStore;
use opi_ai::http::{HttpClientBuilder, ProxyConfig};
use opi_ai::message::AssistantMessage;
use opi_ai::model_info::{ModelCapabilities, ModelInfo};
use opi_ai::models::{ChatCall, CompatMetadata};
use opi_ai::mutation::InMemoryCredentialStore;
use opi_ai::provider::{CacheRetention, ProviderError, ProviderErrorSummary, Request};
use opi_ai::providers::{anthropic::AnthropicProvider, bedrock::BedrockProvider};
use opi_ai::retry::{AcquisitionPolicy, smithy::SmithyRetryConfig};
use opi_ai::stream::{AssistantStreamEvent, CallFailure, ChatStream};
use opi_ai::{
    AuthProvenanceSource, ChatModelRecord, Models, RequestCallbacks, SimpleOptions, WireApi,
};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

#[path = "../../../../../crates/opi-ai/tests/external_sdk/chat_requests.rs"]
mod chat_requests;
use chat_requests::{message_text, user_request};

const KEY: &str = "fixture-anthropic-key";
const WAIT: Duration = Duration::from_secs(12);

struct Hold {
    entered: Barrier,
    release: CancellationToken,
}

struct FixtureAuth {
    auth: StaticAuthResolver,
    calls: AtomicUsize,
    hold: Mutex<Option<Arc<Hold>>>,
}

impl AuthResolver for FixtureAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let hold = self.hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                hold.entered.wait().await;
                hold.release.cancelled().await;
                return Err(ProviderError::Config(ProviderErrorSummary::sanitized(
                    "fixture setup failure",
                )));
            }
            self.auth.resolve().await
        })
    }
}

type Trace = Arc<Mutex<Vec<Value>>>;

fn request(model: &str, id: &str, trace: &Trace) -> Request {
    let mut value = user_request(model, &format!("hello {id}"));
    value.timeout = Some(WAIT);
    value.cache_retention = CacheRetention::Disabled;
    value
        .extra_headers
        .push(("x-fixture-case".into(), id.into()));
    value.callbacks = RequestCallbacks::new()
        .with_async_on_payload({
            let trace = trace.clone();
            move |body| {
                let trace = trace.clone();
                async move {
                    trace.lock().unwrap().push(json!("payload"));
                    Ok(Some(body))
                }
            }
        })
        .with_async_on_response({
            let trace = trace.clone();
            move |status, _headers| {
                let trace = trace.clone();
                async move {
                    trace.lock().unwrap().push(json!(["response", status]));
                    Ok(())
                }
            }
        });
    value
}

async fn consume(
    stream: &mut (impl Stream<Item = Result<AssistantStreamEvent, CallFailure>> + Unpin),
    trace: &Trace,
) {
    while let Some(event) = stream.next().await {
        let value = match event {
            Ok(AssistantStreamEvent::Start { .. }) => json!("start"),
            Ok(AssistantStreamEvent::TextStart { .. }) => json!("text_start"),
            Ok(AssistantStreamEvent::TextDelta { delta, .. }) => json!(["text_delta", delta]),
            Ok(AssistantStreamEvent::TextEnd { .. }) => json!("text_end"),
            Ok(AssistantStreamEvent::Done { .. }) => json!("done"),
            Err(_) => json!("error"),
            Ok(other) => panic!("unexpected stream event: {other:?}"),
        };
        trace.lock().unwrap().push(value);
    }
}

fn finish(id: &str, trace: &Trace, result: Result<AssistantMessage, CallFailure>) -> Value {
    let (message, error) = match result {
        Ok(message) => (message, None),
        Err(error) => {
            let (message, cause) = error.into_parts();
            let detail = cause.to_string();
            let error = match cause {
                ProviderError::Cancelled => "aborted",
                _ if detail.contains("fixture setup failure") => "setup",
                _ if detail.contains("503") => "http",
                _ => &detail,
            };
            (message, Some(error.to_owned()))
        }
    };
    json!({"id":id, "trace":*trace.lock().unwrap(), "stop":message.stop_reason,
           "text":message_text(&message), "error":error})
}

async fn run_call(
    id: String,
    mut stream: ChatCall,
    trace: Trace,
    completed: Option<Arc<Notify>>,
) -> Value {
    consume(&mut stream, &trace).await;
    let row = finish(&id, &trace, stream.result_after_cleanup().await);
    if let Some(completed) = completed {
        completed.notify_one();
    }
    row
}

async fn retry(
    models: &Models,
    spec: &str,
    mut request: Request,
    id: &str,
    trace: &Trace,
) -> Value {
    request.model = spec.to_owned();
    let prepared = models
        .prepare_simple_call_with_policy(
            spec,
            request,
            SimpleOptions::default(),
            AcquisitionPolicy::with_max_retries(1),
        )
        .await
        .unwrap();
    let mut first = ChatStream::new(prepared.start_attempt().unwrap());
    let intermediate = Trace::default();
    consume(&mut first, &intermediate).await;
    assert!(first.result().await.is_err());
    assert_eq!(*intermediate.lock().unwrap(), [json!("error")]);
    let admission = prepared.retry_admission().expect("retry must be admitted");
    tokio::time::sleep(Duration::from_millis(admission.delay_ms)).await;
    let mut second = ChatStream::new(prepared.start_attempt().unwrap());
    consume(&mut second, trace).await;
    finish(id, trace, second.result().await)
}

async fn waves<O: Default + Send + 'static>(
    models: &Models,
    record: &ChatModelRecord,
    native: opi_ai::api::ChatApiHandle<O>,
    auth: &FixtureAuth,
) -> Vec<Value> {
    let mut steps = Vec::new();
    let mut stages = vec![
        ("pre-cancel", 1),
        ("cold", 8),
        ("http-fail", 2),
        ("next", 2),
    ];
    if record.provider_id() == "anthropic" {
        stages.push(("retry", 2));
    }
    stages.extend([("setup-fail", 8), ("setup-next", 2)]);
    for (stage, count) in stages {
        let cancel = CancellationToken::new();
        let hold = (stage == "setup-fail").then(|| {
            Arc::new(Hold {
                entered: Barrier::new(count + 1),
                release: CancellationToken::new(),
            })
        });
        *auth.hold.lock().unwrap() = hold.clone();
        if stage == "pre-cancel" {
            cancel.cancel();
        }
        let completed = Arc::new(Notify::new());
        let results = join_all((0..count).map(|index| {
            let cancel = cancel.clone();
            let completed = completed.clone();
            let native = &native;
            async move {
                let id = format!("{}/{stage}/{index}", record.provider_id());
                let trace = Trace::default();
                let mut request = request(&record.info().id, &id, &trace);
                if index == 0 {
                    request.cancel = cancel;
                }
                if stage == "retry" {
                    let spec = format!("{}:{}", record.provider_id(), record.info().id);
                    return retry(models, &spec, request, &id, &trace).await;
                }
                let call = if index % 2 == 0 {
                    models.stream_simple(record.clone(), request, SimpleOptions::default())
                } else {
                    models.stream(record.clone(), request, native.options(O::default()))
                };
                run_call(id, call, trace, (index == 0).then_some(completed)).await
            }
        }));
        let check_cancel = async {
            if let Some(hold) = &hold {
                hold.entered.wait().await;
                cancel.cancel();
                // Require the cancelled waiter to settle before releasing its peers.
                completed.notified().await;
                hold.release.cancel();
            }
        };
        let (rows, ()) = tokio::join!(results, check_cancel);
        steps.push(json!({"stage":stage,"calls":auth.calls.load(Ordering::SeqCst),"rows":rows}));
    }
    steps
}

fn fixture_auth(scheme: AuthScheme, key: &str) -> Arc<FixtureAuth> {
    Arc::new(FixtureAuth {
        auth: StaticAuthResolver::new(scheme, key.into()),
        calls: AtomicUsize::new(0),
        hold: Mutex::new(None),
    })
}

fn model(id: &str, protocol: WireApi, peer: &str) -> ModelInfo {
    ModelInfo::new(
        id,
        id,
        protocol,
        ModelCapabilities::new(200_000, 8192).with_streaming(true),
    )
    .with_base_url(peer.to_owned())
}

async fn with_deadline<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(36), future)
        .await
        .expect("fixture did not finish")
}

async fn oauth_wave(models: &Models, count: usize, expected: &str) -> Vec<&'static str> {
    join_all((0..count).map(|_| async {
        match models
            .get_chat_auth_with_options(
                "anthropic",
                None,
                ChatAuthOptions::default(),
                &CancellationToken::new(),
            )
            .await
        {
            Ok(Some(auth)) if auth.auth().secret.expose_secret() == expected => "ready",
            Err(_) => "refresh-failed",
            _ => "unexpected-auth",
        }
    }))
    .await
}

async fn observe_oauth(peer: &str) -> Value {
    let store = Arc::new(InMemoryCredentialStore::new());
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let flow = Arc::new(AnthropicOAuthProvider::new(
        format!("{peer}/never-authorize"),
        format!("{peer}/v1/oauth/token"),
        ANTHROPIC_CLIENT_ID.into(),
        WAIT,
    ));
    models
        .register_oauth_route(
            Box::new(AnthropicProvider::new(Some(peer.to_owned()))),
            flow,
            CompatMetadata::default(),
        )
        .unwrap();
    let put = |refresh: &str, lifetime: i64| {
        let credential = OAuthCredential {
            access: "fixture-saved-oauth".into(),
            refresh: refresh.to_owned().into(),
            expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(lifetime)),
            base_url: None,
            account_id: None,
            client_id: None,
            enterprise_domain: None,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        };
        let store = &store;
        async move { store.write("anthropic", &credential.into()).await }
    };
    put("fixture-saved-refresh", 3600).await.unwrap();
    let configured = models.check_auth("anthropic").await.unwrap().is_some();
    let first = oauth_wave(&models, 8, "fixture-saved-oauth").await;
    let same = oauth_wave(&models, 2, "fixture-saved-oauth").await;
    let fresh = oauth_wave(&models, 2, "fixture-saved-oauth").await;
    put("refresh-first", -60).await.unwrap();
    let refresh_first = oauth_wave(&models, 8, "fixture-refresh-first").await;
    put("refresh-recover", -60).await.unwrap();
    let refresh_recover = oauth_wave(&models, 8, "fixture-refresh-recover").await;
    let warm = oauth_wave(&models, 2, "fixture-refresh-recover").await;
    json!({"configured":configured,"first":first,"same":same,"fresh":fresh,
           "refresh":{"refresh-first":refresh_first,"refresh-recover":refresh_recover,"warm":warm}})
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let peer = std::env::args().nth(1).expect("loopback origin");
    let port = peer
        .strip_prefix("http://127.0.0.1:")
        .expect("loopback origin");
    assert!(port.parse::<u16>().is_ok_and(|port| port != 0));
    let client = Arc::new(
        HttpClientBuilder::new()
            .proxy(ProxyConfig::default())
            .build()
            .unwrap(),
    );
    let mut models = Models::new();
    let anthropic = model("claude-sonnet-4-6", WireApi::AnthropicMessages, &peer);
    let bedrock = model("fixture.model-1", WireApi::BedrockConverseStream, &peer);
    let anth_provider = Arc::new(AnthropicProvider::for_route(
        "anthropic".into(),
        vec![anthropic.clone()],
        Some(peer.clone()),
        Default::default(),
        client.clone(),
        false,
    ));
    let bed_provider = Arc::new(
        BedrockProvider::new(Some(peer.clone()), client.clone())
            .with_models(vec![bedrock.clone()])
            .with_retry_config(SmithyRetryConfig {
                max_attempts: 1,
                ..Default::default()
            }),
    );
    let anth_auth = fixture_auth(AuthScheme::ApiKey, KEY);
    let aws_auth = fixture_auth(
        AuthScheme::AwsSigV4(
            AwsSigV4Credentials::new(
                "FIXTURESCOPEDKEY".into(),
                "fixture-scoped-secret".into(),
                "us-west-2",
            )
            .with_session_token(Some("fixture-scoped-session".into())),
        ),
        "",
    );
    let anth_handle = models
        .register_chat_api_route::<AnthropicMessagesOptions>(
            Arc::new(
                AnthropicMessagesChatApi::new(anth_provider.clone(), anthropic.clone()).unwrap(),
            ),
            anth_auth.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    let bed_handle = models
        .register_chat_api_route::<BedrockOptions>(
            Arc::new(
                BedrockConverseStreamChatApi::new(bed_provider.clone(), bedrock.clone()).unwrap(),
            ),
            aws_auth.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    let anth_record = ChatModelRecord::new("anthropic", anthropic);
    let bed_record = ChatModelRecord::new("bedrock", bedrock);
    let before = [
        anth_auth.calls.load(Ordering::SeqCst),
        aws_auth.calls.load(Ordering::SeqCst),
    ];
    let anthropic = with_deadline(waves(&models, &anth_record, anth_handle, &anth_auth)).await;
    let bedrock = with_deadline(waves(&models, &bed_record, bed_handle, &aws_auth)).await;
    let oauth = with_deadline(observe_oauth(&peer)).await;
    let shared_http = Arc::ptr_eq(anth_provider.http_client(), &client)
        && Arc::ptr_eq(bed_provider.http_client(), &client);
    println!(
        "{}",
        json!({"before":before, "anthropic":anthropic, "bedrock":bedrock,
        "shared_http":shared_http,"oauth":oauth})
    );
}
