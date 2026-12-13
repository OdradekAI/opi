use opi_ai::model_info::{ThinkingLevel, WireApi, WireCompat};
use opi_coding_agent::config::{ConfigError, ConfigSource, load_config_file, resolve_config};

#[path = "custom_provider_map/configured_auth.rs"]
mod configured_auth;

static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    ENV_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct EnvVarGuard {
    key: String,
    original: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(key: &str, value: &str) -> Self {
        let guard = Self {
            key: key.to_owned(),
            original: std::env::var_os(key),
        };
        // SAFETY: callers hold ENV_MUTEX for this guard's entire lifetime.
        unsafe { std::env::set_var(key, value) };
        guard
    }

    fn remove(key: &str) -> Self {
        let guard = Self {
            key: key.to_owned(),
            original: std::env::var_os(key),
        };
        // SAFETY: callers hold ENV_MUTEX for this guard's entire lifetime.
        unsafe { std::env::remove_var(key) };
        guard
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.original {
            // SAFETY: the guard is dropped before its caller releases ENV_MUTEX.
            Some(value) => unsafe { std::env::set_var(&self.key, value) },
            // SAFETY: the guard is dropped before its caller releases ENV_MUTEX.
            None => unsafe { std::env::remove_var(&self.key) },
        }
    }
}

fn write_config(root: &std::path::Path, relative: &str, contents: &str) -> std::path::PathBuf {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, contents).unwrap();
    path
}

#[test]
fn custom_provider_api_and_base_url_precedence() {
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        r#"
[providers.custom.acme]
name = "Acme"
base_url = "https://provider.example"
api_key_env = "ACME_API_KEY"
auth_scheme = "bearer"
api = "openai-completions"

[[providers.custom.acme.models]]
id = "inherited"
display_name = "Inherited"
context_window = 128000
max_output_tokens = 4096

[[providers.custom.acme.models]]
id = "anthropic"
display_name = "Anthropic"
api = "anthropic-messages"
base_url = "https://model.example"
context_window = 200000
max_output_tokens = 8192
"#,
    );

    let config = load_config_file(&path).unwrap();
    let provider = &config.providers.custom["acme"];
    assert_eq!(provider.id, "acme");
    assert_eq!(provider.name, "Acme");
    assert_eq!(provider.models[0].wire_api, WireApi::OpenAiCompletions);
    assert_eq!(provider.models[0].base_url, None);
    assert_eq!(provider.models[1].wire_api, WireApi::AnthropicMessages);
    assert_eq!(
        provider.models[1].base_url.as_deref(),
        Some("https://model.example")
    );
    assert_eq!(
        provider.base_url.as_deref(),
        Some("https://provider.example")
    );
}

#[test]
fn custom_integer_pricing_threshold_keeps_precision_above_two_to_the_53() {
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        r#"
[providers.custom.acme]
api_key_env = "ACME_API_KEY"
base_url = "https://fixture.invalid"
api = "openai-completions"
[[providers.custom.acme.models]]
id = "fixture"
context_window = 8192
max_output_tokens = 512
[providers.custom.acme.models.pricing]
input = 1.0
[[providers.custom.acme.models.pricing.tiers]]
input_tokens_above = 9007199254740993
input = 3.0
"#,
    );
    let config = load_config_file(&path).unwrap();
    let pricing = config.providers.custom["acme"].models[0]
        .pricing
        .as_ref()
        .unwrap();
    let threshold = 9_007_199_254_740_993_u64;
    assert_eq!(
        pricing.tiers[0].input_tokens_above.to_string(),
        threshold.to_string()
    );
    assert_eq!(pricing.effective(threshold).input_cost_per_mtok, 1.0);
    assert_eq!(pricing.effective(threshold + 1).input_cost_per_mtok, 3.0);
}

