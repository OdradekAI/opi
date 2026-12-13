use super::*;
use opi_ai::ChatAuthOptions;
use opi_ai::stream::StopReason;
use opi_coding_agent::credential_store::{BackendError, KEYCHAIN_SERVICE, KeyringBackend};

#[derive(Clone, Default)]
struct CountingKeyring {
    backend: FakeKeyringBackend,
    reads: Arc<AtomicUsize>,
}

impl KeyringBackend for CountingKeyring {
    fn get(&self, service: &str, provider: &str) -> Result<Option<String>, BackendError> {
        if service == KEYCHAIN_SERVICE && provider == PROVIDER {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
        self.backend.get(service, provider)
    }

    fn set(&self, service: &str, provider: &str, value: &str) -> Result<(), BackendError> {
        self.backend.set(service, provider, value)
    }

    fn delete(&self, service: &str, provider: &str) -> Result<(), BackendError> {
        self.backend.delete(service, provider)
    }
}

impl CountingKeyring {
    fn take_reads(&self) -> usize {
        self.reads.swap(0, Ordering::SeqCst)
    }
}

fn key_result(result: Result<Option<ResolvedChatAuth>, ModelsError>) -> Value {
    match result {
        Ok(Some(resolved)) => {
            let auth = resolved.auth();
            let headers: BTreeMap<_, _> = resolved.headers().iter().map(|(k, v)| (k, v)).collect();
            let env: BTreeMap<_, _> = auth
                .env
                .iter()
                .map(|(k, v)| (k, v.expose_secret()))
                .collect();
            assert!(!format!("{resolved:?}").contains(auth.secret.expose_secret()));
            json!({"state": "ok", "key": auth.secret.expose_secret(), "headers": headers, "env": env})
        }
        Ok(None) => json!({"state": "unconfigured"}),
        Err(ModelsError::CallCancelled) => json!({"state": "cancelled"}),
        Err(error @ ModelsError::AuthResolution { .. }) => {
            let diagnostic = format!("{error} {error:?}");
            assert!(!diagnostic.contains("fixture-"), "{diagnostic}");
            let name = ["OPI_CONFIGURED_PROVIDER", "OPI_CONFIGURED_MODEL"]
                .into_iter()
                .find(|name| diagnostic.contains(name))
                .unwrap_or_else(|| panic!("unexpected auth failure: {error}"));
            json!({"state": "error", "missing": name})
        }
        Err(error) => panic!("unexpected auth failure: {error}"),
    }
}

async fn observe_requests(fixture: &Value, api: &str, endpoint: &str, response: &str) -> Value {
    let server = MockServer::start().await;
    let retry_count = AtomicUsize::new(0);
    let ok = ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(response);
    Mock::given(method("POST"))
        .and(path(endpoint))
        .respond_with(move |request: &wiremock::Request| {
            if request
                .headers
                .get("x-configured-case")
                .is_some_and(|value| value == "explicit-retry")
                && retry_count.fetch_add(1, Ordering::SeqCst).is_multiple_of(2)
            {
                return ResponseTemplate::new(503)
                    .insert_header("retry-after", "0")
                    .set_body_string("controlled retry");
            }
            ok.clone()
        })
        .mount(&server)
        .await;
    let root = tempfile::tempdir().unwrap();
    let keyring = CountingKeyring::default();
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(keyring.clone()),
        root.path().into(),
    ));
    let ambient = Arc::new(RwLock::new(BTreeMap::<String, String>::new()));
    let ambient_lookup = Arc::clone(&ambient);
    let origin = server.uri();
    let models = models(
        root.path(),
        &origin,
        api,
        fixture,
        Arc::clone(&store),
        Arc::new(move |name| ambient_lookup.read().unwrap().get(name).cloned()),
    );
    let record = ChatModelRecord::new(PROVIDER, models.get_model(PROVIDER, "fixture").unwrap());
    let mut calls = Vec::new();
    let mut has_stored = false;
    for row in fixture["keyCases"].as_array().unwrap() {
        *ambient.write().unwrap() = row.get("ambient").map_or_else(BTreeMap::new, |values| {
            serde_json::from_value(values.clone()).unwrap()
        });
        let should_store = row["stored"] == true;
        if should_store != has_stored {
            let mutation = if should_store {
                write_mutation(Credential::ApiKey(ApiKeyCredential::new(
                    Some(SecretString::from("fixture-stored-key")),
                    auth_env(
                        &json!({"OPI_CONFIGURED_PROVIDER": "stored", "OPI_CONFIGURED_MODEL": "stored"}),
                    ),
                )))
            } else {
                delete_mutation()
            };
            let result = store.modify(PROVIDER, mutation).await.unwrap();
            assert!(!matches!(
                result.outcome,
                MutationOutcome::Failed { .. } | MutationOutcome::Unknown { .. }
            ));
            has_stored = should_store;
        }
        keyring.take_reads();

        let scoped = auth_env(&row["env"]);
        let api_key = row["apiKey"].as_str().map(SecretString::from);
        let mut request = request().with_auth_env(scoped.clone());
        request.session_id = Some("configured-key-session".into());
        let options = ChatAuthOptions {
            env: &scoped,
            api_key: api_key.as_ref(),
            ..Default::default()
        };
        if row["cancelled"] == true {
            request.cancel.cancel();
        }
        let provider = key_result(
            models
                .get_chat_auth_with_options(PROVIDER, None, options, &request.cancel)
                .await,
        );
        let provider_reads = keyring.take_reads();
        let model = key_result(
            models
                .get_chat_auth_with_options(PROVIDER, Some(record.info()), options, &request.cancel)
                .await,
        );
        let model_reads = keyring.take_reads();
        if let Some(key) = api_key {
            request = request.with_auth_api_key(key);
        }

        let id = row["id"].as_str().unwrap();
        let mut headers = vec![("x-configured-case".into(), Some(id.into()))];
        headers.extend(
            row["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned))),
        );
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let on_payload = Arc::clone(&callbacks);
        request.callbacks = request
            .callbacks
            .with_chat_headers(headers)
            .with_async_on_payload(move |_| {
                let on_payload = Arc::clone(&on_payload);
                async move {
                    on_payload.lock().unwrap().push(json!("payload"));
                    Ok(None)
                }
            });
        if row["transform"] == true {
            let on_transform = Arc::clone(&callbacks);
            request.callbacks = request
                .callbacks
                .with_chat_header_transform(move |mut headers| {
                    let on_transform = Arc::clone(&on_transform);
                    async move {
                        tokio::task::yield_now().await;
                        let visible: BTreeMap<_, _> = headers
                            .iter()
                            .filter(|(name, _)| {
                                name.to_ascii_lowercase().starts_with("x-configured-")
                            })
                            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                            .collect();
                        assert!(
                            !headers
                                .iter()
                                .any(|(name, _)| name.eq_ignore_ascii_case("authorization")
                                    || name.eq_ignore_ascii_case("x-api-key"))
                        );
                        on_transform
                            .lock()
                            .unwrap()
                            .push(json!({"transform": visible}));
                        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("x-configured-drop"));
                        headers.push(("x-configured-transformed".into(), Some("yes".into())));
                        Ok(headers)
                    }
                });
        }
        let before = server.received_requests().await.unwrap().len();
        let stop = if row["retry"] == true {
            let policy = opi_ai::retry::AcquisitionPolicy::with_max_retries(1);
            match models
                .prepare_call_with_policy(MODEL, request, policy)
                .await
            {
                Ok(call) => {
                    assert!(
                        ChatStream::new(call.start_attempt().unwrap())
                            .result()
                            .await
                            .is_err()
                    );
                    let admitted = call.retry_admission().expect("503 admits one retry");
                    tokio::time::sleep(Duration::from_millis(admitted.delay_ms)).await;
                    let result = ChatStream::new(call.start_attempt().unwrap())
                        .result()
                        .await;
                    if result.is_ok() { "ok" } else { "error" }
                }
                Err(error) => {
                    assert!(!format!("{error:?} {error}").contains("fixture-"));
                    "error"
                }
            }
        } else {
            match models
                .complete_simple(record.clone(), request, SimpleOptions::default())
                .await
            {
                Ok(_) => "ok",
                Err(error) => {
                    assert!(!format!("{error:?}").contains("fixture-"));
                    if error.message().stop_reason == StopReason::Aborted {
                        "cancelled"
                    } else {
                        "error"
                    }
                }
            }
        };
        let call_reads = keyring.take_reads();
        let after = server.received_requests().await.unwrap();
        calls.push(json!({
            "id": id, "provider": provider, "model": model, "stop": stop,
            "reads": [provider_reads, model_reads, call_reads],
            "requests": peer_headers(&after[before..]),
            "callbacks": *callbacks.lock().unwrap(),
        }));
    }
    let mut paired = json!({"api": api, "rust": calls});
    let before = server.received_requests().await.unwrap().len();
    if let Some(pi) = pi_observations(root.path(), &origin, api, "keys").await {
        let mut calls = pi["calls"].as_array().unwrap().clone();
        let after = server.received_requests().await.unwrap();
        let wire = peer_headers(&after[before..]);
        let mut offset = 0;
        for call in &mut calls {
            let count = wire[offset..]
                .iter()
                .take_while(|request| request["headers"]["x-configured-case"] == call["id"])
                .count();
            call["requests"] = json!(&wire[offset..offset + count]);
            offset += count;
        }
        assert_eq!(offset, wire.len(), "unassigned Pi model requests");
        paired["pi"] = json!(calls);
    }
    paired
}

