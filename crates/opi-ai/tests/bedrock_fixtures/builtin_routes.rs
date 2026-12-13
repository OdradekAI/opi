//! Bedrock builtin route assembly tests.

use super::*;
use http_body_util::{BodyExt, Full};
use hyper::{Request as HttpRequest, Response, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use opi_ai::auth::{AuthContext, AuthContextError};
use opi_ai::catalog::{Catalog, CatalogOperation};
use opi_ai::http::{HttpClientBuilder, TlsOptions};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use secrecy::ExposeSecret;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Default)]
struct Sources {
    values: BTreeMap<String, String>,
    reads: Mutex<Vec<String>>,
}
impl AuthContext for Sources {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        self.reads.lock().unwrap().push(name.into());
        Ok(self.values.get(name).cloned())
    }
    fn file_exists(&self, path: &str) -> Result<bool, AuthContextError> {
        panic!("unselected file source: {path}")
    }
}

struct UnavailableStore(AtomicUsize);
impl opi_ai::credential::CredentialStore for UnavailableStore {
    fn read<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxAuthFuture<
        'a,
        Result<Option<opi_ai::credential::Credential>, opi_ai::credential::CredentialStoreError>,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Err(
                opi_ai::credential::CredentialStoreError::BackendUnavailable {
                    provider: provider_id.into(),
                    reason: "isolated unavailable store".into(),
                },
            )
        })
    }
    fn write<'a>(
        &'a self,
        _: &'a str,
        _: &'a opi_ai::credential::Credential,
    ) -> BoxAuthFuture<'a, Result<(), opi_ai::credential::CredentialStoreError>> {
        Box::pin(async { panic!("unexpected write") })
    }
    fn delete<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), opi_ai::credential::CredentialStoreError>> {
        Box::pin(async { panic!("unexpected delete") })
    }
    fn probe<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, opi_ai::credential::CredentialSource> {
        Box::pin(async { panic!("unexpected probe") })
    }
}

#[tokio::test]
async fn node5_builtin_explicit_aws_selection_never_consults_store_or_credential_env() {
    let server = MockServer::start().await;
    let fallback = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            signed_thinking_stream(),
            "application/vnd.amazon.eventstream",
        ))
        .expect(1)
        .mount(&server)
        .await;
    // Both model retry settings are present, so shared file discovery is
    // unnecessary for this credential selection check.
    let context = Arc::new(Sources {
        values: BTreeMap::from([
            ("AWS_MAX_ATTEMPTS".into(), "3".into()),
            ("AWS_RETRY_MODE".into(), "standard".into()),
        ]),
        ..Default::default()
    });
    let store = Arc::new(UnavailableStore(AtomicUsize::new(0)));
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.selection = Some(opi_ai::auth::aws::local::AwsAuthSelection::SigV4(
        test_credentials(),
    ));
    overrides.aws_auth.base_url = Some(server.uri());
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), fallback.uri());
    register_builtin(
        &mut models,
        context.clone(),
        Arc::new(HttpClient::new()),
        &overrides,
    )
    .unwrap();
    assert!(models.check_auth("amazon-bedrock").await.unwrap().is_some());
    let id = &Catalog::builtin()
        .unwrap()
        .models("amazon-bedrock", CatalogOperation::Chat)
        .unwrap()
        .find(|model| model.id.contains("claude-sonnet-4"))
        .unwrap()
        .id;
    let mut model = models.get_model("amazon-bedrock", id).unwrap();
    assert_eq!(model.base_url.as_deref(), Some(fallback.uri().as_str()));
    model.base_url = None;
    let mut request = text_stream_request();
    request.model = format!("amazon-bedrock:{id}");
    let request = request
        .with_auth_api_key("call-candidate".into())
        .with_auth_env(BTreeMap::from([(
            "AWS_BEARER_TOKEN_BEDROCK".into(),
            "call-bearer".into(),
        )]));
    models
        .complete_simple(
            opi_ai::ChatModelRecord::new("amazon-bedrock", model),
            request,
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(store.0.load(Ordering::SeqCst), 0);
    assert!(fallback.received_requests().await.unwrap().is_empty());
    assert!(context.reads.lock().unwrap().iter().all(|name| matches!(
        name.as_str(),
        "AWS_MAX_ATTEMPTS" | "AWS_RETRY_MODE"
    )
        || name.to_ascii_lowercase().ends_with("_proxy")));
    assert!(
        server.received_requests().await.unwrap()[0].headers["authorization"]
            .to_str()
            .unwrap()
            .contains("AKIAIOSFODNN7EXAMPLE")
    );
}

