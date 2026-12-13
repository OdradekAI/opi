//! Login, rediscovery and classification through the public SDK against the paired peer.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use opi_ai::auth::oauth::copilot::{CopilotUrls, GitHubCopilotOAuthProvider, request_base_url};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::catalog::{CatalogOperation, CatalogRecord};
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierQuestion, ClassifierStopReason,
};
use opi_ai::credential::{BoxAuthFuture, CredentialSource, CredentialStoreError};
use opi_ai::http::{HttpClient, HttpClientBuilder};
use opi_ai::models::AuthCheckKind;
use opi_ai::mutation::InMemoryCredentialStore;
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::tls::TlsOptions;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::oauth_tls_fixtures::CERT_CA;
use super::*;

const PROVIDER: &str = "github-copilot";
const LUNA: &str = "gpt-6-luna-decisions";
const MICROSOFT: &str = "microsoft-decision-1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seed {
    access: String,
    refresh: String,
    expires: i64,
    enterprise_url: Option<String>,
    available_model_ids: Option<Vec<String>>,
    available_classifier_model_ids: Option<Vec<String>>,
}

impl From<Seed> for OAuthCredential {
    fn from(seed: Seed) -> Self {
        Self {
            access: seed.access.into(),
            refresh: seed.refresh.into(),
            expires_at: Some(OffsetDateTime::from_unix_timestamp(seed.expires).unwrap()),
            base_url: None,
            account_id: None,
            client_id: None,
            enterprise_domain: seed.enterprise_url,
            available_model_ids: seed.available_model_ids,
            available_classifier_model_ids: seed.available_classifier_model_ids.map(Arc::new),
            scopes: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum Step {
    Observe,
    Login,
    Reopen,
    Classify { id: String },
}

#[derive(Deserialize)]
struct Fixture {
    peer: String,
    domain: String,
    oauth: Option<Seed>,
    key: Option<String>,
    steps: Vec<Step>,
}

fn loopback(value: &str) {
    let parsed = url::Url::parse(value).unwrap();
    assert_eq!(parsed.scheme(), "https");
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert!(parsed.port().is_some());
    assert_eq!(parsed.origin().ascii_serialization(), value);
}

fn collection(peer: &str, store: Arc<dyn CredentialStore>, client: Arc<HttpClient>) -> Models {
    let urls = CopilotUrls {
        device_code_url: format!("{peer}/login/device/code"),
        access_token_url: format!("{peer}/login/oauth/access_token"),
        copilot_token_url: format!("{peer}/copilot_internal/v2/token"),
    };
    let known_chat = opi_ai::catalog::Catalog::builtin()
        .unwrap()
        .models(PROVIDER, CatalogOperation::Chat)
        .unwrap()
        .map(|model| model.id.clone())
        .collect();
    let mut models = Models::new();
    models.set_credential_store(store);
    models.register_oauth_flow(
        PROVIDER,
        Arc::new(GitHubCopilotOAuthProvider::new_with_endpoints(
            urls.clone(),
            Arc::new(move |_| urls.clone()),
            Arc::new(|token, enterprise| {
                let base = request_base_url(Some(token), enterprise);
                loopback(&base);
                base
            }),
            known_chat,
            Duration::from_secs(12),
            client.client().clone(),
        )),
    );
    register_builtin(
        &mut models,
        Arc::new(opi_ai::auth::AmbientAuthContext),
        client,
        &BuiltinOverrides::default(),
    )
    .unwrap();
    models
}

fn identity(record: CatalogRecord) -> String {
    format!("{}:{}", record.operation(), record.id())
}

async fn observe(models: &Models, store: &InMemoryCredentialStore) -> Value {
    let chat: Vec<_> = models
        .get_available(Some(PROVIDER))
        .await
        .unwrap()
        .into_iter()
        .map(|(_, model)| model.id)
        .collect();
    let classifiers: Vec<_> = models
        .get_available_of_type(CatalogOperation::Classifier, Some(PROVIDER))
        .await
        .unwrap()
        .into_iter()
        .map(identity)
        .collect();
    let combined: Vec<_> = models
        .get_all_available(Some(PROVIDER))
        .await
        .unwrap()
        .into_iter()
        .map(identity)
        .collect();
    let source = models
        .check_auth(PROVIDER)
        .await
        .unwrap()
        .map(|check| match check.kind {
            AuthCheckKind::OAuth => "oauth",
            AuthCheckKind::ApiKey => "api_key",
        });
    let stored = match store.read(PROVIDER).await.unwrap() {
        Some(Credential::OAuthToken {
            access,
            refresh,
            expires_at,
            enterprise_domain,
            available_model_ids,
            available_classifier_model_ids,
            ..
        }) => json!({
            "access": access.expose_secret(), "refresh": refresh.expose_secret(),
            "expires": expires_at.unwrap().unix_timestamp(), "enterprise": enterprise_domain,
            "chat": available_model_ids, "classifiers": available_classifier_model_ids.as_deref(),
        }),
        _ => Value::Null,
    };
    let direct = [LUNA, MICROSOFT].map(|id| models.classifier_model(PROVIDER, id).is_ok());
    json!({
        "op": "observe", "source": source, "chat": chat, "classifiers": classifiers,
        "combined": combined, "direct": direct,
        "stored": stored,
    })
}

async fn classify(models: &Models, id: &str) -> Value {
    let record = models.classifier_model(PROVIDER, id).unwrap();
    let context = ClassifierContext {
        state: json!({"fixture": "copilot-account"}),
        questions: [(
            "approved".into(),
            ClassifierQuestion::Bool {
                instructions: "Inspect the fixture".into(),
                true_criteria: "Contains a fixture".into(),
                false_criteria: "Missing".into(),
            },
        )]
        .into(),
        images: None,
    };
    let heads = Arc::new(Mutex::new(Vec::new()));
    let observed = heads.clone();
    let result = models
        .classify(
            record,
            context,
            ClassifierCall {
                callbacks: RequestCallbacks::new().with_async_on_response(move |status, _| {
                    observed.lock().unwrap().push(status);
                    async { Ok(()) }
                }),
                ..Default::default()
            },
        )
        .await;
    let probability = match result.answers.get("approved") {
        Some(ClassifierAnswer::Bool { probability }) => Some(probability),
        _ => None,
    };
    json!({
        "op": "classify", "id": id, "api": result.api, "responseId": result.response_id,
        "terminal": match result.stop_reason {
            ClassifierStopReason::Stop => "stop",
            ClassifierStopReason::Error => "error",
            ClassifierStopReason::Aborted => "aborted",
        },
        "heads": *heads.lock().unwrap(), "probability": probability,
        "error": result.error_message, "typedError": result.error.is_some(),
    })
}

#[tokio::test]
#[ignore = "requires the synthetic HTTPS peer from replay_copilot_catalog.py"]
async fn paired_copilot_catalog() {
    let fixture: Fixture =
        serde_json::from_str(&std::env::var("OPI_TEST_COPILOT_CATALOG").unwrap()).unwrap();
    loopback(&fixture.peer);
    let client = Arc::new(
        HttpClientBuilder::new()
            .tls(
                TlsOptions::new()
                    .with_explicit_roots_pem(CERT_CA.as_bytes())
                    .unwrap(),
            )
            .build()
            .unwrap(),
    );
    let store = Arc::new(InMemoryCredentialStore::new());
    if let Some(seed) = fixture.oauth {
        loopback(&request_base_url(
            Some(&seed.access),
            seed.enterprise_url.as_deref(),
        ));
        let credential = OAuthCredential::from(seed);
        store.write(PROVIDER, &credential.into()).await.unwrap();
    } else if let Some(key) = fixture.key {
        store
            .write(
                PROVIDER,
                &Credential::ApiKey(secrecy::SecretString::from(key).into()),
            )
            .await
            .unwrap();
    }
    let mut models = collection(&fixture.peer, store.clone(), client.clone());
    let mut steps = Vec::new();
    for step in fixture.steps {
        let value = match step {
            Step::Observe => observe(&models, &store).await,
            Step::Login => {
                let presenter = ScriptedPresenter::default();
                presenter
                    .prompt_answers
                    .lock()
                    .unwrap()
                    .push(fixture.domain.clone());
                models
                    .login(PROVIDER, &presenter)
                    .await
                    .expect("Copilot login");
                json!({
                    "op": "login", "device": *presenter.device_codes.lock().unwrap(),
                    "progress": *presenter.progress.lock().unwrap(),
                    "ack": presenter.success_at.lock().unwrap().is_some(),
                })
            }
            Step::Reopen => {
                models = collection(&fixture.peer, store.clone(), client.clone());
                json!({"op": "reopen"})
            }
            Step::Classify { id } => classify(&models, &id).await,
        };
        steps.push(value);
    }
    println!("COPILOT_CATALOG {}", json!(steps));
}

struct SwitchingAccount {
    reads: AtomicUsize,
    entries: [Credential; 2],
}

impl CredentialStore for SwitchingAccount {
    fn read<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        Box::pin(async move {
            assert_eq!(id, PROVIDER);
            let read = self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(Some(self.entries[read.min(1)].clone()))
        })
    }

    fn write<'a>(
        &'a self,
        _: &'a str,
        _: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        panic!("availability must not save credentials")
    }

    fn delete<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        panic!("availability must not remove credentials")
    }

