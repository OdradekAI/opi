use super::*;
use crate::replay_keyring::ReplayKeyring;
use opi_coding_agent::credential_store::KeyringBackendFactory;
use opi_coding_agent::project_trust::ProjectTrustCli;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

/// Exercise the terminal product cores with a synthetic keychain and
/// literal loopback HTTP endpoints.
#[test]
#[ignore = "requires a startup catalog replay peer"]
fn observe_startup_public_catalog() {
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
    let action = std::env::var("OPI_CATALOG_REPLAY_ACTION").unwrap();
    let model = std::env::var("OPI_CATALOG_REPLAY_MODEL").unwrap();
    let openrouter = model.starts_with("openrouter:") || model == "profile";
    assert!(openrouter || model.starts_with("openai:"));
    let model = (model != "profile").then_some(model);
    let system_path = root.join("system.txt");
    let mut args = vec![
        "opi",
        "--no-tools",
        "--no-trust",
        "--system",
        system_path.to_str().unwrap(),
    ];
    if let Some(model) = model.as_deref() {
        args.extend(["--model", model]);
    }
    if std::env::var_os("OPI_CATALOG_REPLAY_OFFLINE").is_some() {
        args.push("--offline");
    }
    match action.as_str() {
        "rpc" => args.push("--rpc"),
        "list" => args.extend(["--list-models", "--json"]),
        "json" => args.extend(["--json", "print fixture"]),
        "print" => args.extend(["--non-interactive", "print fixture"]),
        "tui" => {}
        _ => panic!("unexpected replay action"),
    }
    let cli = Cli::try_parse_from(args).unwrap();
    let tools = resolve_tool_selection(ToolFlags {
        tools: cli.tools.clone(),
        no_tools: cli.no_tools,
        no_builtin_tools: cli.no_builtin_tools,
    });
    let endpoint = Some(PublicCatalogEndpoint::Loopback(peer));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let exit = runtime.block_on(async {
        let (config, trust) = resolve_headless_trust_config_core(
            ConfigSource {
                cli_model: model,
                config_path: None,
                env_model: None,
                project_dir: Some(workspace.clone()),
                user_config_path: Some(user_dir.join("config.toml")),
            },
            Some(workspace.clone()),
            user_dir.clone(),
            ProjectTrustCli {
                trust: false,
                no_trust: true,
            },
            None,
            None,
            openrouter.then(|| root.join("pi")).as_deref(),
        )
        .await
        .unwrap();
        if openrouter {
            assert_eq!(
                config.providers.openrouter.base_url.as_deref(),
                Some(format!("http://{peer}/api/v1").as_str())
            );
            assert!(config.providers.openrouter.proxy.is_none());
        } else {
            assert_eq!(
                std::env::var("OPENAI_API_KEY").as_deref(),
                Ok("synthetic-catalog-chat-key")
            );
            assert_eq!(
                config.providers.openai.base_url.as_deref(),
                Some(format!("http://{peer}/v1").as_str())
            );
        }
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
                    RpcTransport::Stdio(endpoint),
                )
                .await
            }
            "print" | "json" => {
                run_non_interactive_core(
                    &cli,
                    &config,
                    "print fixture",
                    None,
                    None,
                    tools,
                    trust,
                    workspace,
                    user_dir,
                    factory,
                    None,
                    CommandOutput::stdio(),
                    |_| {},
                )
                .await
            }
            "tui" => {
                run_interactive_core(
                    &cli,
                    &config,
                    trust,
                    None,
                    None,
                    tools,
                    workspace,
                    user_dir,
                    factory,
                    endpoint,
                    |harness, model, theme, keybindings| async move {
                        opi_coding_agent::interactive::run_interactive_tui(
                            harness,
                            model,
                            &theme,
                            keybindings,
                        )
                        .await
                    },
                )
                .await;
                0
            }
            _ => unreachable!(),
        }
    });
    println!("OPI_CATALOG_REPLAY_EXIT={exit}");
}