fn signed_thinking_stream() -> Vec<u8> {
    build_bedrock_stream(&[
        ("messageStart", r#"{"role":"assistant"}"#),
        (
            "contentBlockStart",
            r#"{"start":{"reasoningContent":{}},"contentBlockIndex":0}"#,
        ),
        (
            "contentBlockDelta",
            r#"{"delta":{"reasoningContent":{"text":"fixture thought"}},"contentBlockIndex":0}"#,
        ),
        (
            "contentBlockDelta",
            r#"{"delta":{"reasoningContent":{"signature":"c2ln"}},"contentBlockIndex":0}"#,
        ),
        ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
        (
            "contentBlockStart",
            r#"{"start":{"text":{}},"contentBlockIndex":1}"#,
        ),
        (
            "contentBlockDelta",
            r#"{"delta":{"text":"answer"},"contentBlockIndex":1}"#,
        ),
        ("contentBlockStop", r#"{"contentBlockIndex":1}"#),
        ("messageStop", r#"{"stopReason":"end_turn"}"#),
        (
            "metadata",
            r#"{"usage":{"inputTokens":3,"outputTokens":4}}"#,
        ),
    ])
}

async fn complete_builtin_bedrock(
    context: Arc<dyn AuthContext>,
    overrides: &BuiltinOverrides,
) -> Result<AssistantMessage, opi_ai::CallFailure> {
    let mut models = Models::new();
    register_builtin(&mut models, context, Arc::new(HttpClient::new()), overrides).unwrap();
    let id = "us.anthropic.claude-sonnet-4-20250514-v1:0";
    let model = models.get_model("amazon-bedrock", id).unwrap();
    let mut request = text_stream_request();
    request.model = format!("amazon-bedrock:{id}");
    models
        .complete_simple(
            opi_ai::ChatModelRecord::new("amazon-bedrock", model),
            request,
            Default::default(),
        )
        .await
}

#[tokio::test]
async fn builtin_bedrock_freezes_host_attempt_budget_for_retryable_responses() {
    for (configured, max) in [("1", 1), ("2", 2), ("unparsable", 3)] {
        let peer = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(504))
            .mount(&peer)
            .await;
        let context = Arc::new(Sources {
            values: BTreeMap::from([("AWS_MAX_ATTEMPTS".into(), configured.into())]),
            ..Default::default()
        });
        let mut overrides = BuiltinOverrides::default();
        overrides.aws_auth.selection = Some(opi_ai::auth::aws::local::AwsAuthSelection::SigV4(
            test_credentials(),
        ));
        overrides
            .base_urls
            .insert("amazon-bedrock".into(), peer.uri());
        let mut models = Models::new();
        register_builtin(
            &mut models,
            context.clone(),
            Arc::new(HttpClient::new()),
            &overrides,
        )
        .unwrap();
        assert!(context.reads.lock().unwrap().is_empty());
        let id = "us.anthropic.claude-sonnet-4-20250514-v1:0";
        let model = models.get_model("amazon-bedrock", id).unwrap();
        let mut request = text_stream_request();
        request.model = format!("amazon-bedrock:{id}");
        let error = models
            .complete_simple(
                opi_ai::ChatModelRecord::new("amazon-bedrock", model),
                request.clone(),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error.cause(),
            ProviderError::ServiceFault { status: 504, .. }
        ));
        let sent = peer.received_requests().await.unwrap();
        assert_eq!(sent.len(), max, "configured attempt budget {configured}");
        for (index, attempt) in sent.iter().enumerate() {
            assert_eq!(
                attempt.headers["amz-sdk-request"],
                format!("attempt={}; max={max}", index + 1)
            );
        }
        assert_eq!(
            context
                .reads
                .lock()
                .unwrap()
                .iter()
                .filter(|name| *name == "AWS_MAX_ATTEMPTS")
                .count(),
            1,
            "the logical call reads its host budget once"
        );

        if max == 1 {
            let prepared = models
                .prepare_call(&request.model, request.clone())
                .await
                .unwrap();
            opi_ai::models::drain_to_completion(prepared.start_attempt().unwrap())
                .await
                .unwrap_err();
            assert!(prepared.retry_admission().is_none());

            let policy = opi_ai::retry::smithy::SmithyRetryConfig {
                max_attempts: 2,
                ..Default::default()
            }
            .acquisition_policy();
            let spec = request.model.clone();
            let prepared = models
                .prepare_call_with_policy(&spec, request, policy)
                .await
                .unwrap();
            opi_ai::models::drain_to_completion(prepared.start_attempt().unwrap())
                .await
                .unwrap_err();
            assert!(prepared.retry_admission().is_some());
            let sent = peer.received_requests().await.unwrap();
            assert_eq!(sent[1].headers["amz-sdk-request"], "attempt=1; max=1");
            assert_eq!(sent[2].headers["amz-sdk-request"], "attempt=1; max=2");
            assert_eq!(
                context
                    .reads
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|name| *name == "AWS_MAX_ATTEMPTS")
                    .count(),
                2,
                "the explicit policy does not consult the host budget"
            );
        }
    }
}