    fn probe<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, CredentialSource> {
        panic!("availability already owns a credential snapshot")
    }
}

#[tokio::test]
async fn aggregate_uses_one_account_snapshot_across_chat_and_classifiers() {
    let accounts = [("gpt-6-luna", LUNA), ("claude-haiku-4.5", MICROSOFT)];
    let store = Arc::new(SwitchingAccount {
        reads: AtomicUsize::new(0),
        entries: accounts.map(|(chat, classifier)| {
            OAuthCredential::from(Seed {
                access: "synthetic".into(),
                refresh: "synthetic".into(),
                expires: 1_700_000_000,
                enterprise_url: None,
                available_model_ids: Some(vec![chat.into()]),
                available_classifier_model_ids: Some(vec![classifier.into()]),
            })
            .into()
        }),
    });
    let models = collection(
        "https://127.0.0.1:1",
        store.clone(),
        Arc::new(HttpClient::new()),
    );
    for (index, (chat, classifier)) in accounts.into_iter().enumerate() {
        let available = models.get_all_available(Some(PROVIDER)).await.unwrap();
        assert_eq!(
            available.iter().map(CatalogRecord::id).collect::<Vec<_>>(),
            [chat, classifier]
        );
        assert_eq!(store.reads.load(Ordering::SeqCst), index + 1);
    }
}
