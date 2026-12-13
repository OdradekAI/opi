mod credentials;
mod terminal;

use std::env;
use std::error::Error;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use opi_ai::auth::OAuthProvider;
use opi_ai::auth::oauth::{
    anthropic, builtin_oauth_provider, chatgpt::OpenAiChatGptOAuthProvider, codex, copilot,
    kimi_coding::KimiCodingOAuthProvider, meta, no_redirect_client, openrouter, radius, xai,
};
use opi_ai::providers::{BuiltinProviderProfile, builtin_provider_profiles};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use terminal::{LoginMode, Terminal, write_stdout};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned());
    let command = args.next().unwrap_or_default();
    let providers: Vec<_> = builtin_provider_profiles()
        .iter()
        .filter(|profile| profile.oauth)
        .collect();

    match command.as_str() {
        "" | "help" | "--help" | "-h" => {
            let mut help = String::from(
                "Usage: opi-ai <command> [provider]\n\nCommands:\n  login [provider]  Login to an OAuth provider\n  list              List available providers\n\nProviders:\n",
            );
            for provider in providers {
                help.push_str(&format!(
                    "  {:20} {}\n",
                    provider.id,
                    display_name(provider)
                ));
            }
            write_stdout(&help)?;
        }
        "list" => {
            for provider in providers {
                write_stdout(&format!("{:20} {}\n", provider.id, display_name(provider)))?;
            }
        }
        "login" => {
            let mut provider = None;
            let mut mode = LoginMode::Manual;
            for arg in args {
                let requested = match arg.as_str() {
                    "--browser" => LoginMode::Browser,
                    "--no-browser" => LoginMode::Headless,
                    _ => {
                        provider.get_or_insert(arg);
                        continue;
                    }
                };
                if mode != LoginMode::Manual && mode != requested {
                    return Err("Use either --browser or --no-browser".into());
                }
                mode = requested;
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let id = provider.as_deref().filter(|id| !id.is_empty());
            let result = runtime.block_on(login(id, &providers, mode));
            // A callback can finish while a blocking console read is still
            // pending. After the flow and file commit settle, stdin belongs
            // to the exiting process and must not hold up its shutdown.
            runtime.shutdown_background();
            result?;
        }
        _ => return Err(format!("Unknown command: {command}").into()),
    }
    Ok(())
}

fn display_name(profile: &BuiltinProviderProfile) -> &str {
    match profile.id {
        "openai-codex" => "OpenAI Codex",
        _ => profile.name,
    }
}

async fn login(
    id: Option<&str>,
    providers: &[&BuiltinProviderProfile],
    mode: LoginMode,
) -> Result<(), Box<dyn Error>> {
    let cancellation = CancellationToken::new();
    let login = login_and_save(id, providers, mode, cancellation.clone());
    if mode == LoginMode::Manual {
        return login.await;
    }
    let mut login = std::pin::pin!(login);
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            signal?;
            cancellation.cancel();
            // Let the provider close any pending browser callback before exit.
            // A provider that already accepted the grant can have work in
            // progress that does not observe cancellation.
            let _ = tokio::time::timeout(Duration::from_secs(2), login.as_mut()).await;
            Err("Login cancelled.".into())
        }
        result = login.as_mut() => result,
    }
}

async fn login_and_save(
    id: Option<&str>,
    providers: &[&BuiltinProviderProfile],
    mode: LoginMode,
    cancellation: CancellationToken,
) -> Result<(), Box<dyn Error>> {
    let terminal = Terminal::new(cancellation.clone());
    let id = match id {
        Some(id) => id,
        None => {
            for (index, profile) in providers.iter().enumerate() {
                write_stdout(&format!("  {}. {}\n", index + 1, display_name(profile)))?;
            }
            let Some(answer) = terminal
                .question(&terminal::number_prompt(providers.len()))
                .await?
            else {
                return Ok(());
            };
            terminal::selected(&answer, providers).map_or("", |profile| profile.id)
        }
    };

    let flow = login_flow(id)?.ok_or_else(|| format!("Unknown provider: {id}"))?;
    let presenter = terminal.presenter(id, mode);
    let credential = match flow.login(&presenter).await {
        Ok(credential) => credential,
        Err(_) if presenter.input_closed() => return Ok(()),
        Err(error) => return Err(presenter.error_message(error).into()),
    };
    if cancellation.is_cancelled() {
        return Err("Login cancelled.".into());
    }
    credentials::save(Path::new("auth.json"), id, &credential)?;
    write_stdout("\nCredentials saved to auth.json\n")?;
    Ok(())
}

