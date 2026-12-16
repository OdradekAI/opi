use super::*;
use opi_ai::auth::OAuthCredential;
use opi_ai::credential::{BoxAuthFuture, CredentialSource, CredentialStoreError};
use opi_ai::mutation::{
    CredentialMutationOp, MutationBarrier, MutationDecision, MutationError, MutationReceipt,
};
use opi_ai::provider::ProviderError;
use secrecy::ExposeSecret;
use serde::Serialize;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use time::{Duration as TokenDuration, OffsetDateTime};
use tokio::sync::Notify;
use wiremock::Request as WireRequest;

#[path = "catalog_lifecycle.rs"]
mod lifecycle;

const OLD_ACCESS: &str = "fixture-radius-old-access";
const OLD_REFRESH: &str = "fixture-radius-old-refresh";
const NEW_ACCESS: &str = "fixture-radius-new-access";
const NEW_REFRESH: &str = "fixture-radius-new-refresh";
const CANARY: &str = "FIXTURE_PRIVATE_RADIUS_BODY";
const WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Serialize)]
struct Case {
    id: &'static str,
    ttl: i64,
    rotated_ttl: i64,
    mode: Mode,
}

impl Case {
    fn new(id: &'static str, ttl: i64) -> Self {
        Self {
            id,
            ttl,
            rotated_ttl: 900,
            mode: Mode::Normal,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Normal,
    HoldCommit,
    PreCancelled,
    CancelCommit,
    RejectExchange,
    RejectWrite,
    RejectCatalog,
    Offline,
}

#[derive(Default)]
struct CommitGate {
    enter: Notify,
    release: Notify,
}

fn credential_identity(access: &str, refresh: &str) -> &'static str {
    match (access, refresh) {
        (OLD_ACCESS, OLD_REFRESH) => "issued",
        (NEW_ACCESS, NEW_REFRESH) => "rotated",
        _ => panic!("unexpected synthetic credential identity"),
    }
}

fn persist(path: &Path, credential: &Credential) -> std::io::Result<()> {
    let Credential::OAuthToken {
        access,
        refresh,
        expires_at,
        ..
    } = credential
    else {
        panic!("the fixture only persists OAuth");
    };
    let mut file = fs::File::create(path)?;
    file.write_all(&serde_json::to_vec(&json!({
        "access": access.expose_secret(),
        "refresh": refresh.expose_secret(),
        "expires": expires_at.unwrap().unix_timestamp(),
    }))?)?;
    file.sync_all()
}

fn durable_identity(path: &Path) -> &'static str {
    let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(value["expires"].is_i64());
    credential_identity(
        value["access"].as_str().unwrap(),
        value["refresh"].as_str().unwrap(),
    )
}

/// Use the SDK's real serialized mutation queue, with a disk write inside the
/// update so the HTTP peer can observe what has persisted by the next request.
struct DiskFixture {
    inner: InMemoryCredentialStore,
    path: PathBuf,
    gate: Option<Arc<CommitGate>>,
    reject_write: bool,
    mutation_started: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl CredentialStore for DiskFixture {
    fn read<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        self.inner.read(id)
    }

