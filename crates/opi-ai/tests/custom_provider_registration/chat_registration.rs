//! Custom Chat API identity and the distinction between routes and model lookup.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use opi_ai::auth::AuthProvenanceSource;
use opi_ai::models::ChatModelRecord;
use opi_ai::types::ApiId;
use opi_ai::{ApiKind, Models, SimpleOptions, WireApi};

use super::fixtures::{
    EchoChatApi, EchoOptions, Observed, TypedChatApi, assistant_text, counting_resolver,
    custom_model, custom_provider, echo_record_info, models_request, observed_call,
};

#[test]
fn chat_registration_preserves_arbitrary_exact_api_ids_without_auth() {
    for id in ["normal", "", " \t", "api/β\0id"] {
        let mut models = Models::new();
        let resolver = counting_resolver();
        let observed: Observed = Arc::default();
        let handle = models
            .register_chat_api(
                Arc::new(EchoChatApi {
                    api: ApiId::new(id),
                    provider_id: "custom".into(),
                    record: echo_record_info(2_048),
                    text: "registered".into(),
                    observed: observed.clone(),
                }),
                resolver.clone(),
                AuthProvenanceSource::Static,
            )
            .expect("ApiId has no nonempty or whitespace grammar");
        assert_eq!(handle.api_id().as_str(), id);
        assert!(matches!(
            models.register_chat_api(
                Arc::new(TypedChatApi {
                    api: ApiId::new(id),
                    provider_id: " \t".into(),
                    record: echo_record_info(2_048),
                }),
                resolver.clone(),
                AuthProvenanceSource::Static,
            ),
            Err(opi_ai::registry::RegistrationError::EmptyProviderId)
        ));
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
        assert!(observed.lock().unwrap().is_empty());
    }
}

#[test]
fn response_api_replay_distinguishes_legacy_and_exact_custom_labels() {
    for id in ["OpenAi", "", " \t", "api/β\0id"] {
        let exact = ApiKind::Custom(ApiId::new(id));
        let json = serde_json::to_value(&exact).unwrap();
        assert_eq!(json, serde_json::json!({"Custom": id}));
        assert_eq!(serde_json::from_value::<ApiKind>(json).unwrap(), exact);
    }
    for (family, legacy) in [
        (ApiKind::Anthropic, "Anthropic"),
        (ApiKind::OpenAi, "OpenAi"),
        (ApiKind::Google, "Google"),
        (ApiKind::Mistral, "Mistral"),
    ] {
        let json = serde_json::to_value(&family).unwrap();
        assert_eq!(json, legacy);
        assert_eq!(serde_json::from_value::<ApiKind>(json).unwrap(), family);
    }
}

