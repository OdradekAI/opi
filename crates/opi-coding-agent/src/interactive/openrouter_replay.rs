use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use crate::config::load_config_file;
use crate::credential_store::KeyringBackendFactory;
use crate::harness::{CodingHarness, InteractiveCodingHooks};
use crate::oauth::OAuthEndpointConfig;
use crate::policy::ToolSelection;
use crate::project_trust::TrustDecision;
use crate::provider_factory::{CatalogStartup, PublicCatalogEndpoint, build_product_session};
use crate::replay_keyring::ReplayKeyring;

use super::{Keybindings, run_interactive_tui};

/// Run the real slash-command, login presenter, and picker on a PTY. Only
/// the protected-store backend and HTTP origins are supplied by the fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated OpenRouter terminal and loopback peer"]
async fn observe_openrouter_terminal() {
    let root = PathBuf::from(std::env::var_os("OPI_CATALOG_REPLAY_DIR").unwrap());
    let peer: SocketAddrV4 = std::env::var("OPI_CATALOG_REPLAY_PEER")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(*peer.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(peer.port(), 0);
    assert!(root.is_absolute());
    let workspace = root.join("workspace");
    let user_dir = root.join("opi");
    let keychain = root.join("synthetic-keychain");
    assert!(workspace.is_dir() && keychain.is_dir());
    let factory: KeyringBackendFactory = Box::new(move || Box::new(ReplayKeyring(keychain)));
    let mut config = load_config_file(&user_dir.join("config.toml")).unwrap();
    let origin = format!("http://{peer}");
    assert_eq!(
        config.providers.openrouter.base_url.as_deref(),
        Some(format!("{origin}/api/v1").as_str())
    );
    assert!(config.providers.openrouter.proxy.is_none());
    assert!(config.defaults.model.starts_with("openrouter:"));
    let startup = if std::env::var_os("PI_OFFLINE").is_some() {
        CatalogStartup::Offline
    } else {
        CatalogStartup::Session
    };
    let (bundle, refresh) = build_product_session(&mut config, user_dir.clone(), factory, startup)
        .await
        .unwrap();
    let model = config.defaults.model.clone();
    let theme = config.defaults.theme.clone();
    let mut harness = CodingHarness::builder(
        bundle.provider,
        model.clone(),
        config,
        workspace,
        TrustDecision::Untrusted,
    )
    .global_config_dir(user_dir)
    .tool_selection(ToolSelection::Disabled)
    .hooks(Box::new(InteractiveCodingHooks::new(false)))
    .user_system_prompt("Respond concisely.")
    .auth_resolver(bundle.auth_resolver)
    .credential_store(bundle.store)
    .extra_routes(bundle.extra_routes)
    .build();
    harness.oauth_registry = Some(bundle.registry);
    harness.oauth_endpoints = OAuthEndpointConfig::with_test_base_url(
        origin,
        Duration::from_secs(25),
        Duration::from_secs(25),
    );
    harness.oauth_http_client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    harness.set_startup_public_catalog(
        refresh.map(|refresh| (refresh, PublicCatalogEndpoint::Loopback(peer))),
    );
    run_interactive_tui(harness, model, &theme, Keybindings::default())
        .await
        .unwrap();
}
