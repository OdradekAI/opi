use super::*;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HttpRequest, Response};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use tokio::sync::{Barrier, mpsc};
use tokio::task::{JoinHandle, JoinSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Scenario {
    CancelResponse,
    ReplaceRotation,
    ParallelRotation,
    LateCatalog,
    LegacyMissingCache,
    LegacyEmptyCache,
    LegacyInvalidRows,
    LegacyWrongOrigin,
}

impl Scenario {
    fn legacy(self) -> bool {
        matches!(
            self,
            Self::LegacyMissingCache
                | Self::LegacyEmptyCache
                | Self::LegacyInvalidRows
                | Self::LegacyWrongOrigin
        )
    }

    fn hold_token(self) -> bool {
        matches!(
            self,
            Self::CancelResponse | Self::ReplaceRotation | Self::ParallelRotation
        )
    }
}

#[derive(Default)]
struct Gate {
    arrived: Notify,
    release: Notify,
}

struct Round {
    scenario: Scenario,
    gateway: String,
    directory: PathBuf,
    pi: bool,
    wire: Mutex<Vec<Value>>,
    exchange: Gate,
    older_catalog: Gate,
    parallel_catalogs: Barrier,
}

impl Round {
    fn credential_file(&self) -> PathBuf {
        self.directory.join("credential.json")
    }

    fn catalog_file(&self) -> PathBuf {
        self.directory.join("catalog.json")
    }

    fn saved(&self) -> Option<Vec<String>> {
        if self.pi {
            return match fs::read(self.catalog_file()) {
                Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap()["models"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .map(|row| row["id"].as_str().unwrap().into())
                            .collect()
                    }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("cannot read fixture catalog: {error}"),
            };
        }
        ModelsStore::open(self.catalog_file())
            .unwrap()
            .snapshot()
            .catalogs
            .remove(RADIUS)
            .map(|entry| {
                entry
                    .models
                    .iter()
                    .map(|model| model.id().to_owned())
                    .collect()
            })
    }

    fn checkpoint(&self) -> Value {
        json!({ "credential": durable_identity(&self.credential_file()), "saved": self.saved() })
    }

    async fn respond(&self, request: HttpRequest<Incoming>) -> Response<Full<Bytes>> {
        let path = request.uri().path();
        // The Pi observer uses these barriers to synchronize with receipt at
        // the peer. Control calls are separate from its intercepted SDK fetch.
        match (request.method().as_str(), path) {
            ("POST", "/fixture/wait-exchange") => self.exchange.arrived.notified().await,
            ("POST", "/fixture/release-exchange") => self.exchange.release.notify_one(),
            ("POST", "/fixture/wait-catalog") => self.older_catalog.arrived.notified().await,
            ("POST", "/fixture/release-catalog") => self.older_catalog.release.notify_one(),
            _ => return self.gateway_request(request).await,
        }
        http_reply(204, Value::Null)
    }

    async fn gateway_request(&self, request: HttpRequest<Incoming>) -> Response<Full<Bytes>> {
        let (parts, body) = request.into_parts();
        let mut from_disk = self.checkpoint();
        let valid = match (parts.method.as_str(), parts.uri.path()) {
            ("POST", "/v1/oauth/token") => {
                let body = body.collect().await.unwrap().to_bytes();
                let fields: Vec<_> = url::form_urlencoded::parse(&body).collect();
                let valid = fields.len() == 3
                    && [
                        ("grant_type", "refresh_token"),
                        ("client_id", "pi-gateway"),
                        ("refresh_token", OLD_REFRESH),
                    ]
                    .into_iter()
                    .all(|(key, val)| fields.iter().any(|(k, v)| k == key && v == val))
                    && parts
                        .headers
                        .get("content-type")
                        .is_some_and(|v| v == "application/x-www-form-urlencoded");
                from_disk["request"] = json!("refresh");
                from_disk["valid"] = json!(valid);
                self.wire.lock().unwrap().push(from_disk);
                if valid {
                    if self.scenario.hold_token() {
                        self.exchange.arrived.notify_one();
                        self.exchange.release.notified().await;
                    }
                    return http_reply(
                        200,
                        json!({
                            "access_token": NEW_ACCESS, "refresh_token": NEW_REFRESH, "expires_in": 900,
                        }),
                    );
                }
                valid
            }
            ("GET", "/v1/config") => {
                let bearer = match parts
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                {
                    Some("Bearer fixture-radius-old-access") => "issued",
                    Some("Bearer fixture-radius-new-access") => "rotated",
                    _ => "unexpected",
                };
                let valid = parts.uri.query().is_none()
                    && bearer != "unexpected"
                    && parts
                        .headers
                        .get("accept")
                        .is_some_and(|value| value == "application/json");
                from_disk["request"] = json!("catalog");
                from_disk["bearer"] = json!(bearer);
                from_disk["valid"] = json!(valid);
                let index = {
                    let mut trace = self.wire.lock().unwrap();
                    let index = trace
                        .iter()
                        .filter(|entry| entry["request"] == "catalog")
                        .count();
                    trace.push(from_disk);
                    index
                };
                if valid {
                    let mut id = "fresh";
                    if self.scenario == Scenario::LateCatalog {
                        if index == 0 {
                            self.older_catalog.arrived.notify_one();
                            self.older_catalog.release.notified().await;
                            id = "stale";
                        } else {
                            id = "newer";
                        }
                    } else if self.scenario == Scenario::ParallelRotation && index < 2 {
                        self.parallel_catalogs.wait().await;
                    }
                    return http_reply(
                        200,
                        config(&format!("{}/v1", self.gateway), vec![remote_model(id)]),
                    );
                }
                valid
            }
            _ => {
                from_disk["request"] = json!("unexpected");
                self.wire.lock().unwrap().push(from_disk);
                false
            }
        };
        assert!(!valid);
        http_reply(400, Value::Null)
    }
}

fn http_reply(status: u16, body: Value) -> Response<Full<Bytes>> {
    let bytes = if status == 204 {
        Vec::new()
    } else {
        serde_json::to_vec(&body).unwrap()
    };
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(bytes.into()))
        .unwrap()
}