#[test]
fn custom_provider_decodes_three_wires_thinking_compat_and_pricing() {
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        r#"
[providers.custom.acme]
name = "Acme"
base_url = "https://api.acme.example"
api_key_env = "ACME_API_KEY"
auth_scheme = "bearer"
headers = { "X-Acme" = "opi" }

[[providers.custom.acme.models]]
id = "claude-model"
display_name = "Claude Model"
api = "anthropic-messages"
context_window = 200000
max_output_tokens = 32000
supports_images = true
supports_streaming = true
supports_thinking = true
thinking_level_map = { off = true, minimal = "low", xhigh = false, max = false }

[providers.custom.acme.models.compat]
api = "anthropic-messages"
supports_eager_tool_input_streaming = false
supports_message_threads = true

[providers.custom.acme.models.pricing]
input = 3.0
output = 15.0
cache_read = 0.3
cache_write = 3.75

[[providers.custom.acme.models.pricing.tiers]]
input_tokens_above = 272000
input = 6.0
output = 22.5
cache_read = 0.6
cache_write = 7.5

[[providers.custom.acme.models]]
id = "chat-model"
api = "openai-completions"
context_window = 128000
max_output_tokens = 8192

[providers.custom.acme.models.compat]
api = "openai-completions"
max_tokens_field = "max_completion_tokens"
strict_tool_schema = true
supports_reasoning_effort = true

[[providers.custom.acme.models]]
id = "responses-model"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192

[providers.custom.acme.models.compat]
api = "openai-responses"
store = false
reasoning_effort = "high"
strict_tools = true
send_session_id_header = false
"#,
    );

    let config = load_config_file(&path).unwrap();
    let provider = &config.providers.custom["acme"];
    assert_eq!(provider.api_key_env, "ACME_API_KEY");
    assert_eq!(provider.headers, vec![("X-Acme".into(), "opi".into())]);
    assert_eq!(provider.models.len(), 3);

    let claude = &provider.models[0];
    assert_eq!(
        claude
            .thinking_level_map
            .resolve(ThinkingLevel::None)
            .unwrap(),
        None
    );
    assert_eq!(
        claude
            .thinking_level_map
            .resolve(ThinkingLevel::Minimal)
            .unwrap(),
        Some("low".into())
    );
    assert!(
        claude
            .thinking_level_map
            .resolve(ThinkingLevel::XHigh)
            .is_err()
    );
    let pricing = claude.pricing.as_ref().unwrap();
    assert_eq!(pricing.base.input_cost_per_mtok, 3.0);
    assert_eq!(pricing.effective(272000).input_cost_per_mtok, 3.0);
    assert_eq!(pricing.effective(272001).input_cost_per_mtok, 6.0);
    assert!(matches!(
        claude.compat,
        WireCompat::AnthropicMessages(ref compat)
            if !compat.supports_eager_tool_input_streaming
                && compat.supports_message_threads == Some(true)
    ));
    assert!(matches!(
        provider.models[1].compat,
        WireCompat::OpenAiCompletions(ref compat)
            if compat.max_tokens_field.as_deref() == Some("max_completion_tokens")
                && compat.strict_tool_schema
                && compat.supports_reasoning_effort == Some(true)
    ));
    assert!(matches!(
        provider.models[2].compat,
        WireCompat::OpenAiResponses(ref compat)
            if compat.store == Some(false)
                && compat.reasoning_effort.as_deref() == Some("high")
                && compat.source.supports_strict_mode == Some(true)
                && !compat.send_session_id_header
    ));
}