#[tokio::test]
async fn builtin_bedrock_prepares_one_shared_attempt_budget_per_call() {
    let peer = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(504))
        .mount(&peer)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::write(&config, "[default]\nmax_attempts=1\nretry_mode=standard\n").unwrap();
    let context = Arc::new(Sources {
        values: BTreeMap::from([
            ("AWS_CONFIG_FILE".into(), config.to_str().unwrap().into()),
            ("AWS_MAX_ATTEMPTS".into(), "invalid".into()),
        ]),
        ..Default::default()
    });
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.selection = Some(opi_ai::auth::aws::local::AwsAuthSelection::SigV4(
        test_credentials(),
    ));
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), peer.uri());
    let mut models = Models::new();
    register_builtin(
        &mut models,
        context.clone(),
        Arc::new(HttpClient::new()),
        &overrides,
    )
    .unwrap();
    let spec = "amazon-bedrock:us.anthropic.claude-sonnet-4-20250514-v1:0";
    let mut request = text_stream_request();
    request.model = spec.into();
    let first = models.prepare_call(spec, request.clone()).await.unwrap();
    std::fs::write(&config, "[default]\nmax_attempts=2\nretry_mode=adaptive\n").unwrap();
    let second = models.prepare_call(spec, request.clone()).await.unwrap();
    let explicit = models
        .prepare_call_with_policy(
            spec,
            request,
            opi_ai::retry::smithy::SmithyRetryConfig::default().acquisition_policy(),
        )
        .await
        .unwrap();
    for prepared in [&first, &second, &explicit] {
        opi_ai::models::drain_to_completion(prepared.start_attempt().unwrap())
            .await
            .unwrap_err();
    }
    assert!(first.retry_admission().is_none());
    assert!(second.retry_admission().is_some());
    assert!(explicit.retry_admission().is_some());
    let sent = peer.received_requests().await.unwrap();
    assert_eq!(sent.len(), 3);
    for (attempt, max) in sent.iter().zip(1..=3) {
        assert_eq!(
            attempt.headers["amz-sdk-request"],
            format!("attempt=1; max={max}")
        );
    }
    let reads = context.reads.lock().unwrap();
    for name in ["AWS_MAX_ATTEMPTS", "AWS_RETRY_MODE", "AWS_CONFIG_FILE"] {
        assert_eq!(
            reads.iter().filter(|key| *key == name).count(),
            2,
            "{name}: {reads:?}"
        );
    }
    assert!(!reads.iter().any(|key| key == "AWS_SHARED_CREDENTIALS_FILE"));
}

#[tokio::test]
async fn builtin_bedrock_uses_published_2026_retry_with_any_host_switch() {
    use opi_ai::retry::RetrySourcePolicy;

    let peer = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(3)
        .mount(&peer)
        .await;
    let spec = "amazon-bedrock:us.anthropic.claude-sonnet-4-20250514-v1:0";
    for flag in [None, Some("false"), Some("true")] {
        let mut values = BTreeMap::from([
            ("AWS_MAX_ATTEMPTS".into(), "2".into()),
            ("AWS_RETRY_MODE".into(), "standard".into()),
        ]);
        if let Some(value) = flag {
            values.insert("SMITHY_NEW_RETRIES_2026".into(), value.into());
        }
        let context = Arc::new(Sources {
            values,
            ..Default::default()
        });
        let mut overrides = BuiltinOverrides::default();
        overrides.aws_auth.selection = Some(opi_ai::auth::aws::local::AwsAuthSelection::SigV4(
            test_credentials(),
        ));
        overrides.aws_auth.base_url = Some(peer.uri());
        let mut models = Models::new();
        register_builtin(
            &mut models,
            context.clone(),
            Arc::new(HttpClient::new()),
            &overrides,
        )
        .unwrap();
        let auth = models
            .get_auth("amazon-bedrock", Default::default())
            .await
            .unwrap()
            .unwrap();
        let policy = models
            .registry()
            .get_provider("amazon-bedrock")
            .unwrap()
            .resolve_acquisition_policy_for_call(&auth)
            .await
            .unwrap();
        let RetrySourcePolicy::Smithy(config) = policy.source else {
            panic!("expected a Smithy retry policy for {flag:?}");
        };
        assert!(
            config.smithy_2026,
            "published Smithy constants for {flag:?}"
        );

        let mut request = text_stream_request();
        request.model = spec.into();
        let call = models.prepare_call(spec, request).await.unwrap();
        let error = opi_ai::models::drain_to_completion(call.start_attempt().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(
            error.cause(),
            ProviderError::ServiceFault { status: 503, .. }
        ));
        assert!(call.retry_admission().unwrap().delay_ms < 50, "{flag:?}");
        let reads = context.reads.lock().unwrap();
        assert!(!reads.iter().any(|name| matches!(
            name.as_str(),
            "SMITHY_NEW_RETRIES_2026" | "AWS_CONFIG_FILE" | "AWS_SHARED_CREDENTIALS_FILE"
        )));
    }
}

#[tokio::test]
async fn builtin_bedrock_ends_on_untrusted_model_certificate_with_default_budget() {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(fixture_tls_server()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let handshakes = Arc::new(AtomicUsize::new(0));
    let observed = handshakes.clone();
    let server = tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            observed.fetch_add(1, Ordering::SeqCst);
            assert!(
                acceptor.accept(tcp).await.is_err(),
                "the model CA is untrusted"
            );
        }
    });
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.selection = Some(opi_ai::auth::aws::local::AwsAuthSelection::SigV4(
        test_credentials(),
    ));
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), endpoint);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        complete_builtin_bedrock(Arc::new(Sources::default()), &overrides),
    )
    .await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    let error = result.unwrap().unwrap_err();
    assert!(matches!(error.cause(), ProviderError::Network(_)));
    assert_eq!(handshakes.load(Ordering::SeqCst), 1);
}

struct SsoPeer {
    base_url: String,
    transport: opi_ai::auth::aws::source_http::ReqwestSourceTransport,
}