struct Peer {
    gateway: String,
    current: Arc<Mutex<Option<Arc<Round>>>>,
    listener: JoinHandle<()>,
}

impl Peer {
    async fn start() -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("http://{}", socket.local_addr().unwrap());
        let current = Arc::new(Mutex::new(None::<Arc<Round>>));
        let selected = current.clone();
        let listener = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    Some(completed) = connections.join_next(), if !connections.is_empty() => completed.unwrap(),
                    accepted = socket.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let round = selected.lock().unwrap().as_ref().unwrap().clone();
                        connections.spawn(async move {
                            let service = hyper::service::service_fn(move |request| {
                                let round = round.clone();
                                async move { Ok::<_, Infallible>(round.respond(request).await) }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .keep_alive(false)
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        });
                    }
                }
            }
        });
        Self {
            gateway,
            current,
            listener,
        }
    }

    fn select(&self, scenario: Scenario, directory: PathBuf, pi: bool) -> Arc<Round> {
        fs::create_dir(&directory).unwrap();
        let round = Arc::new(Round {
            scenario,
            gateway: self.gateway.clone(),
            directory,
            pi,
            wire: Mutex::new(Vec::new()),
            exchange: Gate::default(),
            older_catalog: Gate::default(),
            parallel_catalogs: Barrier::new(2),
        });
        *self.current.lock().unwrap() = Some(round.clone());
        round
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

async fn observe_pi_lifecycle(round: &Round, snapshot: OsString, input: &Path) -> Value {
    let observer = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../scripts/pi-sdk-conformance/differential/tools/auth/observe_radius_catalog_lifecycle.mjs",
    );
    let mut command = tokio::process::Command::new("node");
    command
        .arg(observer)
        .arg(snapshot)
        .arg(&round.gateway)
        .arg(&round.directory)
        .arg(input)
        .arg(serde_json::to_string(&round.scenario).unwrap())
        .env_clear()
        .kill_on_drop(true);
    for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let result = command
        .output()
        .await
        .expect("run pinned Radius catalog observer");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).expect("decode pinned Radius catalog observation")
}