    fn write<'a>(
        &'a self,
        _: &'a str,
        _: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        panic!("catalog refresh uses serialized credential modification")
    }

    fn delete<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        panic!("catalog refresh must preserve the OAuth slot")
    }

    fn probe<'a>(&'a self, id: &'a str) -> BoxAuthFuture<'a, CredentialSource> {
        self.inner.probe(id)
    }

    fn modify<'a>(
        &'a self,
        id: &'a str,
        op: CredentialMutationOp,
    ) -> BoxAuthFuture<'a, Result<MutationReceipt, CredentialStoreError>> {
        if let Some(notices) = &self.mutation_started {
            let _ = notices.send(());
        }
        let CredentialMutationOp::Update(update) = op else {
            panic!("catalog refresh must reread the current slot");
        };
        let path = self.path.clone();
        let gate = self.gate.clone();
        let reject_write = self.reject_write;
        self.inner.modify(
            id,
            CredentialMutationOp::Update(Box::new(move |view, current| {
                Box::pin(async move {
                    let decision = update(view, current).await?;
                    if let MutationDecision::Write(credential) = &decision {
                        if let Some(gate) = gate {
                            gate.enter.notify_one();
                            gate.release.notified().await;
                        }
                        if reject_write {
                            return Err(MutationError::Store(CredentialStoreError::Backend {
                                provider: RADIUS.into(),
                                reason: CANARY.into(),
                            }));
                        }
                        persist(&path, credential).map_err(|_| {
                            MutationError::Store(CredentialStoreError::Backend {
                                provider: RADIUS.into(),
                                reason: "fixture disk write failed".into(),
                            })
                        })?;
                    }
                    Ok(decision)
                })
            })),
        )
    }

    fn mutation_barrier(&self) -> MutationBarrier {
        self.inner.mutation_barrier()
    }
}

async fn mount_peer(
    server: &MockServer,
    case: Case,
    credentials: PathBuf,
) -> Arc<Mutex<Vec<Value>>> {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let wire = trace.clone();
    let api_base = format!("{}/v1", server.uri());
    Mock::given(wiremock::matchers::any())
        .respond_with(move |request: &WireRequest| {
            let durable = durable_identity(&credentials);
            let mut wire = wire.lock().unwrap();
            match (request.method.as_str(), request.url.path()) {
                ("POST", "/v1/oauth/token") => {
                    let fields: Vec<_> = url::form_urlencoded::parse(&request.body).collect();
                    let valid = fields.len() == 3
                        && [
                            ("grant_type", "refresh_token"),
                            ("client_id", "pi-gateway"),
                            ("refresh_token", OLD_REFRESH),
                        ]
                        .into_iter()
                        .all(|(key, value)| fields.iter().any(|(k, v)| k == key && v == value))
                        && request
                            .headers
                            .get("content-type")
                            .is_some_and(|value| value == "application/x-www-form-urlencoded");
                    wire.push(json!({
                        "request": "refresh", "durable": durable, "valid": valid,
                    }));
                    if !valid {
                        return ResponseTemplate::new(400);
                    }
                    if case.mode == Mode::RejectExchange {
                        return ResponseTemplate::new(401).set_body_json(json!({
                            "error": "invalid_grant", "error_description": CANARY,
                        }));
                    }
                    ResponseTemplate::new(200).set_body_json(json!({
                        "access_token": NEW_ACCESS,
                        "refresh_token": NEW_REFRESH,
                        "expires_in": case.rotated_ttl,
                    }))
                }
                ("GET", "/v1/config") => {
                    let bearer = match request
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                    {
                        Some("Bearer fixture-radius-old-access") => "issued",
                        Some("Bearer fixture-radius-new-access") => "rotated",
                        _ => "unexpected",
                    };
                    let valid = bearer != "unexpected"
                        && request.url.query().is_none()
                        && request
                            .headers
                            .get("accept")
                            .is_some_and(|value| value == "application/json");
                    wire.push(json!({
                        "request": "catalog", "bearer": bearer, "durable": durable, "valid": valid,
                    }));
                    if case.mode == Mode::RejectCatalog {
                        return ResponseTemplate::new(503).set_body_string(CANARY);
                    }
                    ResponseTemplate::new(200)
                        .set_body_json(config(&api_base, vec![remote_model("fresh")]))
                }
                _ => {
                    wire.push(json!({ "request": "unexpected" }));
                    ResponseTemplate::new(404)
                }
            }
        })
        .mount(server)
        .await;
    trace
}

async fn observe_pi(snapshot: OsString, gateway: String, path: PathBuf, case: Case) -> Value {
    tokio::task::spawn_blocking(move || {
        let observer = Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../scripts/pi-sdk-conformance/differential/tools/auth/observe_radius_catalog_auth.mjs",
        );
        let mut command = std::process::Command::new("node");
        command
            .arg(observer)
            .arg(snapshot)
            .arg(gateway)
            .arg(path)
            .arg(serde_json::to_string(&case).unwrap())
            .env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let result = command
            .output()
            .expect("run pinned Radius catalog observer");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).expect("decode pinned catalog observation")
    })
    .await
    .unwrap()
}

