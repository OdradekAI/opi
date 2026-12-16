//! Published Models auth lookup, with the same store inputs and refresh peer.

use super::*;
use opi_ai::auth::{AuthEnv, AuthProvenanceSource, ResolvedChatAuth};
use opi_ai::mutation::{CredentialMutationOp, MutationBarrier, MutationReceipt};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::{
    CredentialSource, CredentialStoreError, InMemoryCredentialStore, Models, ModelsError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

const FIXTURE: &str = "crates/opi-ai/tests/data/pi-1.6.1-get-auth.json";
const INPUTS: &str = include_str!("../data/pi-1.6.1-get-auth.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    provider: String,
    stored: String,
    ttl: Option<i64>,
    api_key: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    model: bool,
    min: Option<u64>,
    rotated_ttl: Option<u64>,
    http: Option<u16>,
    #[serde(default)]
    reject_modify: bool,
    #[serde(default)]
    parallel: bool,
    cancel: Option<String>,
    expected: Value,
}

#[derive(Default)]
struct ObservedStore {
    base: InMemoryCredentialStore,
    modifies: AtomicUsize,
    reject_modify: bool,
}

impl CredentialStore for ObservedStore {
    fn read<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        self.base.read(id)
    }

    fn write<'a>(
        &'a self,
        id: &'a str,
        credential: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        self.base.write(id, credential)
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        self.base.delete(id)
    }

    fn probe<'a>(&'a self, id: &'a str) -> BoxAuthFuture<'a, CredentialSource> {
        self.base.probe(id)
    }

    fn modify<'a>(
        &'a self,
        id: &'a str,
        op: CredentialMutationOp,
    ) -> BoxAuthFuture<'a, Result<MutationReceipt, CredentialStoreError>> {
        self.modifies.fetch_add(1, Ordering::SeqCst);
        if self.reject_modify {
            return Box::pin(async {
                Err(CredentialStoreError::Backend {
                    provider: id.to_owned(),
                    reason: "fixture-store-rejected".into(),
                })
            });
        }
        self.base.modify(id, op)
    }

    fn mutation_barrier(&self) -> MutationBarrier {
        self.base.mutation_barrier()
    }
}

struct RefreshPeer {
    id: String,
    endpoint: String,
    hold: bool,
    entered: Notify,
    release: Notify,
}

impl OAuthProvider for RefreshPeer {
    fn id(&self) -> &str {
        &self.id
    }

    fn login<'a>(
        &'a self,
        _: &'a dyn LoginPresenter,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        panic!("an auth lookup must not log in")
    }

    fn refresh<'a>(
        &'a self,
        credential: &'a OAuthCredential,
    ) -> BoxAuthFuture<'a, Result<OAuthCredential, ProviderError>> {
        Box::pin(async move {
            let response = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap()
                .post(&self.endpoint)
                .json(&json!({"provider": self.id, "refresh": credential.refresh.expose_secret()}))
                .send()
                .await
                .unwrap();
            if !response.status().is_success() {
                return Err(ProviderError::AuthFailed(
                    opi_ai::provider::ProviderErrorSummary::from_untrusted(
                        "fixture-refresh-rejected",
                    ),
                ));
            }
            let rotated: Value = response.json().await.unwrap();
            if self.hold {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let mut next = credential.clone();
            next.access = rotated["access"].as_str().unwrap().to_owned().into();
            next.refresh = rotated["refresh"].as_str().unwrap().to_owned().into();
            next.expires_at = Some(
                time::OffsetDateTime::now_utc()
                    + time::Duration::seconds(rotated["ttl"].as_i64().unwrap()),
            );
            Ok(next)
        })
    }
}

fn seed(spec: &Case) -> Credential {
    if spec.stored == "key" {
        return Credential::ApiKey(opi_ai::ApiKeyCredential::new(
            Some("stored-key".into()),
            AuthEnv::from([("CLOUDFLARE_ACCOUNT_ID".into(), "stored-account".into())]),
        ));
    }
    OAuthCredential {
        access: "old-access".into(),
        refresh: "old-r".into(),
        expires_at: Some(
            time::OffsetDateTime::now_utc() + time::Duration::seconds(spec.ttl.unwrap()),
        ),
        base_url: None,
        account_id: Some("fixture-account".into()),
        client_id: None,
        enterprise_domain: None,
        available_model_ids: None,
        available_classifier_model_ids: None,
        scopes: None,
    }
    .into()
}