impl opi_ai::auth::aws::source_http::AwsSourceTransport for SsoPeer {
    fn send(
        &self,
        mut request: opi_ai::auth::aws::source_http::SourceHttpRequest,
    ) -> BoxAuthFuture<
        '_,
        Result<
            opi_ai::auth::aws::source_http::SourceHttpResponse,
            opi_ai::auth::aws::source_http::SourceHttpError,
        >,
    > {
        let service = url::Url::parse(&request.url).unwrap();
        assert_eq!(
            service.host_str(),
            Some("portal.sso.us-east-1.amazonaws.com")
        );
        request.url = format!(
            "{}{}?{}",
            self.base_url,
            service.path(),
            service.query().unwrap()
        );
        self.transport.send(request)
    }
}

#[tokio::test]
async fn builtin_bedrock_discovers_standard_sso_token_cache() {
    let home = tempfile::tempdir().unwrap();
    let aws = home.path().join(".aws");
    let cache = aws.join("sso").join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(
        aws.join("config"),
        "[profile fixture]\nsso_session = fixture\nsso_account_id = 123456789012\nsso_role_name = TestRole\n\n[sso-session fixture]\nsso_start_url = https://fixture.awsapps.com/start\nsso_region = us-east-1\n",
    )
    .unwrap();
    // SHA-1 of the session name `fixture`, as used by the released Smithy SDK.
    std::fs::write(
        cache.join("51cff3c1f0bc59f6187e7040cc12a4e9b1eca7aa.json"),
        r#"{"accessToken":"fixture-sso-token","expiresAt":"2099-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/federation/credentials"))
        .and(wiremock::matchers::header("x-amz-sso_bearer_token", "fixture-sso-token"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"roleCredentials":{"accessKeyId":"FIXTURE_SSO_ACCESS","secretAccessKey":"fixture-secret","sessionToken":"fixture-session","expiration":4070908800000}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            signed_thinking_stream(),
            "application/vnd.amazon.eventstream",
        ))
        .mount(&server)
        .await;
    let context = Arc::new(Sources {
        values: BTreeMap::from([
            ("HOME".into(), home.path().to_str().unwrap().into()),
            ("AWS_PROFILE".into(), "fixture".into()),
            ("AWS_EC2_METADATA_DISABLED".into(), "true".into()),
        ]),
        ..Default::default()
    });
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.base_url = Some(server.uri());
    overrides.aws_auth.transport = Some(Arc::new(SsoPeer {
        base_url: server.uri(),
        transport: opi_ai::auth::aws::source_http::ReqwestSourceTransport::new(),
    }));
    complete_builtin_bedrock(context, &overrides).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url.path(), "/federation/credentials");
    assert!(
        requests[1].headers["authorization"]
            .to_str()
            .unwrap()
            .contains("FIXTURE_SSO_ACCESS")
    );
    assert_eq!(
        requests[1].headers["x-amz-security-token"],
        "fixture-session"
    );
}

#[tokio::test]
async fn builtin_bedrock_uses_standard_imds_endpoint_before_legacy_alias() {
    let server = MockServer::start().await;
    let legacy = MockServer::start().await;
    for (verb, route, body) in [
        ("PUT", "/latest/api/token", "fixture-imds-token"),
        (
            "GET",
            "/latest/meta-data/iam/security-credentials/",
            "fixture-role",
        ),
        (
            "GET",
            "/latest/meta-data/iam/security-credentials/fixture-role",
            r#"{"Code":"Success","AccessKeyId":"FIXTURE_IMDS_ACCESS","SecretAccessKey":"fixture-secret","Token":"fixture-session","Expiration":"2099-01-01T00:00:00Z"}"#,
        ),
    ] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            signed_thinking_stream(),
            "application/vnd.amazon.eventstream",
        ))
        .mount(&server)
        .await;
    let context = Arc::new(Sources {
        values: BTreeMap::from([
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT".into(), server.uri()),
            ("AWS_METADATA_SERVICE_ENDPOINT".into(), legacy.uri()),
        ]),
        ..Default::default()
    });
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.base_url = Some(server.uri());
    complete_builtin_bedrock(context, &overrides).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].url.path(), "/latest/api/token");
    assert_eq!(
        requests[1].headers["x-aws-ec2-metadata-token"],
        "fixture-imds-token"
    );
    assert_eq!(
        requests[2].headers["x-aws-ec2-metadata-token"],
        "fixture-imds-token"
    );
    assert!(
        requests[3].headers["authorization"]
            .to_str()
            .unwrap()
            .contains("FIXTURE_IMDS_ACCESS")
    );
    assert!(legacy.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn builtin_bedrock_uses_model_proxy_for_sts_and_bypasses_by_model_port() {
    let sts = MockServer::start().await;
    let model = MockServer::start().await;
    let proxy = MockServer::start().await;
    let identity = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(identity.path(), "synthetic-web-identity").unwrap();
    for peer in [&sts, &proxy] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(wiremock::matchers::body_string_contains("WebIdentityToken=synthetic-web-identity"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"<AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <AssumeRoleWithWebIdentityResult>
    <SubjectFromWebIdentityToken>fixture-subject</SubjectFromWebIdentityToken>
    <Credentials>
      <AccessKeyId>FIXTURE_STS_ACCESS</AccessKeyId>
      <SecretAccessKey>fixture-secret</SecretAccessKey>
      <SessionToken>fixture-sts-session</SessionToken>
      <Expiration>2099-01-01T00:00:00Z</Expiration>
    </Credentials>
  </AssumeRoleWithWebIdentityResult>
</AssumeRoleWithWebIdentityResponse>"#,
                "text/xml",
            ))
            .mount(peer)
            .await;
    }
    for peer in [&model, &proxy] {
        Mock::given(method("POST"))
            .and(wiremock::matchers::path_regex("^/model/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                signed_thinking_stream(),
                "application/vnd.amazon.eventstream",
            ))
            .mount(peer)
            .await;
    }
    let model_url = model.uri();
    let mut overrides = BuiltinOverrides::default();
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), model_url.clone());
    for (no_proxy, proxied) in [
        (format!("127.0.0.1:{}", sts.address().port()), true),
        (format!("127.0.0.1:{}", model.address().port()), false),
    ] {
        let context = Arc::new(Sources {
            values: BTreeMap::from([
                (
                    "AWS_WEB_IDENTITY_TOKEN_FILE".into(),
                    identity.path().to_str().unwrap().into(),
                ),
                (
                    "AWS_ROLE_ARN".into(),
                    "arn:aws:iam::123456789012:role/fixture".into(),
                ),
                ("AWS_ENDPOINT_URL_STS".into(), sts.uri()),
                (
                    "AWS_ENDPOINT_URL_SSO".into(),
                    "https://invalid-unused.example/?secret=canary".into(),
                ),
                ("HTTP_PROXY".into(), proxy.uri()),
                ("NO_PROXY".into(), no_proxy),
            ]),
            ..Default::default()
        });
        complete_builtin_bedrock(context, &overrides).await.unwrap();
        if proxied {
            let requests = proxy.received_requests().await.unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].url.path(), "/");
            assert_eq!(
                requests[1].headers["x-amz-security-token"],
                "fixture-sts-session"
            );
            assert!(sts.received_requests().await.unwrap().is_empty());
            assert!(model.received_requests().await.unwrap().is_empty());
        } else {
            assert_eq!(proxy.received_requests().await.unwrap().len(), 2);
            assert_eq!(sts.received_requests().await.unwrap().len(), 1);
            let requests = model.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests[0].headers["x-amz-security-token"],
                "fixture-sts-session"
            );
        }
    }
}