fn restartable_models(round: &Round, store: ModelsStore, credentials: Arc<DiskFixture>) -> Models {
    let mut models = builtin(Some(&round.gateway), Some(store), Default::default());
    models.set_credential_store(credentials);
    models
}

fn legacy_input(round: &Round) -> Value {
    let base = if round.scenario == Scenario::LegacyWrongOrigin {
        "https://untrusted.invalid/legacy".into()
    } else {
        format!("{}/legacy/v1", round.gateway)
    };
    let invalid = json!({ "id": "ignored", "name": CANARY });
    let mut entries = vec![invalid];
    if round.scenario != Scenario::LegacyInvalidRows {
        entries.push(remote_model("legacy"));
    }
    let mut config = config(&base, entries);
    config["classifiers"] = json!([{
        "id": "legacy-classifier", "name": "Classifier", "input": ["text"],
        "contextWindow": 65536, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
    }]);
    json!({
        "type": "oauth", "access": OLD_ACCESS, "refresh": OLD_REFRESH,
        "expires": (OffsetDateTime::now_utc() + TokenDuration::seconds(840)).unix_timestamp() * 1000,
        "gatewayConfig": config,
    })
}

fn live_models(models: &Models) -> Vec<String> {
    models
        .get_models(Some(RADIUS))
        .into_iter()
        .map(|model| model.id)
        .collect()
}

fn start(models: Models, token: CancellationToken) -> JoinHandle<(Models, &'static str)> {
    tokio::spawn(async move {
        let mut models = models;
        let report = models
            .refresh_with(
                catalog_fixture::refresh_options(&[RADIUS], true, None),
                &token,
            )
            .await
            .unwrap();
        let status = match report.status() {
            RefreshStatus::Superseded => "superseded",
            _ => outcome(&report),
        };
        (models, status)
    })
}