fn project(lookup: Result<Option<ResolvedChatAuth>, ModelsError>) -> Value {
    let resolved = match lookup {
        Ok(None) => return Value::Null,
        Ok(Some(auth)) => auth,
        Err(ModelsError::CallCancelled) => return json!("cancelled"),
        Err(ModelsError::AuthResolution { error, .. }) => {
            return match *error {
                ProviderError::AuthFailed(_) | ProviderError::Timeout => json!("oauth"),
                ProviderError::Config(_) => json!("auth"),
                _ => panic!("unexpected auth lookup error: {error:?}"),
            };
        }
        Err(error) => panic!("unexpected lookup error: {error:?}"),
    };
    let auth = resolved.auth();
    let kind = match (&auth.provenance.source, &auth.scheme) {
        (AuthProvenanceSource::OAuth { .. }, _) => "oauth",
        // Cloudflare carries its API key as a bearer on the Rust wire.
        (_, AuthScheme::Bearer) if auth.env.contains_key("CLOUDFLARE_ACCOUNT_ID") => "key",
        (_, AuthScheme::Bearer) => "bearer",
        (_, AuthScheme::ApiKey) => "key",
        _ => panic!("unexpected fixture auth scheme"),
    };
    let mut output = json!({"kind":kind,"value":auth.secret.expose_secret()});
    if let Some(account) = auth.env.get("CLOUDFLARE_ACCOUNT_ID") {
        output["envAccount"] = json!(account.expose_secret());
        assert_eq!(
            auth.base_url.as_deref(),
            Some(
                format!(
                    "https://api.cloudflare.com/client/v4/accounts/{}",
                    account.expose_secret()
                )
                .as_str()
            )
        );
    }
    if let Some(account) = &auth.account_id {
        output["account"] = json!(account);
    }
    for (name, value) in resolved.headers() {
        assert_eq!(name, "x-fixture-model");
        output["modelHeader"] = json!(value);
    }
    output
}

async fn observe(spec: &Case, peer: &MockServer) -> Value {
    let store = Arc::new(ObservedStore {
        reject_modify: spec.reject_modify,
        ..Default::default()
    });
    let provider = &spec.provider;
    store.base.write(provider, &seed(spec)).await.unwrap();
    let flow = Arc::new(RefreshPeer {
        id: provider.clone(),
        endpoint: format!("{}/{}/refresh", peer.uri(), spec.id),
        hold: spec.cancel.as_deref() == Some("refresh"),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let context = Arc::new(CountingMapContext::new([]));
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    if provider == "fixture-oauth" {
        models
            .register_oauth_route(
                provider_with_model(provider),
                flow.clone(),
                Default::default(),
            )
            .unwrap();
    } else {
        register_builtin(
            &mut models,
            context,
            Arc::new(opi_ai::http::HttpClient::new()),
            &BuiltinOverrides::default(),
        )
        .unwrap();
        if provider != "cloudflare-workers-ai" {
            models.register_oauth_flow(provider, flow.clone());
        }
    }
    let env = spec
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone().into()))
        .collect();
    let cancel = CancellationToken::new();
    if spec.cancel.as_deref() == Some("before") {
        cancel.cancel();
    }
    let model = spec.model.then(|| {
        let mut model = opi_ai::ModelInfo::new(
            "fixture-model",
            "Fixture",
            opi_ai::WireApi::OpenAiCompletions,
            opi_ai::ModelCapabilities::new(4096, 512),
        );
        model.headers = vec![("x-fixture-model".into(), Some("fixture-model".into()))];
        model
    });
    let key = spec
        .api_key
        .as_ref()
        .map(|key| SecretString::from(key.clone()));
    let options = opi_ai::ChatAuthOptions {
        env: &env,
        api_key: key.as_ref(),
        min_oauth_validity: spec.min.map(Duration::from_secs),
    };
    let lookup = || models.get_chat_auth_with_options(provider, model.as_ref(), options, &cancel);
    let results: Vec<Value> = if spec.parallel {
        let (one, two) = tokio::join!(lookup(), lookup());
        vec![project(one), project(two)]
    } else if flow.hold {
        let pending = lookup();
        tokio::pin!(pending);
        tokio::select! {
            _ = flow.entered.notified() => {}
            result = &mut pending => panic!("refresh did not reach the peer: {result:?}"),
        }
        cancel.cancel();
        let result = pending.await;
        flow.release.notify_one();
        vec![project(result)]
    } else {
        vec![project(lookup().await)]
    };
    let reads = store.base.read_count();
    store.mutation_barrier().wait().await;
    let stored = store.base.read(provider).await.unwrap().unwrap();
    let stored = match &stored {
        Credential::ApiKey(key) => key.key().unwrap().expose_secret(),
        Credential::OAuthToken { refresh, .. } => refresh.expose_secret(),
    };
    json!({"results":results,"reads":reads,"modifies":store.modifies.load(Ordering::SeqCst),"stored":stored})
}

