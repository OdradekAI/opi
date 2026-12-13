//! Product RPC over a loopback HTTP peer. The product startup and route
//! builders are shared with the CLI; only transport and keychain are injected.

use std::path::PathBuf;
use std::time::Duration;

use opi_ai::CredentialStore;
use opi_ai::auth::oauth::copilot::{
    CopilotUrls, GitHubCopilotOAuthProvider, copilot_urls_for_domain, request_base_url,
};
use opi_ai::http::{HttpClientBuilder, ProxyConfig, RedirectPolicy, TlsOptions};
use secrecy::ExposeSecret;

use super::*;
use crate::config::{ConfigSource, stage_config};
use crate::policy::ToolSelection;
use crate::project_trust::TrustDecision;
use crate::replay_keyring::ReplayKeyring;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the saved Copilot profile differential replay peer"]
async fn observe_pi_copilot_profile() {
    let root = PathBuf::from(std::env::var_os("OPI_RADIUS_REPLAY_DIR").unwrap());
    assert!(root.is_absolute());
    let user = root.join("opi");
    let workspace = root.join("workspace");
    let keychain = root.join("synthetic-keychain");
    assert!(workspace.is_dir() && keychain.is_dir());
    let mut config = stage_config(ConfigSource {
        cli_model: std::env::var("OPI_RADIUS_REPLAY_MODEL").ok(),
        config_path: None,
        env_model: None,
        project_dir: Some(workspace.clone()),
        user_config_path: Some(user.join("config.toml")),
    })
    .unwrap()
    .with_pi_profile(Some(&root.join("pi")))
    .finalize_with_project(false)
    .unwrap();
    let (bundle, _) = build_product_session(
        &mut config,
        user.clone(),
        Box::new(move || Box::new(ReplayKeyring(keychain))),
        crate::provider_factory::CatalogStartup::Offline,
    )
    .await
    .unwrap();
    assert_eq!(bundle.provider.id(), COPILOT);

    let origin = std::env::var("OPI_COPILOT_REPLAY_ORIGIN").unwrap();
    let ca = std::fs::read(std::env::var_os("OPI_COPILOT_REPLAY_CA").unwrap()).unwrap();
    let parsed = reqwest::Url::parse(&origin).unwrap();
    assert_eq!(parsed.scheme(), "https");
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.path(), "/");
    assert!(parsed.port().is_some());
    let client = Arc::new(
        HttpClientBuilder::new()
            .tls(TlsOptions::new().with_explicit_roots_pem(&ca).unwrap())
            .redirects(RedirectPolicy::None)
            .proxy(ProxyConfig {
                url: Some("http://127.0.0.1:1".into()),
                no_proxy: Some(format!("127.0.0.1:{}", parsed.port().unwrap())),
            })
            .build()
            .unwrap(),
    );
    let urls = CopilotUrls {
        device_code_url: format!("{origin}/unexpected-device"),
        access_token_url: format!("{origin}/unexpected-poll"),
        copilot_token_url: format!("{origin}/individual/copilot_internal/v2/token"),
    };
    let flow = Arc::new(GitHubCopilotOAuthProvider::new_with_endpoints(
        urls,
        {
            let origin = origin.clone();
            Arc::new(move |domain| {
                assert_eq!(domain, "enterprise.fixture.invalid");
                let upstream = copilot_urls_for_domain(domain);
                let exchange = reqwest::Url::parse(&upstream.copilot_token_url).unwrap();
                assert_eq!(exchange.host_str(), Some("api.enterprise.fixture.invalid"));
                CopilotUrls {
                    device_code_url: format!("{origin}/unexpected-device"),
                    access_token_url: format!("{origin}/unexpected-poll"),
                    copilot_token_url: format!("{origin}/enterprise{}", exchange.path()),
                }
            })
        },
        {
            let origin = origin.clone();
            Arc::new(move |token, domain| {
                let base = request_base_url(Some(token), domain);
                assert!(base.starts_with(&format!("{origin}/")));
                base
            })
        },
        Vec::new(),
        Duration::from_secs(15),
        client.client().clone(),
    ));
    let allow_env = std::env::var_os("OPI_COPILOT_REPLAY_USE_ENV").is_some();
    let (mut provider, auth) = build_copilot_with_client(&bundle.resolver, flow, client).unwrap();
    match bundle.store.read(COPILOT).await.unwrap() {
        Some(opi_ai::Credential::OAuthToken {
            access,
            enterprise_domain,
            base_url,
            ..
        }) => {
            assert!(base_url.is_none());
            assert!(
                request_base_url(Some(access.expose_secret()), enterprise_domain.as_deref())
                    .starts_with(&format!("{origin}/"))
            );
        }
        None if allow_env => {
            // Verify the production endpoint and auth source before substituting
            // the loopback peer on each static model route.
            let resolved = auth.resolve().await.unwrap();
            assert_eq!(resolved.base_url, None);
            assert!(matches!(
                resolved.provenance.source,
                opi_ai::AuthProvenanceSource::Environment { name } if name == COPILOT_ENV
            ));
            let models = provider
                .models()
                .iter()
                .cloned()
                .map(|mut model| {
                    assert_eq!(
                        model.base_url.as_deref(),
                        Some(crate::github_copilot::GITHUB_COPILOT_DEFAULT_BASE_URL)
                    );
                    model.base_url = Some(origin.clone());
                    model
                })
                .collect();
            provider.replace_model_catalog(models).unwrap();
        }
        _ => panic!("expected Copilot fixture credential"),
    }
    let mut startup = crate::runtime_packages::start_installed_package_runtime_with_trust(
        &workspace,
        &user,
        TrustDecision::Untrusted,
    )
    .await;
    startup.diagnostics.extend(bundle.diagnostics);
    let mut runner = crate::rpc::RpcRunner::new_with_runtime_packages_and_auth(
        provider,
        config.defaults.model.clone(),
        config,
        workspace,
        false,
        ToolSelection::Disabled,
        Some(std::fs::read_to_string(root.join("system.txt")).unwrap()),
        Vec::new(),
        startup,
        None,
        None,
        auth,
        Some(bundle.store),
        bundle.extra_routes,
    )
    .unwrap();
    println!("OPI_COPILOT_REPLAY_EXIT={}", runner.run().await);
}
