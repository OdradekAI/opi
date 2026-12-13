//! Public Rust counterparts to the Pi legacy call forms.
use std::sync::atomic::{AtomicUsize, Ordering};

use opi_ai::api::anthropic::{
    AnthropicMessagesChatApi, AnthropicMessagesOptions, AnthropicToolChoice,
};
use opi_ai::api::bedrock::{BedrockConverseStreamChatApi, BedrockOptions, BedrockToolChoice};
use opi_ai::auth::{AuthResolver, AuthScheme, AwsSigV4Credentials, ResolvedAuth};
use opi_ai::provider::{ModelInfo, ProviderError};
use opi_ai::providers::{anthropic::AnthropicProvider, bedrock::BedrockProvider};
use opi_ai::retry::smithy::SmithyRetryConfig;
use opi_ai::stream::CallFailure;
use opi_ai::{ApiId, BoxAuthFuture, ChatApiHandle, ChatCall, NativeOptions};

use super::*;

struct Resolver {
    auth: ResolvedAuth,
    calls: AtomicUsize,
}

impl AuthResolver for Resolver {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(self.auth.clone()) })
    }
}

fn credentials(env: &BTreeMap<String, String>, bedrock: bool, injected: bool) -> ResolvedAuth {
    if bedrock {
        let access = if injected {
            "INJECTED_AWS_ACCESS_KEY_ID"
        } else {
            "AWS_ACCESS_KEY_ID"
        };
        return ResolvedAuth::aws_sigv4(
            AwsSigV4Credentials::new(
                env[access].clone().into(),
                env["AWS_SECRET_ACCESS_KEY"].clone().into(),
                &env["AWS_REGION"],
            )
            .with_session_token(Some(env["AWS_SESSION_TOKEN"].clone().into())),
            Default::default(),
        );
    }
    let key = if injected {
        "INJECTED_ANTHROPIC_API_KEY"
    } else {
        "ANTHROPIC_API_KEY"
    };
    ResolvedAuth {
        scheme: AuthScheme::ApiKey,
        secret: env[key].clone().into(),
        base_url: None,
        account_id: None,
        env: Default::default(),
        provenance: Default::default(),
    }
}

enum Options {
    Anthropic(NativeOptions<AnthropicMessagesOptions>),
    Bedrock(NativeOptions<BedrockOptions>),
}

fn register(
    models: &mut Models,
    resolver: Arc<Resolver>,
    id: &str,
    exemplar: ModelInfo,
    origin: &str,
    client: &Arc<HttpClient>,
    native_options: bool,
) -> Options {
    let source = opi_ai::AuthProvenanceSource::Static;
    if id == "bedrock" {
        let profile = BedrockProvider::new(Some(origin.into()), client.clone()).with_retry_config(
            SmithyRetryConfig {
                max_attempts: 2,
                smithy_2026: true,
                ..Default::default()
            },
        );
        let adapter = BedrockConverseStreamChatApi::new(Arc::new(profile), exemplar).unwrap();
        let handle: ChatApiHandle<BedrockOptions> = models
            .register_chat_api_route(Arc::new(adapter), resolver, source)
            .unwrap();
        let mut options = BedrockOptions::default();
        if native_options {
            options.tool_choice = Some(BedrockToolChoice::Auto);
            options
                .request_metadata
                .insert("fixture".into(), "native".into());
        }
        Options::Bedrock(handle.options(options))
    } else {
        let profile = AnthropicProvider::with_client(Some(origin.into()), client.clone());
        let adapter = AnthropicMessagesChatApi::new(Arc::new(profile), exemplar).unwrap();
        let handle = models
            .register_chat_api_route(Arc::new(adapter), resolver, source)
            .unwrap();
        let mut options = AnthropicMessagesOptions::default();
        if native_options {
            options.tool_choice = Some(AnthropicToolChoice::Auto);
        }
        Options::Anthropic(handle.options(options))
    }
}