#[tokio::test]
async fn node5_placeholder_signing_rejects_selected_standard_model_endpoint_before_payload() {
    let server = MockServer::start().await;
    let client = Arc::new(
        HttpClientBuilder::new()
            .tls(TlsOptions::new().http1_only())
            .build()
            .unwrap(),
    );
    let provider =
        BedrockProvider::new(Some(server.uri()), client.clone()).with_placeholder_client(client);
    let mut model = provider.models()[0].clone();
    model.base_url = Some("https://bedrock-runtime.us-east-1.amazonaws.com".into());
    let mut request = text_stream_request();
    request.model = model.id.clone();
    let callbacks = Arc::new(AtomicUsize::new(0));
    let calls = callbacks.clone();
    // A failing callback is an independent no-network backstop if the
    // endpoint guard regresses; this test never contacts the named host.
    request.callbacks =
        opi_ai::callbacks::RequestCallbacks::new().with_async_on_payload(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                Err(opi_ai::callbacks::CallbackError::new(
                    "fixture network backstop",
                ))
            }
        });
    let auth =
        opi_ai::providers::bedrock::proxy_placeholder_auth(&server.uri(), "us-east-1").unwrap();
    let result = collect_outcome(
        provider
            .with_models(vec![model])
            .stream_prepared(request, auth),
    )
    .await;
    assert!(
        matches!(result, Err(ref error) if matches!(direct_error_cause(error), ProviderError::Config(_)))
    );
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn node5_builtin_bedrock_stored_bearer_suppresses_native_sources() {
    use opi_ai::credential::{Credential, CredentialStore};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            signed_thinking_stream(),
            "application/vnd.amazon.eventstream",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let context = Arc::new(Sources {
        values: BTreeMap::from([
            ("AWS_MAX_ATTEMPTS".into(), "3".into()),
            ("AWS_RETRY_MODE".into(), "standard".into()),
        ]),
        ..Default::default()
    });
    let store = Arc::new(opi_ai::mutation::InMemoryCredentialStore::new());
    store
        .write(
            "amazon-bedrock",
            &Credential::ApiKey("stored-bearer".into()),
        )
        .await
        .unwrap();
    let mut models = Models::new();
    models.set_credential_store(store);
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.region = Some("us-east-1".into());
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), server.uri());
    register_builtin(
        &mut models,
        context.clone(),
        Arc::new(HttpClient::new()),
        &overrides,
    )
    .unwrap();
    let id = &Catalog::builtin()
        .unwrap()
        .models("amazon-bedrock", CatalogOperation::Chat)
        .unwrap()
        .find(|model| model.id.contains("claude-sonnet-4"))
        .unwrap()
        .id;
    let model = models.get_model("amazon-bedrock", id).unwrap();
    let mut request = text_stream_request();
    request.model = format!("amazon-bedrock:{id}");
    models
        .complete_simple(
            opi_ai::ChatModelRecord::new("amazon-bedrock", model),
            request,
            Default::default(),
        )
        .await
        .unwrap();
    assert!(
        context.reads.lock().unwrap().iter().all(|name| matches!(
            name.as_str(),
            "AWS_MAX_ATTEMPTS" | "AWS_RETRY_MODE"
        ) || name
            .to_ascii_lowercase()
            .ends_with("_proxy")),
        "stored bearer and explicit region require no native source discovery"
    );
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent[0].headers["authorization"], "Bearer stored-bearer");
    assert!(!sent[0].headers.contains_key("x-amz-date"));
    assert!(!sent[0].headers.contains_key("x-amz-security-token"));
}