async fn requests(peer: &MockServer, cases: &[Case]) -> BTreeMap<String, Vec<Value>> {
    let mut by_case: BTreeMap<_, Vec<Value>> = cases
        .iter()
        .map(|spec| (format!("/{}/refresh", spec.id), Vec::new()))
        .collect();
    for request in peer.received_requests().await.unwrap() {
        by_case
            .get_mut(request.url.path())
            .expect("registered fixture path")
            .push(json!({
                "method": request.method.as_str(),
                "body": request.body_json::<Value>().unwrap(),
            }));
    }
    by_case
}

#[tokio::test]
async fn explicit_key_and_oauth_validity_follow_provider_lookup() {
    tokio::time::timeout(Duration::from_secs(30), observe_cases())
        .await
        .expect("local auth observations completed");
}

async fn observe_cases() {
    let cases: Vec<Case> = serde_json::from_str(INPUTS).unwrap();
    let peer = MockServer::start().await;
    for spec in &cases {
        Mock::given(matchers::method("POST"))
            .and(matchers::path(format!("/{}/refresh", spec.id)))
            .respond_with(
                ResponseTemplate::new(spec.http.unwrap_or(200)).set_body_json(json!({
                    "access": "rotated-access",
                    "refresh": "rotated-r",
                    "ttl": spec.rotated_ttl.unwrap_or(3600),
                })),
            )
            .mount(&peer)
            .await;
    }
    let mut rust = BTreeMap::new();
    for spec in &cases {
        rust.insert(spec.id.clone(), observe(spec, &peer).await);
    }
    let rust_requests = requests(&peer, &cases).await;
    let upstream = if let Some(snapshot) = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT") {
        let fixture = peer.received_requests().await.unwrap().len();
        // Compare the next requests on this same listener with the first run.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut command = tokio::process::Command::new("node");
        command
            .current_dir(&root)
            .arg("scripts/pi-sdk-conformance/differential/tools/auth/observe_get_auth.mjs")
            .arg(snapshot)
            .arg(FIXTURE)
            .arg(peer.uri())
            .kill_on_drop(true)
            .env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pi = serde_json::from_slice::<Value>(&output.stdout).unwrap();
        let all = requests(&peer, &cases).await;
        assert_eq!(fixture, rust_requests.values().map(Vec::len).sum::<usize>());
        Some((pi, all))
    } else {
        None
    };
    let mut differences = Vec::new();
    for spec in cases {
        let path = format!("/{}/refresh", spec.id);
        let rust_wire = &rust_requests[&path];
        let current = rust.get_mut(&spec.id).unwrap();
        current["requests"] = json!(rust_wire.len());
        let pi = upstream.as_ref().map(|(pi, all)| {
            let mut trace = pi[&spec.id].clone();
            let pi_wire = &all[&path][rust_wire.len()..];
            trace["requests"] = json!(pi_wire.len());
            if trace != spec.expected || pi_wire != rust_wire {
                differences.push(format!("{} Pi observation or request mismatch", spec.id));
            }
            json!({"lookup": trace, "wire":pi_wire})
        });
        println!(
            "GET_AUTH_PAIR {}",
            json!({
                "case":spec.id, "rust":{"lookup":current,"wire":rust_wire}, "pi":pi,
            })
        );
        if *current != spec.expected {
            differences.push(format!("{} Rust observation differs: {}", spec.id, current));
        }
        for row in rust_wire {
            assert_eq!(
                *row,
                json!({"method":"POST","body":{"provider":spec.provider,"refresh":"old-r"}})
            );
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
