use std::error::Error;
use std::io::{self, Write};

use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, Request};
use opi_ai::stream::StopReason;
use opi_ai::{ChatModelRecord, Models, SimpleOptions, transcript};
use serde_json::json;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[cfg(feature = "full")]
const PROFILE: &str = "full";
#[cfg(all(feature = "single", not(feature = "full")))]
const PROFILE: &str = "single";
#[cfg(not(any(feature = "single", feature = "full")))]
const PROFILE: &str = "minimum";

#[cfg(not(any(feature = "single", feature = "full")))]
fn register(models: &mut Models, _base: &str, _catalog: &str, text: &str) -> Result<&'static str> {
    use opi_ai::test_support::faux::{
        FauxOptions, FauxProvider, faux_assistant_message, faux_text,
    };

    let faux = FauxProvider::new(FauxOptions {
        api: Some(opi_ai::ApiId::new("faux")),
        token_size: (Some(8), Some(8)),
        ..Default::default()
    });
    faux.set_responses([faux_assistant_message([faux_text(text)]).into()]);
    faux.register(models)?;
    Ok("faux")
}

#[cfg(all(feature = "single", not(feature = "full")))]
fn register(models: &mut Models, base: &str, catalog: &str, _text: &str) -> Result<&'static str> {
    use std::sync::Arc;

    use opi_ai::catalog::CatalogModel;
    use opi_ai::http::HttpClient;
    use opi_ai::providers::anthropic::AnthropicProvider;
    use opi_ai::{AuthProvenanceSource, AuthScheme, StaticAuthResolver};

    let rows: Vec<serde_json::Value> = serde_json::from_reader(std::fs::File::open(catalog)?)?;
    let records = rows
        .iter()
        .map(|row| {
            CatalogModel::parse("anthropic", row)?
                .to_chat_model_info()
                .map(|model| model.with_base_url(base))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let route = AnthropicProvider::for_route(
        "anthropic".into(),
        records,
        Some(base.to_owned()),
        Default::default(),
        Arc::new(HttpClient::new()),
        false,
    );
    let auth = StaticAuthResolver::new(
        AuthScheme::ApiKey,
        std::env::var("ANTHROPIC_API_KEY")?.into(),
    );
    models.register_route(
        Box::new(route),
        Arc::new(auth),
        AuthProvenanceSource::Static,
        Default::default(),
    )?;
    Ok("anthropic")
}

#[cfg(feature = "full")]
fn register(models: &mut Models, base: &str, _catalog: &str, _text: &str) -> Result<&'static str> {
    use std::sync::Arc;

    use opi_ai::AmbientAuthContext;
    use opi_ai::http::HttpClient;
    use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};

    let context = Arc::new(AmbientAuthContext);
    models.set_auth_context(context.clone());
    register_builtin(
        models,
        context,
        Arc::new(HttpClient::new()),
        &BuiltinOverrides {
            base_urls: [("anthropic".into(), base.to_owned())].into(),
            ..Default::default()
        },
    )?;
    Ok("anthropic")
}

async fn observe() -> Result<()> {
    let [base, catalog, model_id, prompt, text, limit]: [String; 6] = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "expected local URL, catalog, model, prompt, reply, and output limit")?;
    if !base.starts_with("http://127.0.0.1:") {
        return Err("cold start must use a loopback peer".into());
    }
    let limit = limit.parse()?;
    let mut models = Models::new();
    let provider = register(&mut models, &base, &catalog, &text)?;
    let model = models
        .get_model(provider, &model_id)
        .ok_or("model missing")?;
    let record = ChatModelRecord::new(provider, model);
    let request = Request {
        projection: Default::default(),
        transport: Default::default(),
        model: format!("{provider}:{model_id}"),
        context: transcript::normalize_context(transcript::Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text { text: prompt }],
                timestamp_ms: 0,
            })],
            tools: vec![],
        })?,
        max_tokens: Some(limit),
        temperature: None,
        sampling_params: Default::default(),
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: CacheRetention::Disabled,
        session_id: None,
        callbacks: Default::default(),
        telemetry_context: None,
    };
    let result = models
        .complete_simple(
            record,
            request,
            SimpleOptions {
                max_tokens: Some(limit),
                ..Default::default()
            },
        )
        .await
        .map_err(|failure| failure.into_parts().1)?;
    let [AssistantContent::Text { text: reply, .. }] = result.content.as_slice() else {
        return Err("expected one text block".into());
    };
    if reply != &text || result.stop_reason != StopReason::Stop || result.error_message.is_some() {
        return Err("unexpected first completion".into());
    }
    let usage = result.usage;
    let mut providers = models.provider_ids();
    providers.sort_unstable();
    let api = match (result.wire, &result.api) {
        (Some(wire), _) => wire.as_str(),
        (None, opi_ai::ApiKind::Custom(id)) => id.as_str(),
        _ => return Err("first completion has no wire identity".into()),
    };
    let line = json!({
        "configuration": PROFILE,
        "release": !cfg!(debug_assertions),
        "providers": providers,
        "reply": {
            "api": api,
            "model": result.model,
            "provider": result.provider,
            "stop": result.stop_reason.as_str(),
            "text": reply,
            "raw_stop": result.raw_stop_reason,
            "response_id": result.response_id,
            "usage": [usage.input_tokens, usage.output_tokens, usage.cache_read_tokens,
                      usage.cache_write_tokens, usage.total_tokens],
            "cost": [usage.cost.input_cost, usage.cost.output_cost, usage.cost.cache_read_cost,
                     usage.cost.cache_write_cost, usage.cost.total],
        }
    });
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

fn main() -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(observe())
}