#[tokio::test]
async fn explicit_api_key_resolves_before_store_for_queries_and_calls() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let mut observations = Vec::new();
    for (api, endpoint, response) in WIRES {
        let paired = observe_requests(&fixture, api, endpoint, response).await;
        println!("CONFIGURED_KEY_PAIR {paired}");
        observations.push(paired);
    }
    for trace in observations {
        let api = trace["api"].as_str().unwrap();
        if trace.get("pi").is_some() {
            let different: Vec<_> = trace["rust"]
                .as_array()
                .unwrap()
                .iter()
                .zip(trace["pi"].as_array().unwrap())
                .filter(|(rust, pi)| rust != pi)
                .map(|(rust, _)| rust["id"].as_str().unwrap())
                .collect();
            assert!(different.is_empty(), "{api} differences: {different:?}");
        }
        for (row, call) in fixture["keyCases"]
            .as_array()
            .unwrap()
            .iter()
            .zip(trace["rust"].as_array().unwrap())
        {
            let expected = &row["expected"];
            let label = format!("{api} {}", row["id"]);
            assert_eq!(call["id"], row["id"], "{label}");
            let state = expected["state"].as_str().unwrap_or_else(|| {
                if expected.get("missing").is_some() {
                    "error"
                } else {
                    "ok"
                }
            });
            let reads = usize::from(row.get("apiKey").is_none());
            assert_eq!(call["reads"], json!([reads, reads, reads]), "{label}");
            assert_eq!(call["model"]["state"], state, "{label}");
            assert_eq!(call["model"]["missing"], expected["missing"], "{label}");
            let provider = &call["provider"];
            assert_eq!(
                provider["state"],
                if expected.get("provider").is_some() {
                    "ok"
                } else {
                    state
                },
                "{label}"
            );
            if provider["state"] == "ok" {
                assert_eq!(
                    provider["headers"]["X-Configured-Provider"], expected["provider"],
                    "{label}"
                );
                assert!(
                    provider["headers"].get("x-configured-model").is_none(),
                    "{label}"
                );
            }
            assert_eq!(
                call["stop"],
                if state == "unconfigured" {
                    "error"
                } else {
                    state
                },
                "{label}"
            );
            let requests = call["requests"].as_array().unwrap();
            assert_eq!(json!(requests.len()), expected["requests"], "{label}");
            if state != "ok" {
                assert_eq!(call["callbacks"], json!([]), "{label}");
                continue;
            }
            let key = expected["key"].as_str().unwrap();
            assert_eq!(provider["key"], key, "{label}");
            assert_eq!(call["model"]["key"], key, "{label}");
            assert_eq!(
                call["model"]["headers"]["x-configured-model"], expected["model"],
                "{label}"
            );
            for request in requests {
                let headers = &request["headers"];
                assert!(request["cache_key"].is_null(), "{label}");
                if api == "anthropic-messages" {
                    assert_eq!(headers["x-api-key"], key, "{label}");
                } else {
                    assert_eq!(headers["authorization"], format!("Bearer {key}"), "{label}");
                }
                assert_eq!(
                    headers["x-configured-provider"], expected["provider"],
                    "{label}"
                );
                assert_eq!(headers["x-configured-model"], expected["model"], "{label}");
                if row["transform"] == true {
                    assert_eq!(
                        call["callbacks"][0]["transform"]["x-configured-shared"], "call",
                        "{label}"
                    );
                    assert_eq!(
                        call["callbacks"][0]["transform"].get("x-configured-remove"),
                        Some(&Value::Null),
                        "{label}"
                    );
                    assert_eq!(call["callbacks"][1], "payload", "{label}");
                    assert_eq!(call["callbacks"].as_array().unwrap().len(), 2, "{label}");
                    assert_eq!(headers["x-configured-transformed"], "yes", "{label}");
                    assert!(headers.get("x-configured-remove").is_none(), "{label}");
                    assert!(headers.get("x-configured-drop").is_none(), "{label}");
                } else {
                    assert_eq!(call["callbacks"], json!(["payload"]), "{label}");
                }
            }
        }
    }
}