#[test]
fn invalid_custom_provider_contracts_fail_at_load() {
    let cases = [
        (
            "unknown wire",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "not-a-wire"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
        (
            "disabled wire",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-codex-responses"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
        (
            "missing api",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
        (
            "duplicate model",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-completions"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
        (
            "compat mismatch",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-completions"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
[providers.custom.bad.models.compat]
api = "anthropic-messages"
"#,
        ),
        (
            "invalid limits",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-completions"
[[providers.custom.bad.models]]
id = "m"
context_window = 0
max_output_tokens = 0
"#,
        ),
        (
            "invalid tier",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-completions"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
[providers.custom.bad.models.pricing]
input = 1
output = 1
cache_read = 0
cache_write = 0
[[providers.custom.bad.models.pricing.tiers]]
input_tokens_above = 0
input = 1
output = 1
cache_read = 0
cache_write = 0
"#,
        ),
        (
            "reserved header",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-completions"
headers = { authorization = "secret" }
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
        (
            "invalid header name",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "bearer"
api = "openai-completions"
headers = { "bad:name" = "value" }
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
        (
            "Responses affinity header in a mixed-wire profile",
            r#"[providers.custom.bad]
base_url = "https://fixture.invalid"
api = "openai-responses"
headers = { "session-id" = "secret" }
[[providers.custom.bad.models]]
id = "responses"
context_window = 8192
max_output_tokens = 512
[[providers.custom.bad.models]]
id = "chat"
api = "openai-completions"
context_window = 8192
max_output_tokens = 512
"#,
        ),
        (
            "reserved authentication header in a Responses-only profile",
            r#"[providers.custom.bad]
base_url = "https://fixture.invalid"
api = "openai-responses"
headers = { Authorization = "secret" }
[[providers.custom.bad.models]]
id = "responses"
context_window = 8192
max_output_tokens = 512
"#,
        ),
        (
            "Anthropic beta in a mixed-wire profile",
            r#"[providers.custom.bad]
base_url = "https://fixture.invalid"
api = "anthropic-messages"
headers = { "Anthropic-Beta" = "fixture-beta" }
[[providers.custom.bad.models]]
id = "messages"
context_window = 8192
max_output_tokens = 512
[[providers.custom.bad.models]]
id = "chat"
api = "openai-completions"
context_window = 8192
max_output_tokens = 512
"#,
        ),
        (
            "reserved authentication header in an Anthropic-only profile",
            r#"[providers.custom.bad]
base_url = "https://fixture.invalid"
api = "anthropic-messages"
headers = { "X-API-Key" = "secret" }
[[providers.custom.bad.models]]
id = "messages"
context_window = 8192
max_output_tokens = 512
"#,
        ),
        (
            "invalid auth combination",
            r#"[providers.custom.bad]
api_key_env = "KEY"
auth_scheme = "api-key"
api = "openai-responses"
[[providers.custom.bad.models]]
id = "m"
context_window = 1
max_output_tokens = 1
"#,
        ),
    ];

    for (name, contents) in cases {
        let root = tempfile::tempdir().unwrap();
        let path = write_config(root.path(), "config.toml", contents);
        let error = load_config_file(&path).unwrap_err().to_string();
        assert!(
            error.contains("bad"),
            "{name}: error must carry provider id: {error}"
        );
        assert!(!error.contains("secret"), "{name}: secret leaked: {error}");
    }
}

#[test]
fn wrong_wire_custom_compat_fields_fail_at_load() {
    let cases = [
        (
            "anthropic rejects Responses field",
            "anthropic-messages",
            "strict_tools = true",
            "compat.strict_tools",
        ),
        (
            "Responses rejects Chat field",
            "openai-responses",
            "max_tokens_field = \"max_completion_tokens\"",
            "compat.max_tokens_field",
        ),
        (
            "Chat rejects Anthropic field",
            "openai-completions",
            "supports_temperature = false",
            "compat.supports_temperature",
        ),
        (
            "Anthropic rejects the Responses cache key mode",
            "anthropic-messages",
            "prompt_cache_key_mode = \"disabled\"",
            "compat.prompt_cache_key_mode",
        ),
        (
            "Chat rejects the Responses cache key mode",
            "openai-completions",
            "prompt_cache_key_mode = \"disabled\"",
            "compat.prompt_cache_key_mode",
        ),
        (
            "Responses rejects the Anthropic threads flag",
            "openai-responses",
            "supports_message_threads = true",
            "compat.supports_message_threads",
        ),
    ];

    for (name, api, compat, expected_field) in cases {
        let root = tempfile::tempdir().unwrap();
        let path = write_config(
            root.path(),
            "config.toml",
            &format!(
                r#"
[providers.custom.bad]
base_url = "https://api.example"
api_key_env = "BAD_API_KEY"
auth_scheme = "bearer"

[[providers.custom.bad.models]]
id = "m"
api = "{api}"
context_window = 128000
max_output_tokens = 4096

[providers.custom.bad.models.compat]
{compat}
"#
            ),
        );
        let error = load_config_file(&path).expect_err(name);
        match &error {
            ConfigError::InvalidCustomProvider {
                provider,
                model,
                field,
                ..
            } => {
                assert_eq!(provider, "bad", "{name}");
                assert_eq!(model.as_deref(), Some("m"), "{name}");
                assert_eq!(*field, expected_field, "{name}");
            }
            _ => panic!("{name}: {error}"),
        }
    }
}

#[test]
fn custom_provider_final_merge_validates_once() {
    let root = tempfile::tempdir().unwrap();
    let user = write_config(
        root.path(),
        "user/config.toml",
        r#"
[providers.custom.acme]
api_key_env = "ACME_API_KEY"
auth_scheme = "bearer"
[[providers.custom.acme.models]]
id = "m"
context_window = 128000
max_output_tokens = 4096
"#,
    );
    write_config(
        root.path(),
        "project/.opi/config.toml",
        r#"
[providers.custom.acme]
api = "openai-completions"
base_url = "https://api.acme.example"
"#,
    );

    let config = resolve_config(ConfigSource {
        cli_model: None,
        config_path: None,
        env_model: None,
        project_dir: Some(root.path().join("project")),
        user_config_path: Some(user),
    })
    .unwrap();
    assert_eq!(
        config.providers.custom["acme"].models[0].wire_api,
        WireApi::OpenAiCompletions
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // Serializes process-env mutation; awaited local HTTP work never re-acquires this lock.
async fn custom_mapped_provider_routes_three_wires_with_lazy_shared_env_auth() {
    use futures_util::StreamExt;
    use opi_ai::AssistantStreamEvent;
    use opi_ai::provider::{CacheRetention, Request, ThinkingConfig};
    use opi_ai::{AuthProvenanceSource, CompatMetadata, Models};
    use opi_coding_agent::credential_store::FakeKeyringBackend;
    use opi_coding_agent::provider_factory::build_provider_bundle;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env_lock = lock_env();
    let server = MockServer::start().await;
    for (route, body) in [
        (
            "/anthropic/v1/messages",
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"a\",\"model\":\"claude\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n\
             event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ),
        (
            "/v1/chat/completions",
            "data: {\"id\":\"c\",\"model\":\"chat\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n\
             data: [DONE]\n\n",
        ),
        (
            "/v1/responses",
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"model\":\"responses\"}}\n\n\
             event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"model\":\"responses\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;
    }

    let env_name = "OPI_TEST_CUSTOM_MAPPED_SHARED_AUTH_1416";
    let _env = EnvVarGuard::remove(env_name);
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        &format!(
            r#"
[defaults]
model = "acme:claude"

[providers.custom.acme]
base_url = "{base}"
api_key_env = "{env_name}"
auth_scheme = "bearer"
headers = {{ "X-Acme" = "opi" }}

[[providers.custom.acme.models]]
id = "claude"
api = "anthropic-messages"
base_url = "{base}/anthropic"
context_window = 200000
max_output_tokens = 8192

[[providers.custom.acme.models]]
id = "chat"
api = "openai-completions"
context_window = 128000
max_output_tokens = 8192

[[providers.custom.acme.models]]
id = "responses"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192
"#,
            base = server.uri()
        ),
    );
    let config = load_config_file(&path).unwrap();
    let bundle = build_provider_bundle(
        &config,
        root.path().to_path_buf(),
        Box::new(|| Box::new(FakeKeyringBackend::new())),
    )
    .await
    .expect("custom provider bundle constructs before auth exists");
    assert_eq!(bundle.provider.id(), "acme");
    assert_eq!(bundle.provider.models().len(), 3);
    // Phase 17.5: auth moved off the provider object onto the collection route.
    // Register the bundle's resolver so prepare_call resolves env auth per
    // logical call (one per model), observing the env value current at each call.
    let mut collection = Models::new();
    collection
        .register_route(
            bundle.provider,
            bundle.auth_resolver,
            AuthProvenanceSource::Environment {
                name: env_name.into(),
            },
            CompatMetadata::default(),
        )
        .expect("register acme route");

    for (index, model) in ["claude", "chat", "responses"].into_iter().enumerate() {
        // SAFETY: serialized by ENV_MUTEX and restored by EnvVarGuard.
        unsafe { std::env::set_var(env_name, format!("token-{index}")) };
        let request = Request {
            projection: Default::default(),
            transport: Default::default(),
            model: format!("acme:{model}"),
            context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
                system_prompt: None,
                messages: vec![],
                tools: vec![],
            })
            .expect("valid context declarations"),
            max_tokens: None,
            temperature: None,
            sampling_params: Default::default(),
            thinking: ThinkingConfig::default(),
            stop_sequences: vec![],
            metadata: None,
            cancel: CancellationToken::new(),
            timeout: None,
            extra_headers: vec![],
            cache_retention: CacheRetention::None,
            session_id: None,
            telemetry_context: None,
            callbacks: Default::default(),
        };
        let spec = request.model.clone();
        let prepared = collection
            .prepare_call(&spec, request)
            .await
            .expect("prepare_call resolves the acme route");
        let mut stream = prepared.start_attempt().expect("start_attempt");
        while let Some(event) = stream.next().await {
            match event {
                Ok(
                    AssistantStreamEvent::Done { ref message, .. }
                    | AssistantStreamEvent::Error { ref message, .. },
                ) => {
                    assert_eq!(message.provider, "acme");
                    break;
                }
                Err(error) => panic!("mapped provider stream failed: {error}"),
                _ => {}
            }
        }
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let expected_auth = format!("Bearer token-{index}");
        assert_eq!(
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some(expected_auth.as_str())
        );
        assert_eq!(
            request
                .headers
                .get("x-acme")
                .and_then(|value| value.to_str().ok()),
            Some("opi")
        );
    }
    assert!(
        requests[0].headers.get("anthropic-beta").is_none(),
        "custom Anthropic Bearer must not inherit direct Anthropic OAuth headers"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // Serializes process-env mutation; awaited local HTTP work never re-acquires this lock.
async fn production_custom_provider_reloads_store_then_env_auth_for_each_stream() {
    use futures_util::StreamExt;
    use opi_ai::credential::Credential;
    use opi_ai::provider::{CacheRetention, Request, ThinkingConfig};
    use opi_ai::{AuthProvenanceSource, CompatMetadata, Models};
    use opi_coding_agent::credential_store::{
        FakeKeyringBackend, KEYCHAIN_PRESENCE_SERVICE, KEYCHAIN_SERVICE, KeyringBackend,
    };
    use opi_coding_agent::provider_factory::build_provider_bundle;
    use secrecy::SecretString;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env_lock = lock_env();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"id\":\"c\",\"model\":\"chat\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n\
                     data: [DONE]\n\n",
                ),
        )
        .expect(2)
        .mount(&server)
        .await;

    let env_name = "OPI_TEST_CUSTOM_ROTATING_SOURCE_1416";
    let _env = EnvVarGuard::set(env_name, "env-token-after-rotation");

    let backend = FakeKeyringBackend::new();
    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "acme", "api_key");
    backend.seed_credential(
        KEYCHAIN_SERVICE,
        "acme",
        &Credential::ApiKey(SecretString::new("stored-token-at-build".into()).into()),
    );
    let injected_backend = backend.clone();
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        &format!(
            r#"
[defaults]
model = "acme:chat"

[providers.custom.acme]
base_url = "{base}"
api_key_env = "{env_name}"
auth_scheme = "bearer"

[[providers.custom.acme.models]]
id = "chat"
api = "openai-completions"
context_window = 128000
max_output_tokens = 8192
"#,
            base = server.uri()
        ),
    );
    let config = load_config_file(&path).unwrap();
    let bundle = build_provider_bundle(
        &config,
        root.path().to_path_buf(),
        Box::new(move || Box::new(injected_backend)),
    )
    .await
    .expect("custom provider builds with the stored credential present");

    let request = || Request {
        projection: Default::default(),
        transport: Default::default(),
        model: "acme:chat".into(),
        context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            system_prompt: None,
            messages: vec![],
            tools: vec![],
        })
        .expect("valid context declarations"),
        max_tokens: None,
        temperature: None,
        sampling_params: Default::default(),
        thinking: ThinkingConfig::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: CancellationToken::new(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: CacheRetention::None,
        session_id: None,
        telemetry_context: None,
        callbacks: Default::default(),
    };
    // Phase 17.5: auth moved off the provider object onto the collection route.
    // Each prepare_call resolves auth once: the first call reads the stored
    // credential; after the store entries are deleted, the second call falls
    // back to the env value (a new logical call, not a mid-retry re-resolution).
    let mut collection = Models::new();
    collection
        .register_route(
            bundle.provider,
            bundle.auth_resolver,
            AuthProvenanceSource::CredentialStore {
                kind: "keychain".into(),
            },
            CompatMetadata::default(),
        )
        .expect("register acme route");
    let prepared = collection
        .prepare_call("acme:chat", request())
        .await
        .expect("first prepare_call");
    let mut first = prepared.start_attempt().expect("first start_attempt");
    while let Some(event) = first.next().await {
        event.unwrap();
    }

    KeyringBackend::delete(&backend, KEYCHAIN_SERVICE, "acme").unwrap();
    KeyringBackend::delete(&backend, KEYCHAIN_PRESENCE_SERVICE, "acme").unwrap();
    let prepared = collection
        .prepare_call("acme:chat", request())
        .await
        .expect("second prepare_call");
    let mut second = prepared.start_attempt().expect("second start_attempt");
    while let Some(event) = second.next().await {
        event.unwrap();
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer stored-token-at-build")
    );
    assert_eq!(
        requests[1]
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer env-token-after-rotation")
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // Serializes process-env mutation; awaited local HTTP work never re-acquires this lock.
async fn production_custom_provider_redacts_401_and_403_for_all_three_wires() {
    use futures_util::StreamExt;
    use opi_ai::provider::{
        CacheRetention, ProviderError, ProviderErrorSummary, Request, ThinkingConfig,
    };
    use opi_ai::{AuthProvenanceSource, CompatMetadata, Models};
    use opi_coding_agent::credential_store::FakeKeyringBackend;
    use opi_coding_agent::provider_factory::build_provider_bundle;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env_lock = lock_env();
    let env_name = "OPI_TEST_CUSTOM_AUTH_FAILURE_1416";
    let _env = EnvVarGuard::set(env_name, "factory-auth-token-DO-NOT-LEAK");

    for status in [401, 403] {
        for (api, model, route) in [
            ("anthropic-messages", "claude", "/v1/messages"),
            ("openai-completions", "chat", "/v1/chat/completions"),
            ("openai-responses", "responses", "/v1/responses"),
        ] {
            let server = MockServer::start().await;
            let response_canary = format!("echo-canary-{status}-{model}-DO-NOT-LEAK");
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(status).set_body_string(response_canary.clone()),
                )
                .expect(1)
                .mount(&server)
                .await;

            let root = tempfile::tempdir().unwrap();
            let config_path = write_config(
                root.path(),
                "config.toml",
                &format!(
                    r#"
[defaults]
model = "acme:{model}"

[providers.custom.acme]
base_url = "{base}"
api_key_env = "{env_name}"
auth_scheme = "bearer"

[[providers.custom.acme.models]]
id = "{model}"
api = "{api}"
context_window = 128000
max_output_tokens = 8192
"#,
                    base = server.uri()
                ),
            );
            let config = load_config_file(&config_path).unwrap();
            let bundle = build_provider_bundle(
                &config,
                root.path().to_path_buf(),
                Box::new(|| Box::new(FakeKeyringBackend::new())),
            )
            .await
            .expect("production custom provider bundle");
            let request = Request {
                projection: Default::default(),
                transport: Default::default(),
                model: format!("acme:{model}"),
                context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
                    system_prompt: None,
                    messages: vec![],
                    tools: vec![],
                })
                .expect("valid context declarations"),
                max_tokens: None,
                temperature: None,
                sampling_params: Default::default(),
                thinking: ThinkingConfig::default(),
                stop_sequences: vec![],
                metadata: None,
                cancel: CancellationToken::new(),
                timeout: None,
                extra_headers: vec![],
                cache_retention: CacheRetention::None,
                session_id: None,
                telemetry_context: None,
                callbacks: Default::default(),
            };

            // Phase 17.5: route through the collection so prepare_call resolves
            // auth; the 401/403 redaction is preserved by the provider error path.
            let mut collection = Models::new();
            collection
                .register_route(
                    bundle.provider,
                    bundle.auth_resolver,
                    AuthProvenanceSource::Environment {
                        name: env_name.into(),
                    },
                    CompatMetadata::default(),
                )
                .expect("register acme route");
            let spec = request.model.clone();
            let prepared = collection
                .prepare_call(&spec, request)
                .await
                .expect("prepare_call");
            let error = prepared
                .start_attempt()
                .expect("start_attempt")
                .next()
                .await
                .expect("auth failure stream item")
                .expect_err("401/403 must fail");
            let ProviderError::StreamFailure(failure) = &error else {
                panic!("accepted projection retains failure facts: {error:?}");
            };
            assert!(failure.message().projection.is_some());
            assert!(
                matches!(
                    failure.cause(),
                    ProviderError::AuthFailed(reason)
                        if reason == &ProviderErrorSummary::authentication_rejected()
                ),
                "{api} {status} must be a bodyless static-auth failure: {error:?}"
            );
            assert!(
                !error.is_retryable(),
                "{api} {status} auth failure must not be retryable"
            );
            let rendered = format!("{error:?} {error}");
            assert!(
                !rendered.contains(&response_canary),
                "{api} {status} leaked echoed response body: {rendered}"
            );
            assert!(
                !rendered.contains("factory-auth-token-DO-NOT-LEAK"),
                "{api} {status} leaked credential: {rendered}"
            );
        }
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // Serializes process-env mutation; awaited local HTTP work never re-acquires this lock.
async fn custom_responses_affinity_defaults_and_opt_out_reach_the_wire() {
    use futures_util::StreamExt;
    use opi_ai::provider::{CacheRetention, Request, ThinkingConfig};
    use opi_ai::{AuthProvenanceSource, CompatMetadata, Models};
    use opi_coding_agent::credential_store::FakeKeyringBackend;
    use opi_coding_agent::provider_factory::build_provider_bundle;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env_lock = lock_env();
    let scenarios = [
        ("omitted", CacheRetention::None, true, true),
        ("auto", CacheRetention::None, true, true),
        ("enabled", CacheRetention::None, true, true),
        ("mode-disabled", CacheRetention::None, false, true),
        ("enabled", CacheRetention::Disabled, false, false),
        ("legacy-disabled", CacheRetention::None, false, false),
    ];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"model\":\"responses\"}}\n\n\
                     event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"model\":\"responses\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
                ),
        )
        .expect(scenarios.len() as u64)
        .mount(&server)
        .await;

    let env_name = "OPI_TEST_CUSTOM_RESPONSES_AFFINITY_1416";
    let _env = EnvVarGuard::set(env_name, "custom-responses-token");
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        &format!(
            r#"
[defaults]
model = "acme:omitted"

[providers.custom.acme]
base_url = "{base}"
api_key_env = "{env_name}"
auth_scheme = "bearer"

[[providers.custom.acme.models]]
id = "omitted"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192

[[providers.custom.acme.models]]
id = "enabled"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192

[providers.custom.acme.models.compat]
prompt_cache_key_mode = "enabled"

[[providers.custom.acme.models]]
id = "auto"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192

[providers.custom.acme.models.compat]
prompt_cache_key_mode = "auto"

[[providers.custom.acme.models]]
id = "mode-disabled"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192

[providers.custom.acme.models.compat]
prompt_cache_key_mode = "disabled"

[[providers.custom.acme.models]]
id = "legacy-disabled"
api = "openai-responses"
context_window = 128000
max_output_tokens = 8192

[providers.custom.acme.models.compat]
send_session_id_header = false
"#,
            base = server.uri()
        ),
    );
    let config = load_config_file(&path).unwrap();
    let bundle = build_provider_bundle(
        &config,
        root.path().to_path_buf(),
        Box::new(|| Box::new(FakeKeyringBackend::new())),
    )
    .await
    .expect("custom responses provider bundle");
    // Phase 17.5: route through the collection so prepare_call resolves env auth.
    let mut collection = Models::new();
    collection
        .register_route(
            bundle.provider,
            bundle.auth_resolver,
            AuthProvenanceSource::Environment {
                name: env_name.into(),
            },
            CompatMetadata::default(),
        )
        .expect("register acme route");

    for (model, cache_retention, _, _) in scenarios {
        let request = Request {
            projection: Default::default(),
            transport: Default::default(),
            model: format!("acme:{model}"),
            context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
                system_prompt: None,
                messages: vec![],
                tools: vec![],
            })
            .expect("valid context declarations"),
            max_tokens: None,
            temperature: None,
            sampling_params: Default::default(),
            thinking: ThinkingConfig::default(),
            stop_sequences: vec![],
            metadata: None,
            cancel: CancellationToken::new(),
            timeout: None,
            extra_headers: vec![],
            cache_retention,
            session_id: Some(format!("session-custom-{model}")),
            telemetry_context: None,
            callbacks: Default::default(),
        };
        let spec = request.model.clone();
        let prepared = collection
            .prepare_call(&spec, request)
            .await
            .expect("prepare_call");
        let mut stream = prepared.start_attempt().expect("start_attempt");
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), scenarios.len());
    for (request, (model, retention, has_key, has_headers)) in requests.iter().zip(scenarios) {
        let session_id = format!("session-custom-{model}");
        let body = request.body_json::<serde_json::Value>().unwrap();
        assert_eq!(body["model"], model);
        assert_eq!(
            body.get("prompt_cache_key")
                .and_then(serde_json::Value::as_str),
            has_key.then_some(session_id.as_str()),
            "{model} {retention:?} cache key"
        );
        for name in ["session-id", "x-client-request-id"] {
            assert_eq!(
                request
                    .headers
                    .get(name)
                    .and_then(|value| value.to_str().ok()),
                has_headers.then_some(session_id.as_str()),
                "{model} {retention:?} {name}"
            );
        }
        assert!(request.headers.get("session_id").is_none());
    }
    server.verify().await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // The fixture route reads its isolated environment key during preparation.