fn outcome(report: &opi_ai::RefreshReport) -> &'static str {
    match report.status() {
        RefreshStatus::Cancelled => {
            assert!(
                report
                    .entries()
                    .iter()
                    .all(|row| matches!(row.outcome, RefreshOutcome::Restored { .. }))
            );
            return "cancelled";
        }
        RefreshStatus::OfflineRestored => return "offline",
        RefreshStatus::Published => {}
        _ => panic!("unexpected catalog refresh status"),
    }
    match &report
        .entries()
        .last()
        .expect("Radius refresh result")
        .outcome
    {
        RefreshOutcome::Published { models: 1 } => "published",
        RefreshOutcome::Failed(error) => {
            for secret in [CANARY, OLD_ACCESS, OLD_REFRESH, NEW_ACCESS, NEW_REFRESH] {
                assert!(!error.to_string().contains(secret));
                assert!(!format!("{error:?}").contains(secret));
            }
            match error {
                ProviderError::CredentialRevoked { .. } => "exchange-error",
                ProviderError::Config(_) => "write-error",
                ProviderError::ServiceFault { status: 503, .. } => "catalog-error",
                ProviderError::AuthFailed(detail)
                    if detail
                        .to_string()
                        .contains("expired before acknowledgement") =>
                {
                    "expired-access"
                }
                _ => panic!("unexpected typed Radius failure: {error:?}"),
            }
        }
        _ => panic!("unexpected catalog refresh outcome"),
    }
}