#[tokio::test]
async fn explicit_key_retains_managed_header_and_route_checks() {
    let server = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    let keyring = CountingKeyring::default();
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(keyring.clone()),
        root.path().into(),
    ));
    let models = models(
        root.path(),
        &server.uri(),
        "openai-responses",
        &json!({"providerHeaders": {}, "modelHeaders": {}}),
        store,
        Arc::new(|_| None),
    );
    let record = ChatModelRecord::new(PROVIDER, models.get_model(PROVIDER, "fixture").unwrap());
    let mut wrong_route = request().with_auth_api_key("fixture-explicit-key".into());
    wrong_route.model = "other-provider:fixture".into();
    assert!(matches!(
        models.prepare_call(MODEL, wrong_route).await,
        Err(ModelsError::RequestRouteMismatch { .. })
    ));

    let mut request = request().with_auth_api_key("fixture-explicit-key".into());
    request.callbacks = request
        .callbacks
        .with_chat_header_transform(|mut headers| async move {
            headers.push(("Authorization".into(), Some("fixture-injected-key".into())));
            Ok(headers)
        });
    let error = models
        .complete_simple(record, request, SimpleOptions::default())
        .await
        .unwrap_err();
    let diagnostic = format!("{error:?}");
    assert!(diagnostic.to_ascii_lowercase().contains("authorization"));
    assert!(
        !diagnostic.contains("fixture-explicit-key")
            && !diagnostic.contains("fixture-injected-key")
    );
    assert_eq!(keyring.take_reads(), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}