#[tokio::test]
async fn node5_builtin_bedrock_simple_tool_choice_reaches_wire() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            signed_thinking_stream(),
            "application/vnd.amazon.eventstream",
        ))
        .expect(2)
        .mount(&server)
        .await;
    let context = Arc::new(Sources {
        values: BTreeMap::from([("AWS_BEARER_TOKEN_BEDROCK".into(), "fixture-bearer".into())]),
        ..Default::default()
    });
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.region = Some("us-east-1".into());
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), server.uri());
    let mut models = Models::new();
    register_builtin(
        &mut models,
        context,
        Arc::new(HttpClient::new()),
        &overrides,
    )
    .unwrap();
    let id = &Catalog::builtin()
        .unwrap()
        .models("amazon-bedrock", CatalogOperation::Chat)
        .unwrap()
        .find(|model| model.id.contains("claude-sonnet-4"))
        .unwrap()
        .id;
    let model = models.get_model("amazon-bedrock", id).unwrap();
    for choice in [
        opi_ai::SimpleToolChoice::Auto,
        opi_ai::SimpleToolChoice::None,
    ] {
        let mut request = text_stream_request();
        request.context = opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            system_prompt: None,
            messages: request.context.messages().to_vec(),
            tools: vec![ToolDef {
                name: "lookup".into(),
                description: "fixture".into(),
                input_schema: serde_json::json!({"type":"object","properties":{}}),
                constrained_sampling: None,
            }],
        })
        .unwrap();
        models
            .complete_simple(
                opi_ai::ChatModelRecord::new("amazon-bedrock", model.clone()),
                request,
                opi_ai::SimpleOptions {
                    tool_choice: Some(choice),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let sent = server.received_requests().await.unwrap();
    let auto: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    let none: serde_json::Value = serde_json::from_slice(&sent[1].body).unwrap();
    assert_eq!(
        auto["toolConfig"]["toolChoice"],
        serde_json::json!({"auto":{}})
    );
    assert!(none.get("toolConfig").is_none());
}

#[tokio::test]
async fn builtin_bedrock_dispatches_published_models_with_strict_tools_and_effort() {
    use opi_ai::constrained_sampling::{ConstrainedSampling, StrictPreference};
    use opi_ai::model_info::ThinkingLevel;
    use opi_ai::provider::ThinkingConfig;
    use serde_json::json;

    let cases = [
        ("anthropic.claude-fable-5", ThinkingLevel::Max),
        ("au.anthropic.claude-sonnet-5-5", ThinkingLevel::Max),
        ("global.openai.gpt-6.1-terra", ThinkingLevel::XHigh),
        ("openai.gpt-6.1-terra", ThinkingLevel::XHigh),
        ("us.openai.gpt-6.1-terra", ThinkingLevel::XHigh),
    ];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            signed_thinking_stream(),
            "application/vnd.amazon.eventstream",
        ))
        .expect(cases.len() as u64)
        .mount(&server)
        .await;
    let auth = Arc::new(Sources {
        values: BTreeMap::from([("AWS_BEARER_TOKEN_BEDROCK".into(), "fixture-bearer".into())]),
        ..Default::default()
    });
    let mut overrides = BuiltinOverrides::default();
    overrides.aws_auth.region = Some("us-east-1".into());
    overrides
        .base_urls
        .insert("amazon-bedrock".into(), server.uri());
    let mut models = Models::new();
    register_builtin(&mut models, auth, Arc::new(HttpClient::new()), &overrides).unwrap();

    let mut request = text_stream_request();
    let schema = json!({
        "type":"object",
        "properties":{"query":{"type":"string"}}
    });
    let ordinary = ToolDef {
        name: "search".into(),
        description: "Search the fixture".into(),
        input_schema: schema.clone(),
        constrained_sampling: None,
    };
    let strict = ToolDef {
        name: "strict_search".into(),
        constrained_sampling: Some(ConstrainedSampling::JsonSchema {
            strict: StrictPreference::Require,
        }),
        ..ordinary.clone()
    };
    request.context = opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
        system_prompt: None,
        messages: request.context.messages().to_vec(),
        tools: vec![strict, ordinary],
    })
    .unwrap();
    for (id, level) in cases {
        let model = models
            .get_model("amazon-bedrock", id)
            .unwrap_or_else(|| panic!("missing builtin Bedrock model {id}"));
        let mut call = request.clone();
        call.thinking = ThinkingConfig {
            enabled: true,
            budget_tokens: None,
            level,
        };
        let result = models
            .complete_simple(
                opi_ai::ChatModelRecord::new("amazon-bedrock", model),
                call,
                Default::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{id}: {error:?}"));
        assert_eq!(result.stop_reason, StopReason::Stop, "{id}");
        assert_eq!(result.provider, "amazon-bedrock");
        assert_eq!(result.model, id);
    }

    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), cases.len());
    for (request, (id, level)) in sent.iter().zip(cases) {
        assert_eq!(request.url.path(), format!("/model/{id}/converse-stream"));
        assert_eq!(request.headers["authorization"], "Bearer fixture-bearer");
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let strict = &body["toolConfig"]["tools"][0]["toolSpec"];
        assert_eq!(strict["strict"], true, "{id}");
        assert_eq!(
            strict["inputSchema"]["json"],
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {"query":{"anyOf": [{"type":"string"}, {"type":"null"}]}}
            }),
            "{id}"
        );
        let ordinary = &body["toolConfig"]["tools"][1]["toolSpec"];
        assert!(ordinary.get("strict").is_none(), "{id}");
        assert_eq!(ordinary["inputSchema"]["json"], schema);
        let expected_fields = match level {
            ThinkingLevel::Max => json!({
                "thinking": {
                    "type": "adaptive",
                    "display": "summarized",
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"}
                },
                "output_config": {"effort": "max"},
                "anthropic_beta": ["thinking-binding-controls-2026-08-01"]
            }),
            ThinkingLevel::XHigh => json!({"reasoning":{"effort":"xhigh"}}),
            _ => unreachable!(),
        };
        assert_eq!(
            body["additionalModelRequestFields"], expected_fields,
            "{id}"
        );
    }
}