async fn observe_rust(
    gateway: &str,
    directory: &Path,
    path: PathBuf,
    case: Case,
    wire: &Mutex<Vec<Value>>,
) -> Value {
    let store = ModelsStore::open(directory.join("models.json")).unwrap();
    let seed = ModelInfo::new(
        "seed",
        "Seed",
        WireApi::PiMessages,
        ModelCapabilities::new(65536, 8192),
    )
    .with_base_url(format!("{gateway}/v1"));
    store
        .begin()
        .commit([(RADIUS.into(), catalog_fixture::chat_entry(vec![seed]))].into())
        .await
        .unwrap();
    let context = key_context();
    let mut models = builtin(Some(gateway), Some(store.clone()), context.clone());
    let gate = matches!(case.mode, Mode::HoldCommit | Mode::CancelCommit)
        .then(|| Arc::new(CommitGate::default()));
    let credentials = Arc::new(DiskFixture {
        inner: InMemoryCredentialStore::new(),
        path,
        gate: gate.clone(),
        reject_write: case.mode == Mode::RejectWrite,
        mutation_started: None,
    });
    let token = Credential::from(OAuthCredential {
        access: OLD_ACCESS.into(),
        refresh: OLD_REFRESH.into(),
        expires_at: Some(OffsetDateTime::now_utc() + TokenDuration::seconds(case.ttl)),
        base_url: None,
        account_id: None,
        client_id: None,
        enterprise_domain: None,
        available_model_ids: None,
        available_classifier_model_ids: None,
        scopes: None,
    });
    persist(&credentials.path, &token).unwrap();
    credentials.inner.write(RADIUS, &token).await.unwrap();
    models.set_credential_store(credentials.clone());
    let cancel = CancellationToken::new();
    if case.mode == Mode::PreCancelled {
        cancel.cancel();
    }
    let report = tokio::time::timeout(WAIT, async {
        let refresh = models.refresh_with(
            catalog_fixture::refresh_options(&[RADIUS], case.mode != Mode::Offline, None),
            &cancel,
        );
        tokio::pin!(refresh);
        if let Some(gate) = &gate {
            tokio::select! {
                _ = gate.enter.notified() => {}
                _ = &mut refresh => panic!("refresh completed before the credential write"),
            }
            assert_eq!(*wire.lock().unwrap(), [expect_exchange()]);
            assert_eq!(durable_identity(&credentials.path), "issued");
            if case.mode == Mode::CancelCommit {
                cancel.cancel();
                let report = refresh.await.unwrap();
                assert_eq!(report.status(), RefreshStatus::Cancelled);
                assert_eq!(durable_identity(&credentials.path), "issued");
                gate.release.notify_one();
                return report;
            }
            gate.release.notify_one();
        }
        refresh.await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        context.reads.load(Ordering::SeqCst),
        0,
        "no API key fallback"
    );
    let read_credential = credentials.inner.read_count() > 0;
    tokio::time::timeout(WAIT, credentials.mutation_barrier().wait())
        .await
        .unwrap();
    let saved = durable_identity(&credentials.path);
    let Some(Credential::OAuthToken {
        access, refresh, ..
    }) = credentials.read(RADIUS).await.unwrap()
    else {
        panic!("credential disappeared");
    };
    assert_eq!(
        credential_identity(access.expose_secret(), refresh.expose_secret()),
        saved
    );
    let live = models
        .get_models(Some(RADIUS))
        .into_iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    let persisted = ModelsStore::open(store.path()).unwrap().snapshot();
    let entry = &persisted.catalogs[RADIUS];
    let published = entry
        .models
        .iter()
        .map(|model| catalog_fixture::chat(model).id.as_str())
        .collect::<Vec<_>>();
    if case.mode != Mode::PreCancelled {
        assert_eq!(live, published, "live and reopened catalogs agree");
    }
    json!({
        "outcome": outcome(&report), "cred": saved, "catalog": live, "saved_catalog": published,
        "read_credential": read_credential, "held_commit": gate.is_some(),
    })
}

async fn compare(server: &MockServer, case: Case) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let pi = if let Some(snapshot) = std::env::var_os("OPI_PI_RADIUS_CATALOG_AUTH") {
        let file = directory.path().join("pi-credential.json");
        let trace = mount_peer(server, case, file.clone()).await;
        let result = observe_pi(snapshot, server.uri(), file, case).await;
        server.reset().await;
        json!({ "observed": result, "wire": *trace.lock().unwrap() })
    } else {
        Value::Null
    };
    let file = directory.path().join("rust-credential.json");
    let trace = mount_peer(server, case, file.clone()).await;
    let result = observe_rust(&server.uri(), directory.path(), file, case, &trace).await;
    server.reset().await;
    json!({ "case": case.id, "pi": pi, "rust": { "observed": result, "wire": *trace.lock().unwrap() } })
}

fn expect_catalog(bearer: &str) -> Value {
    json!({ "request": "catalog", "bearer": bearer, "durable": bearer, "valid": true })
}

fn expect_exchange() -> Value {
    json!({ "request": "refresh", "durable": "issued", "valid": true })
}

fn expect_result(
    outcome: &str,
    credential: &str,
    live: &[&str],
    saved: &str,
    read_credential: bool,
    held_commit: bool,
    wire: &[Value],
) -> Value {
    json!({
        "observed": {
            "outcome": outcome, "cred": credential, "catalog": live, "saved_catalog": [saved],
            "read_credential": read_credential, "held_commit": held_commit,
        },
        "wire": wire,
    })
}

#[tokio::test]
async fn radius_catalog_reuses_until_the_gateway_margin() {
    let server = MockServer::start().await;
    let mut observations = Vec::new();
    let mut expectations = Vec::new();
    for (id, ttl, rotates) in [
        ("fresh", 390, false),
        ("inside-chat-window", 330, false),
        ("inside-radius-margin", 30, true),
        ("expired", -30, true),
    ] {
        let credential = if rotates { "rotated" } else { "issued" };
        let mut wire = Vec::new();
        if rotates {
            wire.push(expect_exchange());
        }
        wire.push(expect_catalog(credential));
        observations.push(compare(&server, Case::new(id, ttl)).await);
        expectations.push(expect_result(
            "published",
            credential,
            &["fresh"],
            "fresh",
            true,
            false,
            &wire,
        ));
    }
    if std::env::var_os("OPI_PI_RADIUS_CATALOG_AUTH").is_some() {
        println!("RADIUS_CATALOG_THRESHOLD_PAIR {}", json!(observations));
    }
    for (row, expected) in observations.iter().zip(expectations) {
        if !row["pi"].is_null() {
            assert_eq!(row["pi"], expected, "Pi {}", row["case"]);
        }
        assert_eq!(row["rust"], expected, "Rust {}", row["case"]);
    }
}