async fn custom_anthropic_configured_beta_reaches_the_wire() {
    use opi_ai::callbacks::RequestCallbacks;
    use opi_ai::provider::{CacheRetention, Request};
    use opi_ai::{AuthProvenanceSource, ChatStream, Models};
    use opi_coding_agent::credential_store::FakeKeyringBackend;
    use opi_coding_agent::provider_factory::build_provider_bundle;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _lock = lock_env();
    let env_name = "OPI_TEST_CUSTOM_ANTHROPIC_BETA";
    let _env = EnvVarGuard::set(env_name, "fixture-route-key");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"a\",\"model\":\"claude\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n\
                     event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
                     event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ),
        )
        .expect(2)
        .mount(&server)
        .await;
    let root = tempfile::tempdir().unwrap();
    let file = write_config(
        root.path(),
        "config.toml",
        &format!(
            r#"[defaults]
model = "acme:claude"
[providers.custom.acme]
base_url = "{}"
api_key_env = "{env_name}"
auth_scheme = "api-key"
api = "anthropic-messages"
headers = {{ "Anthropic-Beta" = " route-beta, route-beta, tail " }}
[[providers.custom.acme.models]]
id = "claude"
context_window = 8192
max_output_tokens = 512
"#,
            server.uri(),
        ),
    );
    let config = load_config_file(&file).unwrap();
    let bundle = build_provider_bundle(
        &config,
        root.path().to_path_buf(),
        Box::new(|| Box::new(FakeKeyringBackend::new())),
    )
    .await
    .unwrap();
    let mut models = Models::new();
    models
        .register_route(
            bundle.provider,
            bundle.auth_resolver,
            AuthProvenanceSource::Environment {
                name: env_name.into(),
            },
            Default::default(),
        )
        .unwrap();
    for callbacks in [
        RequestCallbacks::new(),
        RequestCallbacks::new().with_chat_headers(vec![("anthropic-beta".into(), None)]),
    ] {
        let request = Request {
            projection: Default::default(),
            transport: Default::default(),
            model: "acme:claude".into(),
            context: opi_ai::transcript::normalize_context(Default::default()).unwrap(),
            max_tokens: None,
            temperature: None,
            sampling_params: None,
            thinking: Default::default(),
            stop_sequences: vec![],
            metadata: None,
            cancel: Default::default(),
            timeout: None,
            extra_headers: vec![],
            cache_retention: CacheRetention::Disabled,
            session_id: Some("fixture-session".into()),
            telemetry_context: None,
            callbacks,
        };
        let prepared = models.prepare_call("acme:claude", request).await.unwrap();
        assert_eq!(
            ChatStream::new(prepared.start_attempt().unwrap())
                .result()
                .await
                .unwrap()
                .response_id
                .as_deref(),
            Some("a")
        );
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].headers["anthropic-beta"], "route-beta,tail");
    assert!(requests[1].headers.get("anthropic-beta").is_none());
    for request in requests {
        assert_eq!(request.headers["x-api-key"], "fixture-route-key");
        let body = request.body_json::<serde_json::Value>().unwrap();
        assert!(body.get("betas").is_none());
        assert!(!body.to_string().contains("cache_control"));
    }
    server.verify().await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // Fixture auth owns the environment lock until the HTTP call completes.