#[test]
fn bedrock_direct_catalog_uses_all_reviewed_models() {
    use opi_ai::providers::bedrock::{is_standard_bedrock_endpoint, model_catalog};

    let builtin = Catalog::builtin().unwrap();
    let expected = builtin
        .models("amazon-bedrock", CatalogOperation::Chat)
        .unwrap()
        .map(|entry| {
            let mut model = entry.to_chat_model_info().unwrap();
            if model
                .base_url
                .as_deref()
                .is_some_and(is_standard_bedrock_endpoint)
            {
                model.base_url = None;
            }
            model
        })
        .collect::<Vec<_>>();
    assert_eq!(expected.len(), 208);
    let direct = BedrockProvider::new(None, Arc::new(HttpClient::new()));
    assert_eq!(direct.models().len(), expected.len());
    assert_eq!(direct.models(), expected);
    assert_eq!(model_catalog(), expected);
}

#[test]
fn builtin_bedrock_catalog_ids_are_admitted_to_their_wire() {
    let catalog = Catalog::builtin().unwrap();
    let models = catalog
        .models("amazon-bedrock", CatalogOperation::Chat)
        .unwrap()
        .map(|entry| entry.to_chat_model_info().unwrap())
        .collect::<Vec<_>>();
    assert!(!models.is_empty());
    let provider = BedrockProvider::new(None, Arc::new(HttpClient::new())).with_models(models);
    for model in provider.models() {
        provider
            .validate_model_id(&model.id)
            .unwrap_or_else(|error| {
                panic!("catalog model {} rejected: {error}", model.id);
            });
    }
    assert!(
        provider
            .validate_model_id("unlisted.bedrock-model")
            .is_err()
    );
}

fn fixture_tls_server() -> rustls::ServerConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![
                CertificateDer::from_pem_slice(builtin_tls_fixtures::CERT_SERVER_RSA.as_bytes())
                    .unwrap(),
            ],
            PrivateKeyDer::from_pem_slice(builtin_tls_fixtures::KEY_SERVER_RSA.as_bytes()).unwrap(),
        )
        .unwrap()
}

