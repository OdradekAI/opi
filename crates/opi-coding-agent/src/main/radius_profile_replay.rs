use super::*;
use crate::replay_keyring::ReplayKeyring;
use opi_coding_agent::credential_store::KeyringBackendFactory;
use std::path::PathBuf;

/// Stdio replay of the same production command cores over a synthetic,
/// restartable keychain backend. See replay_radius_profile.py.
#[test]
#[ignore = "requires an isolated differential replay directory"]
fn observe_radius_profile() {
    let home = PathBuf::from(
        std::env::var_os("OPI_RADIUS_REPLAY_DIR").expect("explicit replay directory"),
    );
    assert!(home.is_absolute());
    let user_dir = home.join("opi");
    let workspace = home.join("workspace");
    let keychain = home.join("synthetic-keychain");
    assert!(workspace.is_dir() && keychain.is_dir());
    let factory: KeyringBackendFactory = Box::new(move || Box::new(ReplayKeyring(keychain)));
    let action = std::env::var("OPI_RADIUS_REPLAY_ACTION").expect("replay action");
    let system_path = home.join("system.txt");
    let cli = Cli::try_parse_from([
        "opi",
        "--rpc",
        "--no-tools",
        "--no-trust",
        "--system",
        system_path.to_str().unwrap(),
    ])
    .expect("parse replay CLI input");
    let tools = resolve_tool_selection(ToolFlags {
        tools: cli.tools.clone(),
        no_tools: cli.no_tools,
        no_builtin_tools: cli.no_builtin_tools,
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let code = runtime.block_on(async {
        let (config, trust) = resolve_headless_trust_config_core(
            ConfigSource {
                cli_model: std::env::var("OPI_RADIUS_REPLAY_MODEL").ok(),
                config_path: None,
                env_model: None,
                project_dir: Some(workspace.clone()),
                user_config_path: Some(user_dir.join("config.toml")),
            },
            Some(workspace.clone()),
            user_dir.clone(),
            opi_coding_agent::project_trust::ProjectTrustCli {
                trust: false,
                no_trust: true,
            },
            None,
            None,
            opi_coding_agent::config::pi_profile_dir().as_deref(),
        )
        .await
        .expect("resolve replay profile");
        match action.as_str() {
            "list" => emit_command_outcome(
                &run_list_models_command_core(&config, true, user_dir, factory).await,
            ),
            "rpc" => {
                run_rpc_core(
                    &cli,
                    &config,
                    None,
                    None,
                    tools,
                    trust,
                    workspace,
                    user_dir,
                    factory,
                    None,
                    CommandOutput::stdio(),
                    RpcTransport::Stdio(None),
                )
                .await
            }
            "logout" => {
                let bundle = opi_coding_agent::provider_factory::build_provider_bundle(
                    &config, user_dir, factory,
                )
                .await
                .unwrap();
                let provider = std::env::var("OPI_REPLAY_LOGOUT_PROVIDER")
                    .unwrap_or_else(|_| "radius".to_owned());
                opi_coding_agent::provider_factory::logout_stored_credential(
                    &bundle.store,
                    &provider,
                )
                .await
                .unwrap();
                0
            }
            other => panic!("unexpected replay action {other}"),
        }
    });
    println!("OPI_RADIUS_REPLAY_EXIT={code}");
}
