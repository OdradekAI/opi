use std::sync::Arc;

use opi_ai::auth::{AuthResolver, AuthScheme, ResolvedAuth};
use opi_ai::credential::BoxAuthFuture;
use opi_ai::http::{HttpClient, HttpClientBuilder, TlsOptions};
use opi_ai::model_info::ModelInfo;
use opi_ai::provider::ProviderError;
use opi_ai::providers::{
    anthropic::AnthropicProvider,
    azure_openai::{AzureCatalogProvider, AzureOpenAIProvider},
    bedrock::BedrockProvider,
    collection::canonical_route,
    gemini::GeminiProvider,
    mistral::MistralConversationsProvider,
    openai::OpenAiChatProvider,
    openai_codex::OpenAiCodexResponsesProvider,
    openai_responses::OpenAiResponsesProvider,
    pi_messages::PiMessagesProvider,
    vertex::VertexProvider,
};
use opi_ai::{
    AuthProvenanceSource, AwsSigV4Credentials, ChatModelRecord, Models, Provider, WireApi,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Route {
    pub(crate) api: String,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) base: String,
    pub(crate) key: String,
    pub(crate) tls_root: Option<std::path::PathBuf>,
}

struct FixtureAuth(ResolvedAuth);

impl AuthResolver for FixtureAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

impl Route {
    pub(crate) fn register(&self) -> (Models, ChatModelRecord) {
        self.register_model(ModelInfo::new(
            &self.model,
            &self.model,
            self.api.parse().unwrap(),
            opi_ai::registry::ModelCapabilities::new(128_000, 4_096),
        ))
    }

    pub(crate) fn register_model(&self, model: ModelInfo) -> (Models, ChatModelRecord) {
        assert!(
            self.base.starts_with("http://127.0.0.1:")
                || self.base.starts_with("https://127.0.0.1:")
        );
        let wire = self.api.parse().unwrap();
        let client = match &self.tls_root {
            Some(path) => {
                let root = std::fs::read(path).unwrap();
                let tls = TlsOptions::new().with_extra_roots_pem(&root).unwrap();
                HttpClientBuilder::new().tls(tls).build().unwrap()
            }
            None => HttpClient::new(),
        };
        let client = Arc::new(client);
        let base = Some(self.base.clone());
        let records = vec![model.clone()];
        let provider: Box<dyn Provider> = match wire {
            WireApi::OpenAiCompletions if self.provider == "azure" => Box::new(
                AzureCatalogProvider::new(
                    base,
                    Some("v1".into()),
                    Arc::new(opi_ai::AmbientAuthContext),
                    client,
                )
                .unwrap(),
            ),
            WireApi::OpenAiCompletions => Box::new(OpenAiChatProvider::for_route(
                base,
                self.provider.clone(),
                Default::default(),
                records,
                client,
            )),
            WireApi::OpenAiResponses => Box::new(OpenAiResponsesProvider::for_route(
                base,
                self.provider.clone(),
                Default::default(),
                records,
                client,
            )),
            WireApi::AzureOpenAiResponses => Box::new(
                AzureOpenAIProvider::for_records(base, records, Some("v1".into()))
                    .unwrap()
                    .with_client(client),
            ),
            WireApi::AnthropicMessages => Box::new(AnthropicProvider::for_route(
                self.provider.clone(),
                records,
                base,
                Default::default(),
                client,
                false,
            )),
            WireApi::OpenAiCodexResponses => {
                Box::new(OpenAiCodexResponsesProvider::new(base, records, client))
            }
            WireApi::MistralConversations => {
                Box::new(MistralConversationsProvider::new(base).with_models(records))
            }
            WireApi::PiMessages => Box::new(PiMessagesProvider::new(base).with_models(records)),
            WireApi::GoogleGenerativeAi => {
                Box::new(GeminiProvider::with_client(base, client).with_models(records))
            }
            WireApi::GoogleVertex => Box::new(
                VertexProvider::express(base)
                    .with_client(client)
                    .with_models(records),
            ),
            WireApi::BedrockConverseStream => {
                Box::new(BedrockProvider::new(base, client).with_models(records))
            }
            _ => panic!("unconfigured Q05 chat API {wire:?}"),
        };
        let scheme = match wire {
            WireApi::AnthropicMessages
            | WireApi::AzureOpenAiResponses
            | WireApi::GoogleGenerativeAi
            | WireApi::GoogleVertex => AuthScheme::ApiKey,
            WireApi::BedrockConverseStream => AuthScheme::AwsSigV4(
                AwsSigV4Credentials::new(
                    "Q05FIXTUREACCESS".into(),
                    "q05-fixture-secret".into(),
                    "us-west-2",
                )
                .with_session_token(Some("q05-fixture-session".into())),
            ),
            _ => AuthScheme::Bearer,
        };
        let provider = if provider.id() == self.provider {
            provider
        } else {
            canonical_route(&self.provider, vec![model.clone()], provider)
        };
        let mut models = Models::new();
        models
            .register_route(
                provider,
                Arc::new(FixtureAuth(ResolvedAuth {
                    scheme,
                    secret: self.key.clone().into(),
                    account_id: (wire == WireApi::OpenAiCodexResponses).then(|| "acct-q05".into()),
                    env: Default::default(),
                    base_url: None,
                    provenance: Default::default(),
                })),
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
        (models, ChatModelRecord::new(&self.provider, model))
    }
}