async fn custom_responses_configured_and_call_affinity_reach_the_wire() {
    use opi_ai::provider::{CacheRetention, Request};
    use opi_ai::{AuthProvenanceSource, ChatStream, Models};
    use opi_coding_agent::credential_store::FakeKeyringBackend;
    use opi_coding_agent::provider_factory::build_provider_bundle;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _lock = lock_env();
    let env_name = "OPI_TEST_CUSTOM_RESPONSES_HEADER_OVERRIDES";
    let _env = EnvVarGuard::set(env_name, "fixture-route-token");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"model\":\"responses\"}}\n\n\
                     data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let root = tempfile::tempdir().unwrap();
    let file = write_config(
        root.path(),
        "config.toml",
        &format!(
            r#"[defaults]
model = "acme:responses"
[providers.custom.acme]
base_url = "{}"
api_key_env = "{env_name}"
api = "openai-responses"
headers = {{ "Session-Id" = "route-session", "X-Client-Request-Id" = "route-request" }}
[[providers.custom.acme.models]]
id = "responses"
context_window = 8192
max_output_tokens = 512
"#,
            server.uri(),
        ),
    );
    let config = load_config_file(&file).unwrap();
    let bundle = build_provider_bundle(
        &config,
        root.path().to_path_buf(),
        Box::new(|| Box::new(FakeKeyringBackend::new())),
    )
    .await
    .unwrap();
    let mut models = Models::new();
    models
        .register_route(
            bundle.provider,
            bundle.auth_resolver,
            AuthProvenanceSource::Environment {
                name: env_name.into(),
            },
            Default::default(),
        )
        .unwrap();
    let request = Request {
        projection: Default::default(),
        transport: Default::default(),
        model: "acme:responses".into(),
        context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            system_prompt: None,
            messages: vec![],
            tools: vec![],
        })
        .unwrap(),
        max_tokens: None,
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: vec![("x-client-request-id".into(), "call-request".into())],
        cache_retention: CacheRetention::Short,
        session_id: Some("derived-session".into()),
        telemetry_context: None,
        callbacks: Default::default(),
    };
    let call = models
        .prepare_call("acme:responses", request)
        .await
        .unwrap();
    ChatStream::new(call.start_attempt().unwrap())
        .result()
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.headers["session-id"], "route-session");
    assert_eq!(request.headers["x-client-request-id"], "call-request");
    assert_eq!(
        request.headers["authorization"],
        "Bearer fixture-route-token"
    );
    assert_eq!(
        request.body_json::<serde_json::Value>().unwrap()["prompt_cache_key"],
        "derived-session"
    );
    server.verify().await;
}