async fn observe_rust_lifecycle(round: &Round, input: &Path) -> Value {
    let store = ModelsStore::open(round.catalog_file()).unwrap();
    let initial = if round.scenario.legacy() {
        Vec::new()
    } else {
        vec![
            ModelInfo::new(
                "seed",
                "Seed",
                WireApi::PiMessages,
                ModelCapabilities::new(65536, 8192),
            )
            .with_base_url(format!("{}/v1", round.gateway)),
        ]
    };
    if !initial.is_empty() || round.scenario == Scenario::LegacyEmptyCache {
        store
            .begin()
            .commit([(RADIUS.into(), catalog_fixture::chat_entry(initial))].into())
            .await
            .unwrap();
    }
    let (notice, mut mutations) = mpsc::unbounded_channel();
    let credentials = Arc::new(DiskFixture {
        inner: InMemoryCredentialStore::new(),
        path: round.credential_file(),
        gate: None,
        reject_write: false,
        mutation_started: Some(notice),
    });
    let token = Credential::from(OAuthCredential {
        access: OLD_ACCESS.into(),
        refresh: OLD_REFRESH.into(),
        expires_at: Some(
            OffsetDateTime::now_utc()
                + TokenDuration::seconds(if round.scenario.legacy() { 900 } else { -30 }),
        ),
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
    let make_models = || restartable_models(round, store.clone(), credentials.clone());
    if round.scenario.legacy() {
        let mut models = make_models();
        let before = fs::read(&credentials.path).unwrap();
        let imported = models
            .import_radius_catalog(&fs::read(input).unwrap())
            .await
            .unwrap();
        assert_eq!(imported, round.scenario == Scenario::LegacyMissingCache);
        let revision = store.revision();
        assert!(
            !models
                .import_radius_catalog(&fs::read(input).unwrap())
                .await
                .unwrap()
        );
        assert_eq!(store.revision(), revision);
        let offline = refresh(&mut models, false).await;
        assert_eq!(offline.status(), RefreshStatus::OfflineRestored);
        let after_import = round.saved();
        let legacy_base = models
            .get_model(RADIUS, "legacy")
            .and_then(|model| model.base_url);
        assert!(
            models
                .classifier_model(RADIUS, "legacy-classifier")
                .is_err()
        );
        assert_eq!(
            credentials.inner.read_count(),
            0,
            "offline credential reads"
        );
        assert_eq!(fs::read(&credentials.path).unwrap(), before);
        assert!(round.wire.lock().unwrap().is_empty());
        if round.scenario == Scenario::LegacyMissingCache {
            assert_eq!(outcome(&refresh(&mut models, true).await), "published");
        }
        return json!({
            "after_import": after_import, "base": legacy_base.map(|base| base.replace(&round.gateway, "GATEWAY")),
            "saved": round.saved(), "live": live_models(&models), "credential_unchanged": fs::read(&credentials.path).unwrap() == before,
        });
    }

    let cancel = CancellationToken::new();
    let first = start(make_models(), cancel.clone());
    let mut statuses;
    let checkpoint;
    if round.scenario == Scenario::LateCatalog {
        round.older_catalog.arrived.notified().await;
        let (newer, result) = start(make_models(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(live_models(&newer), ["newer"]);
        checkpoint = round.checkpoint();
        assert_eq!(checkpoint["saved"], json!(["newer"]));
        round.older_catalog.release.notify_one();
        let (older, prior) = first.await.unwrap();
        assert_eq!(live_models(&older), ["seed"]);
        statuses = vec![prior, result];
    } else {
        round.exchange.arrived.notified().await;
        assert_eq!(mutations.recv().await, Some(()));
        if round.scenario == Scenario::ParallelRotation {
            let second = start(make_models(), CancellationToken::new());
            assert_eq!(mutations.recv().await, Some(()));
            checkpoint = round.checkpoint();
            assert_eq!(round.wire.lock().unwrap().len(), 1);
            round.exchange.release.notify_one();
            statuses = vec![first.await.unwrap().1, second.await.unwrap().1];
            statuses.sort_unstable();
        } else {
            cancel.cancel();
            let (models, prior) = first.await.unwrap();
            assert_eq!(live_models(&models), ["seed"]);
            let second = if round.scenario == Scenario::ReplaceRotation {
                let call = start(models, CancellationToken::new());
                assert_eq!(mutations.recv().await, Some(()));
                Some(call)
            } else {
                None
            };
            checkpoint = round.checkpoint();
            assert_eq!(round.wire.lock().unwrap().len(), 1);
            assert_eq!(checkpoint["credential"], "issued");
            round.exchange.release.notify_one();
            let result = if let Some(call) = second {
                call.await.unwrap().1
            } else {
                credentials.mutation_barrier().wait().await;
                let mut models = make_models();
                outcome(&refresh(&mut models, true).await)
            };
            statuses = vec![prior, result];
        }
    }
    credentials.mutation_barrier().wait().await;
    assert_eq!(durable_identity(&credentials.path), "rotated");
    let reopened = ModelsStore::open(round.catalog_file()).unwrap();
    let mut restored = restartable_models(round, reopened, credentials);
    refresh(&mut restored, false).await;
    json!({
        "outcomes": statuses, "checkpoint": checkpoint, "final": round.checkpoint(), "restored": live_models(&restored),
    })
}

async fn paired(peer: &Peer, scenario: Scenario) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("legacy-credential.json");
    let rust = peer.select(scenario, directory.path().join("rust"), false);
    if scenario.legacy() {
        fs::write(&input, serde_json::to_vec(&legacy_input(&rust)).unwrap()).unwrap();
    }
    let pi = if let Some(snapshot) = std::env::var_os("OPI_PI_RADIUS_CATALOG_AUTH") {
        let round = peer.select(scenario, directory.path().join("pi"), true);
        let observation =
            tokio::time::timeout(WAIT * 2, observe_pi_lifecycle(&round, snapshot, &input))
                .await
                .unwrap_or_else(|_| panic!("Pi {scenario:?} did not settle"));
        json!({ "observed": observation, "wire": *round.wire.lock().unwrap() })
    } else {
        Value::Null
    };
    *peer.current.lock().unwrap() = Some(rust.clone());
    let observation = tokio::time::timeout(WAIT * 2, observe_rust_lifecycle(&rust, &input))
        .await
        .unwrap_or_else(|_| panic!("Rust {scenario:?} did not settle"));
    json!({ "case": scenario, "pi": pi, "rust": { "observed": observation, "wire": *rust.wire.lock().unwrap() } })
}

#[tokio::test]
async fn radius_catalog_cancellation_and_overlapping_refreshes() {
    let peer = Peer::start().await;
    let mut rows = Vec::new();
    for scenario in [
        Scenario::CancelResponse,
        Scenario::ReplaceRotation,
        Scenario::ParallelRotation,
        Scenario::LateCatalog,
    ] {
        let row = paired(&peer, scenario).await;
        let rust = &row["rust"];
        let (names, count, id) = match scenario {
            Scenario::ParallelRotation => (["published", "superseded"], 3, "fresh"),
            Scenario::LateCatalog => (["superseded", "published"], 3, "newer"),
            _ => (["cancelled", "published"], 2, "fresh"),
        };
        assert_eq!(rust["observed"]["outcomes"], json!(names));
        assert_eq!(rust["observed"]["restored"], json!([id]));
        let requests = rust["wire"].as_array().unwrap();
        assert_eq!(requests.len(), count);
        assert_eq!(requests[0]["request"], "refresh");
        assert_eq!(requests[0]["credential"], "issued");
        assert!(requests.iter().all(|request| request["valid"] == true));
        assert!(
            requests[1..]
                .iter()
                .all(|request| request["request"] == "catalog"
                    && request["credential"] == "rotated"
                    && request["bearer"] == "rotated")
        );
        rows.push(row);
    }
    println!("RADIUS_CATALOG_OVERLAP_PAIR {}", json!(rows));
}

#[tokio::test]
async fn radius_imports_legacy_oauth_catalog_before_network_refresh() {
    let peer = Peer::start().await;
    let mut rows = Vec::new();
    for scenario in [
        Scenario::LegacyMissingCache,
        Scenario::LegacyEmptyCache,
        Scenario::LegacyInvalidRows,
        Scenario::LegacyWrongOrigin,
    ] {
        rows.push(paired(&peer, scenario).await);
    }
    println!("RADIUS_CATALOG_LEGACY_PAIR {}", json!(rows));
    assert_eq!(
        rows[0]["rust"]["observed"]["after_import"],
        json!(["legacy"])
    );
    assert_eq!(rows[0]["rust"]["observed"]["base"], "GATEWAY/legacy/v1");
    assert_eq!(rows[0]["rust"]["observed"]["saved"], json!(["fresh"]));
    assert_eq!(rows[0]["rust"]["wire"].as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["rust"]["wire"][0]["saved"], json!(["legacy"]));
    assert_eq!(rows[1]["rust"]["observed"]["saved"], json!([]));
    for row in &rows[2..] {
        assert_eq!(row["rust"]["observed"]["saved"], Value::Null);
    }
    for row in &rows[1..] {
        assert_eq!(row["rust"]["wire"], json!([]));
    }
    assert!(
        rows.iter()
            .all(|row| row["rust"]["observed"]["credential_unchanged"] == true)
    );

    let mut models = builtin(Some(&peer.gateway), None, Default::default());
    let malformed = format!(r#"{{"access":"{CANARY}","gatewayConfig": "#);
    let error = models
        .import_radius_catalog(malformed.as_bytes())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains(CANARY));
    assert!(!format!("{error:?}").contains(CANARY));
    let mut config_entry = json!({
        "type": "api_key", "gatewayConfig": config(&peer.gateway, vec![remote_model("legacy")]),
    });
    assert!(
        !models
            .import_radius_catalog(&serde_json::to_vec(&config_entry).unwrap())
            .await
            .unwrap()
    );
    config_entry["type"] = json!("oauth");
    let bytes = serde_json::to_vec(&config_entry).unwrap();
    assert!(models.import_radius_catalog(&bytes).await.unwrap());
    assert!(!models.import_radius_catalog(&bytes).await.unwrap());
    assert_eq!(live_models(&models), ["legacy"]);
}
