use super::*;
use opi_ai::auth::OAuthCredential;
use opi_ai::http::{HttpClientBuilder, ProxyConfig};
use opi_ai::providers::openai_codex::OpenAiCodexResponsesProvider;
use opi_coding_agent::config::OpiConfig;
use opi_coding_agent::credential_store::{
    FakeKeyringBackend, KEYCHAIN_PRESENCE_SERVICE, KEYCHAIN_SERVICE, KeyringBackendFactory,
};
use opi_coding_agent::project_trust::TrustDecision;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::Arc;

/// Drive both production stdio cores through the Codex adapter with a
/// loopback endpoint and credentials confined to this process.
#[test]
#[ignore = "requires the product tool event replay peer"]
fn observe_product_tool_events() {
    const PROVIDER: &str = "openai-codex";
    const PROMPT: &str = "record the fixture";
    let peer: SocketAddrV4 = std::env::var("OPI_PRODUCT_TOOL_PEER")
        .unwrap()
        .parse()
        .unwrap();
    assert!(peer.ip().is_loopback() && peer.port() != 0);
    let workspace = PathBuf::from(std::env::var_os("OPI_PRODUCT_TOOL_ROOT").unwrap());
    assert!(workspace.is_absolute() && workspace.is_dir());
    let id = std::env::var("OPI_PRODUCT_TOOL_MODEL").unwrap();
    let model = format!("{PROVIDER}:{id}");
    let mut info = opi_coding_agent::openai_codex::openai_codex_catalog()
        .into_iter()
        .find(|info| info.id == id)
        .expect("published Codex model");
    let base = format!("http://{peer}/backend-api");
    info.base_url = Some(base.clone());
    let client = HttpClientBuilder::new()
        .proxy(ProxyConfig::default())
        .build()
        .unwrap();
    let provider = Box::new(OpenAiCodexResponsesProvider::new(
        Some(base),
        vec![info],
        Arc::new(client),
    ));

    let access = std::env::var("OPI_PRODUCT_TOOL_ACCESS").unwrap();
    assert!(access.starts_with("fixture.") && access.ends_with(".fixture"));
    let credential = OAuthCredential {
        access: access.into(),
        refresh: "fixture-refresh".into(),
        expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
        base_url: None,
        account_id: Some("fixture-product-events".into()),
        client_id: None,
        enterprise_domain: None,
        available_model_ids: None,
        available_classifier_model_ids: None,
        scopes: None,
    };
    let keyring = FakeKeyringBackend::default();
    keyring.seed_credential(KEYCHAIN_SERVICE, PROVIDER, &credential.into());
    keyring.seed_raw(KEYCHAIN_PRESENCE_SERVICE, PROVIDER, "oauth_token");
    let factory: KeyringBackendFactory = Box::new(move || Box::new(keyring));
    let mut args = vec![
        "opi",
        "--offline",
        "--no-tools",
        "--no-trust",
        "--model",
        &model,
    ];
    let mode = std::env::var("OPI_PRODUCT_TOOL_MODE").unwrap();
    match mode.as_str() {
        "rpc" => args.push("--rpc"),
        "json" => args.push("--json"),
        "compact" => args.extend(["--json", "--json-compact"]),
        _ => panic!("unknown fixture mode"),
    }
    let cli = Cli::try_parse_from(args).unwrap();
    let mut config = OpiConfig::default();
    config.defaults.model = model;
    config.thinking.enabled = false;
    config.compaction.enabled = false;
    let user = workspace.join("opi");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    println!();
    let code = runtime.block_on(async {
        if cli.rpc {
            run_rpc_core(
                &cli,
                &config,
                None,
                None,
                ToolSelection::Disabled,
                TrustDecision::Untrusted,
                workspace,
                user,
                factory,
                Some(provider),
                CommandOutput::stdio(),
                RpcTransport::Stdio(None),
            )
            .await
        } else {
            run_non_interactive_core(
                &cli,
                &config,
                PROMPT,
                None,
                None,
                ToolSelection::Disabled,
                TrustDecision::Untrusted,
                workspace,
                user,
                factory,
                Some(provider),
                CommandOutput::stdio(),
                |_| {},
            )
            .await
        }
    });
    assert_eq!(code, 0, "product exit code");
}