fn login_flow(id: &str) -> Result<Option<Arc<dyn OAuthProvider>>, Box<dyn Error>> {
    let client = extra_ca_client()?;
    match id {
        "openai" => {
            // The standalone CLI only owns this invocation, not an app installation.
            Ok(Some(Arc::new(
                OpenAiChatGptOAuthProvider::with_http_client(
                    client.unwrap_or_else(no_redirect_client),
                    Some("Pi".to_owned()),
                    Some(Uuid::new_v4().to_string()),
                ),
            )))
        }
        "kimi-coding" => {
            let oauth_host = ["KIMI_CODE_OAUTH_HOST", "KIMI_OAUTH_HOST"]
                .into_iter()
                .filter_map(|name| env::var(name).ok())
                .find(|value| !value.is_empty());
            let Some(host) = oauth_host else {
                return Ok(Some(match client {
                    Some(client) => Arc::new(KimiCodingOAuthProvider::with_http_client(client)),
                    None => Arc::new(KimiCodingOAuthProvider::production()),
                }));
            };
            let url = url::Url::parse(&host).map_err(|_| "Invalid Kimi OAuth host")?;
            let loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
                None => false,
            };
            if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err("Invalid Kimi OAuth host".into());
            }
            Ok(Some(Arc::new(client.map_or_else(
                || KimiCodingOAuthProvider::new_with_oauth_host(&host),
                |client| KimiCodingOAuthProvider::with_http_client(client).with_oauth_host(&host),
            ))))
        }
        _ => Ok(match client {
            Some(client) => login_flow_with_client(id, client),
            None => builtin_oauth_provider(id),
        }),
    }
}

fn extra_ca_client() -> Result<Option<reqwest::Client>, Box<dyn Error>> {
    let Some(path) = env::var_os("NODE_EXTRA_CA_CERTS").filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let pem = std::fs::read(path).map_err(|_| "Could not read NODE_EXTRA_CA_CERTS")?;
    let roots = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|_| "Invalid certificate in NODE_EXTRA_CA_CERTS")?;
    if roots.is_empty() {
        return Err("No certificates in NODE_EXTRA_CA_CERTS".into());
    }
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    for root in roots {
        builder = builder.add_root_certificate(root);
    }
    Ok(Some(builder.build()?))
}

fn login_flow_with_client(id: &str, client: reqwest::Client) -> Option<Arc<dyn OAuthProvider>> {
    Some(match id {
        "anthropic" => Arc::new(anthropic::AnthropicOAuthProvider::with_http_client(
            anthropic::ANTHROPIC_AUTHORIZE_URL.to_owned(),
            anthropic::ANTHROPIC_TOKEN_URL.to_owned(),
            anthropic::ANTHROPIC_CLIENT_ID.to_owned(),
            Duration::from_secs(300),
            client,
        )),
        "github-copilot" => Arc::new(copilot::GitHubCopilotOAuthProvider::with_http_client(
            client,
        )),
        "meta" => Arc::new(meta::MetaOAuthProvider::with_http_client(client)),
        "openai-codex" => Arc::new(codex::CodexOAuthProvider::with_http_client(client)),
        "openrouter" => Arc::new(openrouter::OpenRouterOAuthProvider::with_http_client(
            openrouter::OPENROUTER_AUTHORIZE_URL.to_owned(),
            openrouter::OPENROUTER_TOKEN_URL.to_owned(),
            openrouter::OPENROUTER_LOGIN_TIMEOUT,
            client,
        )),
        "radius" => Arc::new(radius::RadiusOAuthProvider::with_http_client(client)),
        "xai" => Arc::new(xai::XaiOAuthProvider::with_http_client(client)),
        _ => return None,
    })
}
