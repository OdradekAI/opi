#[test]
fn provider_mistral_protocol_source_is_constructible() {
    use opi_ai::api::mistral::{MistralConversationsChatApi, MistralOptions, MistralToolChoice};
    use opi_ai::providers::mistral::MistralConversationsProvider;
    use opi_ai::{ModelCapabilities, ModelInfo, Provider as _, WireApi};

    let _ = opi_ai::providers::mistral::mistral_provider(None);
    let model = ModelInfo::new(
        "model",
        "Model",
        WireApi::MistralConversations,
        ModelCapabilities::new(4096, 1024),
    );
    let provider = MistralConversationsProvider::new(None).with_models(vec![model.clone()]);
    assert_eq!(provider.models(), std::slice::from_ref(&model));
    let _ = MistralConversationsChatApi::new(provider, model).unwrap();
    let _ = MistralOptions::native(Some(MistralToolChoice::Any), None, None);
}