#[tokio::test]
async fn custom_responses_omitted_source_controls_keep_legacy_values_in_catalog_snapshots() {
    let root = tempfile::tempdir().unwrap();
    let path = write_config(
        root.path(),
        "config.toml",
        r#"
[providers.custom.acme]
base_url = "http://127.0.0.1:1"
api_key_env = "UNUSED_OFFLINE_KEY"
auth_scheme = "bearer"
[[providers.custom.acme.models]]
id = "omitted"
api = "openai-responses"
context_window = 1000
max_output_tokens = 100
[[providers.custom.acme.models]]
id = "empty"
api = "openai-responses"
context_window = 1000
max_output_tokens = 100
[providers.custom.acme.models.compat]
api = "openai-responses"
[[providers.custom.acme.models]]
id = "false"
api = "openai-responses"
context_window = 1000
max_output_tokens = 100
[providers.custom.acme.models.compat]
strict_tools = false
send_session_id_header = false
prompt_cache_key_mode = "disabled"
[[providers.custom.acme.models]]
id = "true"
api = "openai-responses"
context_window = 1000
max_output_tokens = 100
[providers.custom.acme.models.compat]
strict_tools = true
"#,
    );
    let config = load_config_file(&path).unwrap();
    let models = config.providers.custom["acme"].models.clone();
    let store = opi_ai::catalog::ModelsStore::open(root.path().join("models.json")).unwrap();
    let entry = opi_ai::catalog::ModelsStoreEntry {
        models: models.iter().cloned().map(Into::into).collect(),
        ..Default::default()
    };
    store
        .begin()
        .commit(std::collections::HashMap::from([(
            "acme".to_owned(),
            entry,
        )]))
        .await
        .unwrap();
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
    for (index, model) in models.iter().enumerate() {
        let strict = model.id == "true";
        let WireCompat::OpenAiResponses(compat) = &model.compat else {
            panic!("Responses compat")
        };
        assert_eq!(
            compat.source.supports_strict_mode,
            Some(strict),
            "{}",
            model.id
        );
        assert_eq!(
            compat.source.supports_grammar_tools,
            Some(false),
            "{}",
            model.id
        );
        assert_eq!(
            compat.source.supports_mid_convo_effort,
            Some(false),
            "{}",
            model.id
        );
        let frozen = &document["providers"]["acme"]["models"][index]["x-opi"]["compat"];
        assert_eq!(frozen["strictTools"], strict);
        assert_eq!(frozen["sendSessionIdHeader"], model.id != "false");
        assert_eq!(
            frozen["promptCacheKeyMode"].as_str(),
            (model.id == "false").then_some("disabled")
        );
        assert_eq!(frozen["supportsOpenAIGrammarTools"], false);
        assert_eq!(frozen["supportsMidConvoEffort"], false);
        assert!(frozen["supportsMidConvoSystemMessages"].is_null());
        assert!(frozen["supportsAdditionalTools"].is_null());
        assert!(frozen["supportsToolSearch"].is_null());
    }
    let restored = opi_ai::catalog::ModelsStore::open(store.path())
        .unwrap()
        .snapshot();
    for (expected, actual) in models.iter().zip(&restored.catalogs["acme"].models) {
        let opi_ai::catalog::CatalogRecord::Chat(actual) = actual else {
            panic!("chat record")
        };
        assert_eq!(expected.compat, actual.compat);
    }
}