#[tokio::test]
async fn register_chat_api_route_publishes_model_for_prepared_calls() {
    let mut models = Models::new();
    let observed: Observed = Arc::default();
    let resolver = counting_resolver();
    let id = " exact/β ";
    let adapter = EchoChatApi {
        api: ApiId::new(id),
        provider_id: "custom".into(),
        record: echo_record_info(2_048),
        text: "named route".into(),
        observed: observed.clone(),
    };
    let handle = models
        .register_chat_api_route(
            Arc::new(adapter),
            resolver.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    assert_eq!(handle.api_id().as_str(), id);
    assert_eq!(
        models.get_model("custom", "echo-model").unwrap().id,
        "echo-model"
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    let mut request = models_request();
    request.model = "custom:echo-model".into();
    let call = models
        .prepare_call("custom:echo-model", request)
        .await
        .unwrap();
    let stream = opi_ai::stream::ChatStream::new(call.start_attempt().unwrap()).start();
    let message = stream.result().await.unwrap();
    assert_eq!(assistant_text(&message), "named route");
    let call = observed_call(&observed);
    assert_eq!(call.request_model, "custom:echo-model");
    assert_eq!(call.options_label, "simple");
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn models_register_chat_api_keeps_record_out_of_catalog() {
    let mut models = Models::new();
    let observed: Observed = Arc::default();
    let record_info = echo_record_info(2_048);
    let adapter = EchoChatApi {
        api: ApiId::new("custom-chat-v1"),
        provider_id: "custom".into(),
        record: record_info.clone(),
        text: "api response".into(),
        observed: observed.clone(),
    };
    let handle = models
        .register_chat_api(
            Arc::new(adapter),
            counting_resolver(),
            AuthProvenanceSource::Static,
        )
        .unwrap();

    // Exact ApiId identity is preserved on the registration handle.
    assert_eq!(handle.api_id().as_str(), "custom-chat-v1");
    // The custom complete record stays absent from every catalog read.
    assert_eq!(models.get_model("custom", "echo-model"), None);
    assert!(
        models
            .registry()
            .all_models()
            .iter()
            .all(|(provider, _)| *provider != "custom")
    );

    // ... yet it is callable on the registered provider/wire.
    let record = ChatModelRecord::new("custom", record_info);
    let message = models
        .complete(
            record,
            models_request(),
            handle.options(EchoOptions {
                label: "native".into(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(assistant_text(&message), "api response");
    let call = observed_call(&observed);
    assert_eq!(call.request_model, "custom:echo-model");
    assert_eq!(call.options_label, "native");
    assert_eq!(call.auth_secret, "resolver-secret");
}

#[tokio::test]
async fn exact_api_dispatch_keeps_sibling_models_and_requires_matching_native_options() {
    let mut models = Models::new();
    let observed: Observed = Arc::default();
    let resolver = counting_resolver();
    let adapter = |api: &str, id: &str, reply: &str| {
        let mut record = echo_record_info(2_048);
        record.id = id.into();
        Arc::new(EchoChatApi {
            api: ApiId::new(api),
            provider_id: "custom".into(),
            record,
            text: reply.into(),
            observed: observed.clone(),
        })
    };
    let empty = models
        .register_chat_api_route(
            adapter("", "empty", "empty reply"),
            resolver.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    let space = models
        .register_chat_api_route(
            adapter(" ", "space", "space reply"),
            resolver.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    let info = models.get_model("custom", "empty").unwrap();
    assert_eq!(info.api_id(), Some(empty.api_id()));
    let record = ChatModelRecord::new("custom", info.clone());
    let message = models
        .complete_simple(record.clone(), models_request(), SimpleOptions::default())
        .await
        .unwrap();
    assert_eq!(assistant_text(&message), "empty reply");

    let err = models
        .complete(
            record.clone(),
            models_request(),
            space.options(EchoOptions {
                label: "test".into(),
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err.cause(),
        opi_ai::provider::ProviderError::Config(_)
    ));
    assert!(err.cause().to_string().contains("do not match the record"));
    assert_eq!(err.message().api, ApiKind::Custom(ApiId::new("")));
    let missing = ChatModelRecord::new("custom", info.with_api_id(ApiId::new("  ")));
    let err = models
        .complete_simple(missing, models_request(), SimpleOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(
        err.cause(),
        opi_ai::provider::ProviderError::Config(_)
    ));
    assert_eq!(err.message().api, ApiKind::Custom(ApiId::new("  ")));
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
    assert_eq!(observed.lock().unwrap().len(), 1);

    models
        .register_chat_api(
            adapter("", "empty", "hidden reply"),
            resolver.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    assert!(models.get_model("custom", "empty").is_none());
    assert_eq!(
        models.get_model("custom", "space").unwrap().api_id(),
        Some(space.api_id())
    );
    let message = models
        .complete_simple(record, models_request(), SimpleOptions::default())
        .await
        .unwrap();
    assert_eq!(assistant_text(&message), "hidden reply");
}

#[tokio::test]
async fn models_get_model_returns_owned_record_with_exact_wire() {
    let mut models = Models::new();
    let provider = custom_provider("owned", vec![custom_model("owned-model", "Owned Model")]);
    models
        .register_route(
            provider,
            counting_resolver(),
            AuthProvenanceSource::Static,
            opi_ai::CompatMetadata::default(),
        )
        .unwrap();

    let owned = models
        .get_model("owned", "owned-model")
        .expect("catalog record");
    assert_eq!(owned.id, "owned-model");
    assert_eq!(owned.wire_api, WireApi::OpenAiCompletions);
    assert_eq!(models.get_model("owned", "missing"), None);
    assert_eq!(models.get_model("missing", "owned-model"), None);
}