#[tokio::test]
async fn radius_catalog_waits_for_commit_and_preserves_cancelled_or_failed_refreshes() {
    let server = MockServer::start().await;
    let rotate_and_fetch = [expect_exchange(), expect_catalog("rotated")];
    let rotate_only = [expect_exchange()];
    let mut observations = Vec::new();
    let mut expectations = Vec::new();
    for (id, mode, ttl, result, cred, live, saved, reads, held, wire) in [
        (
            "held-commit",
            Mode::HoldCommit,
            900,
            "published",
            "rotated",
            &["fresh"][..],
            "fresh",
            true,
            true,
            &rotate_and_fetch[..],
        ),
        (
            "cancel-before-entry",
            Mode::PreCancelled,
            900,
            "cancelled",
            "issued",
            &[],
            "seed",
            false,
            false,
            &[],
        ),
        (
            "cancel-pending-commit",
            Mode::CancelCommit,
            900,
            "cancelled",
            "rotated",
            &["seed"],
            "seed",
            true,
            true,
            &rotate_only,
        ),
        (
            "exchange-failed",
            Mode::RejectExchange,
            900,
            "exchange-error",
            "issued",
            &["seed"],
            "seed",
            true,
            false,
            &rotate_only,
        ),
        (
            "write-failed",
            Mode::RejectWrite,
            900,
            "write-error",
            "issued",
            &["seed"],
            "seed",
            true,
            false,
            &rotate_only,
        ),
        (
            "catalog-failed",
            Mode::RejectCatalog,
            900,
            "catalog-error",
            "rotated",
            &["seed"],
            "seed",
            true,
            false,
            &rotate_and_fetch,
        ),
        (
            "short-rotation",
            Mode::Normal,
            30,
            "published",
            "rotated",
            &["fresh"],
            "fresh",
            true,
            false,
            &rotate_and_fetch,
        ),
        (
            "expired-rotation",
            Mode::Normal,
            -1,
            "expired-access",
            "rotated",
            &["seed"],
            "seed",
            true,
            false,
            &rotate_only,
        ),
        (
            "offline-restore",
            Mode::Offline,
            900,
            "offline",
            "issued",
            &["seed"],
            "seed",
            false,
            false,
            &[],
        ),
    ] {
        observations.push(
            compare(
                &server,
                Case {
                    mode,
                    rotated_ttl: ttl,
                    ..Case::new(id, -30)
                },
            )
            .await,
        );
        let rust = expect_result(result, cred, live, saved, reads, held, wire);
        let pi = match mode {
            Mode::Offline => expect_result(result, cred, live, saved, true, held, wire),
            _ if ttl < 0 => expect_result(
                "published",
                cred,
                &["fresh"],
                "fresh",
                true,
                false,
                &rotate_and_fetch,
            ),
            _ => rust.clone(),
        };
        expectations.push((pi, rust));
    }
    if std::env::var_os("OPI_PI_RADIUS_CATALOG_AUTH").is_some() {
        println!("RADIUS_CATALOG_COMMIT_PAIR {}", json!(observations));
    }
    for (row, (pi, rust)) in observations.iter().zip(expectations) {
        if !row["pi"].is_null() {
            assert_eq!(row["pi"], pi, "Pi {}", row["case"]);
        }
        assert_eq!(row["rust"], rust, "Rust {}", row["case"]);
    }
}