#[tokio::test]
async fn custom_chat_host_integer_priorities_remain_exact_in_store_and_compiler() {
    for priority in [0_i64, -7, i64::MAX] {
        let root = tempfile::tempdir().unwrap();
        let text = format!(
            r#"
[providers.custom.acme]
base_url = "http://127.0.0.1:1"
api_key_env = "UNUSED_PRIORITY_AUTH"
auth_scheme = "bearer"
[[providers.custom.acme.models]]
id = "priority"
api = "openai-completions"
context_window = 1000
max_output_tokens = 100
[providers.custom.acme.models.compat]
vllm_priority = {priority}
"#
        );
        let config = load_config_file(&write_config(root.path(), "config.toml", &text)).unwrap();
        let model = config.providers.custom["acme"].models[0].clone();
        let store = opi_ai::catalog::ModelsStore::open(root.path().join("models.json")).unwrap();
        store
            .begin()
            .commit(std::collections::HashMap::from([(
                "acme".into(),
                opi_ai::catalog::ModelsStoreEntry {
                    models: vec![model.clone().into()],
                    ..Default::default()
                },
            )]))
            .await
            .unwrap();
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
        assert_eq!(
            document["providers"]["acme"]["models"][0]["x-opi"]["compat"]["vllmPriority"].as_i64(),
            Some(priority)
        );
        let provider = opi_ai::providers::openai::OpenAiChatProvider::for_route(
            Some("http://127.0.0.1:1".into()),
            "acme".into(),
            Default::default(),
            vec![model],
            std::sync::Arc::new(opi_ai::http::HttpClient::new()),
        );
        let request = opi_ai::provider::Request {
            model: "acme:priority".into(),
            context: opi_ai::transcript::normalize_context(Default::default()).unwrap(),
            max_tokens: Some(16),
            temperature: None,
            sampling_params: Default::default(),
            thinking: Default::default(),
            stop_sequences: vec![],
            metadata: None,
            cancel: Default::default(),
            timeout: None,
            extra_headers: vec![],
            cache_retention: Default::default(),
            session_id: None,
            telemetry_context: None,
            callbacks: Default::default(),
            projection: Default::default(),
            transport: Default::default(),
        };
        assert_eq!(
            provider.build_request_body(&request).unwrap()["priority"].as_i64(),
            Some(priority)
        );
    }
}