async fn read_stream(
    mut call: ChatCall,
    trace: &Trace,
    token: &CancellationToken,
    step: &Value,
) -> Result<AssistantMessage, CallFailure> {
    while let Some(item) = call.next().await {
        stream_event(
            trace,
            item.as_ref().map_or("error", event_name),
            step["effect"] == "abort-body",
            token,
        );
    }
    call.result_after_cleanup().await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn observe(
    catalog: &Arc<Models>,
    env: &BTreeMap<String, String>,
    origin: &str,
    client: &Arc<HttpClient>,
    step: &Value,
    fixture: &Value,
    provider: &str,
    model: &str,
    trace: &Trace,
    secrets: &[&str],
) -> (Value, Vec<&'static str>, Vec<String>, Value) {
    let bedrock = provider == BEDROCK;
    let local_provider = if bedrock { "bedrock" } else { provider };
    let resolver = Arc::new(Resolver {
        auth: credentials(env, bedrock, false),
        calls: AtomicUsize::new(0),
    });
    let exemplar_id = word(&fixture["models"][word(&step["route"])]);
    let mut models = Models::new();
    let chosen_model = catalog
        .get_model(provider, model)
        .unwrap()
        .with_base_url(origin);
    let entry = word(&step["compat"]);
    let native_options = step["options"] == "native";
    let exemplar = if entry == "agent" {
        chosen_model.clone()
    } else {
        catalog
            .get_model(provider, exemplar_id)
            .unwrap()
            .with_base_url(origin)
    };
    let native = register(
        &mut models,
        resolver.clone(),
        local_provider,
        exemplar,
        origin,
        client,
        native_options,
    );
    let models = Arc::new(models);
    if entry == "agent" {
        let (result, history, diagnostics) = run_agent(
            models,
            step,
            fixture,
            format!("{local_provider}:{model}"),
            trace.clone(),
            secrets,
        )
        .await;
        return (
            result,
            history,
            diagnostics,
            json!({"resolverCalls":resolver.calls.load(Ordering::Relaxed),"delivery":"agent"}),
        );
    }

    let token = CancellationToken::new();
    let mut request = sdk_request(
        &models,
        step,
        fixture,
        "deliberate:request-label".into(),
        trace,
        &token,
    );
    let mut simple = SimpleOptions::default();
    if step["options"] == "neutral" {
        request.max_tokens = Some(13);
        request.temperature = Some(0.75);
        simple.max_tokens = Some(41);
        simple.temperature = Some(0.25);
    }
    if native_options {
        request.temperature = Some(0.25);
    }
    if step["omitMax"] == true {
        request.max_tokens = None;
    }
    let mut selected_provider = local_provider;
    let mut chosen_model = chosen_model;
    if step["effect"] == "missing-api" {
        chosen_model = chosen_model.with_api_id(ApiId::new("fixture Missing API"));
    } else if step["effect"] == "missing-provider" {
        selected_provider = "fixture-unregistered";
    } else if step["effect"] == "pre-cancel" {
        cancel(trace, &token);
    }
    let record = ChatModelRecord::new(selected_provider, chosen_model);
    let injected = || credentials(env, bedrock, true);
    let outcome = match entry {
        "simple" => {
            read_stream(
                models.stream_simple(record, request, simple),
                trace,
                &token,
                step,
            )
            .await
        }
        "complete-simple" => models.complete_simple(record, request, simple).await,
        "native" => {
            let call = match native {
                Options::Anthropic(options) => models.stream(record, request, options),
                Options::Bedrock(options) => models.stream(record, request, options),
            };
            read_stream(call, trace, &token, step).await
        }
        "complete-native" => match native {
            Options::Anthropic(options) => models.complete(record, request, options).await,
            Options::Bedrock(options) => models.complete(record, request, options).await,
        },
        "direct" => {
            let call = match native {
                Options::Anthropic(options) => {
                    models.stream_direct(record, request, options, injected())
                }
                Options::Bedrock(options) => {
                    models.stream_direct(record, request, options, injected())
                }
            };
            read_stream(call, trace, &token, step).await
        }
        "complete-direct" => match native {
            Options::Anthropic(options) => {
                models
                    .complete_direct(record, request, options, injected())
                    .await
            }
            Options::Bedrock(options) => {
                models
                    .complete_direct(record, request, options, injected())
                    .await
            }
        },
        _ => panic!("unrecognized compatibility entry {entry}"),
    };
    let delivery = if entry.starts_with("complete-") {
        "result"
    } else {
        "stream"
    };
    let metadata =
        json!({"resolverCalls":resolver.calls.load(Ordering::Relaxed),"delivery":delivery});
    let exposed = format!("{outcome:?}");
    let (message, stop, category) = match &outcome {
        Ok(message) => (message, message.stop_reason.as_str(), None),
        Err(error) => {
            let category = error.cause().category();
            (
                error.message(),
                if category == ProviderErrorCategory::Cancelled {
                    "aborted"
                } else {
                    "error"
                },
                Some(format!("{category:?}")),
            )
        }
    };
    let mut result = terminal(Some(message), stop, &exposed, secrets);
    result["category"] = json!(category);
    result["model"] = json!(message.model);
    result["responseId"] = json!(message.response_id);
    (result, Vec::new(), Vec::new(), metadata)
}