#[tokio::test]
async fn node5_builtin_bedrock_h2_h1_signed_capture_reload_replay() {
    for h2 in [true, false] {
        let fallback = MockServer::start().await;
        let mut config = fixture_tls_server();
        config.alpn_protocols = vec![if h2 {
            b"h2".to_vec()
        } else {
            b"http/1.1".to_vec()
        }];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let captured = Arc::new(Mutex::new(Vec::new()));
        let received = captured.clone();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let (tcp, _) = accepted.unwrap();
                        let acceptor = acceptor.clone();
                        let received = received.clone();
                        connections.spawn(async move {
                            let tls = acceptor.accept(tcp).await.unwrap();
                            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(if h2 { b"h2".as_slice() } else { b"http/1.1".as_slice() }));
                            let service = service_fn(move |request: HttpRequest<Incoming>| {
                                let received = received.clone();
                                async move {
                                    let (parts, body) = request.into_parts();
                                    let body = body.collect().await.unwrap().to_bytes();
                                    received.lock().unwrap().push((parts, body));
                                    Ok::<_, std::convert::Infallible>(Response::builder().status(200).header("content-type", "application/vnd.amazon.eventstream").body(Full::new(hyper::body::Bytes::from(signed_thinking_stream()))).unwrap())
                                }
                            });
                            if h2 { let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(tls), service).await; }
                            else { let _ = hyper::server::conn::http1::Builder::new().keep_alive(false).serve_connection(TokioIo::new(tls), service).await; }
                        });
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        let context = Arc::new(Sources {
            values: BTreeMap::from([
                ("AWS_ACCESS_KEY_ID".into(), "ISOLATED_ACCESS".into()),
                ("AWS_SECRET_ACCESS_KEY".into(), "isolated-secret".into()),
                ("AWS_SESSION_TOKEN".into(), "isolated-session".into()),
                ("AWS_REGION".into(), "eu-west-1".into()),
                ("AWS_MAX_ATTEMPTS".into(), "3".into()),
                ("AWS_RETRY_MODE".into(), "standard".into()),
            ]),
            ..Default::default()
        });
        let mut overrides = BuiltinOverrides::default();
        overrides.aws_auth.base_url = Some(endpoint);
        overrides
            .base_urls
            .insert("amazon-bedrock".into(), fallback.uri());
        let client = HttpClientBuilder::new()
            .tls(
                TlsOptions::new()
                    .with_explicit_roots_pem(builtin_tls_fixtures::CERT_CA.as_bytes())
                    .unwrap(),
            )
            .build()
            .unwrap();
        let mut models = Models::new();
        register_builtin(&mut models, context.clone(), Arc::new(client), &overrides).unwrap();
        let id = &Catalog::builtin()
            .unwrap()
            .models("amazon-bedrock", CatalogOperation::Chat)
            .unwrap()
            .find(|model| model.id.contains("claude-sonnet-4") && !model.id.starts_with("us."))
            .unwrap()
            .id;
        let mut model = models.get_model("amazon-bedrock", id).unwrap();
        assert_eq!(model.base_url.as_deref(), Some(fallback.uri().as_str()));
        model.base_url = None;
        model.headers = vec![
            ("x-model-proof".into(), Some("selected-record".into())),
            ("x-priority".into(), Some("model".into())),
            ("x-removed".into(), Some("gone".into())),
            ("x-removed".into(), None),
        ];
        assert!(context.reads.lock().unwrap().is_empty());
        let mut request = text_stream_request();
        request.model = format!("amazon-bedrock:{id}");
        request
            .extra_headers
            .push(("x-priority".into(), "request".into()));
        let call = models.complete_simple(
            opi_ai::ChatModelRecord::new("amazon-bedrock", model.clone()),
            request.clone(),
            Default::default(),
        );
        assert!(context.reads.lock().unwrap().is_empty());
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.provider, "amazon-bedrock");
        assert_eq!(first.raw_stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(first.usage.input_tokens, 3);
        assert!(
            matches!(&first.content[0], AssistantContent::Thinking { thinking, signature } if thinking == "fixture thought" && signature.as_deref() == Some("c2ln"))
        );
        let reloaded = serde_json::from_slice(&serde_json::to_vec(&first).unwrap()).unwrap();
        request.context = opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            system_prompt: None,
            tools: vec![],
            messages: vec![
                Message::User(UserMessage {
                    content: vec![InputContent::Text { text: "go".into() }],
                    timestamp_ms: 0,
                }),
                Message::Assistant(reloaded),
                Message::User(UserMessage {
                    content: vec![InputContent::Text {
                        text: "next".into(),
                    }],
                    timestamp_ms: 0,
                }),
            ],
        })
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            models.complete_simple(
                opi_ai::ChatModelRecord::new("amazon-bedrock", model),
                request,
                Default::default(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = stop_tx.send(());
        server.await.unwrap();
        assert!(fallback.received_requests().await.unwrap().is_empty());
        let received = captured.lock().unwrap();
        assert_eq!(received.len(), 2);
        for (parts, body) in received.iter() {
            assert_eq!(
                parts.version,
                if h2 {
                    hyper::Version::HTTP_2
                } else {
                    hyper::Version::HTTP_11
                }
            );
            assert_eq!(parts.headers["x-model-proof"], "selected-record");
            assert_eq!(parts.headers["x-priority"], "request");
            assert!(!parts.headers.contains_key("x-removed"));
            assert_eq!(parts.headers["x-amz-security-token"], "isolated-session");
            let authorization = parts.headers["authorization"].to_str().unwrap();
            let signed_names = authorization
                .split("SignedHeaders=")
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap();
            let headers: Vec<(&str, &str)> = signed_names
                .split(';')
                .filter(|name| *name != "x-amz-security-token")
                .map(|name| {
                    (
                        name,
                        parts
                            .headers
                            .get(name)
                            .map(|value| value.to_str().unwrap())
                            .or_else(|| {
                                (name == "host").then(|| parts.uri.authority().unwrap().as_str())
                            })
                            .unwrap(),
                    )
                })
                .collect();
            let date = parts.headers["x-amz-date"].to_str().unwrap();
            let credentials = AwsCredentials {
                access_key_id: "ISOLATED_ACCESS".into(),
                secret_access_key: "isolated-secret".into(),
                session_token: Some("isolated-session".into()),
                region: "eu-west-1".into(),
                expires_at: None,
            };
            let expected = opi_ai::auth::aws::sigv4::sign_request(
                "POST",
                &parts.uri.path().replace('%', "%25"),
                "",
                &headers,
                body,
                &credentials,
                "bedrock",
                &date[..8],
                date,
            );
            assert_eq!(
                authorization,
                expected.authorization.expose_secret(),
                "actual payload and selected headers are signed"
            );
        }
        let replay: serde_json::Value = serde_json::from_slice(&received[1].1).unwrap();
        assert!(
            replay["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().unwrap())
                .any(|block| block
                    .pointer("/reasoningContent/reasoningText/signature")
                    .is_some_and(|value| value == "c2ln")),
            "canonical captured thinking is replayed: {replay}"
        );
        let reads = context.reads.lock().unwrap();
        assert!(
            !reads.iter().any(|name| matches!(
                name.as_str(),
                "HOME" | "AWS_PROFILE" | "AWS_CONFIG_FILE" | "AWS_SHARED_CREDENTIALS_FILE"
            ) || name.contains("CONTAINER")
                || name.contains("METADATA")),
            "selected pair must not probe lower sources: {reads:?}"
        );
    }
}
