use clap::Parser;

use opi_coding_agent::cli::Cli;
use opi_coding_agent::config::ConfigSource;
use opi_coding_agent::harness::ResumeInfo;
use opi_coding_agent::policy::{
    RunMode, ToolFlags, ToolRuntimeConfig, ToolSelection, resolve_tool_selection,
};
use opi_coding_agent::provider_factory::{CatalogStartup, PublicCatalogEndpoint};

#[cfg(test)]
#[path = "main/catalog_startup_replay.rs"]
mod catalog_startup_replay;
#[cfg(test)]
#[path = "main/product_tool_events_replay.rs"]
mod product_tool_events_replay;
#[cfg(test)]
#[path = "main/radius_profile_replay.rs"]
mod radius_profile_replay;
#[cfg(test)]
mod replay_keyring;
#[cfg(test)]
use opi_coding_agent::credential_store;

fn main() {
    let pi_profile = opi_coding_agent::config::pi_profile_dir();
    // Load .env if present (for local development/testing convenience).
    dotenvy::dotenv().ok();

    let cli = Cli::parse();

    // Handle shell completion generation early — no config/provider needed.
    if let Some(shell) = cli.generate_completion {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        let shell: clap_complete::Shell = shell.into();
        clap_complete::generate(shell, &mut cmd, "opi", &mut std::io::stdout());
        return;
    }

    if cli.verbose {
        eprintln!("opi {} - debug mode", env!("CARGO_PKG_VERSION"));
    }

    // Handle package subcommands before provider construction.
    if let Some(opi_coding_agent::cli::Command::Package { command }) = &cli.command {
        let workspace_root = std::env::current_dir().unwrap_or_default();
        let user_config_dir = opi_coding_agent::config::user_config_dir();
        let exit_code = opi_coding_agent::package_cli::handle_package_command(
            command,
            workspace_root,
            user_config_dir,
        );
        std::process::exit(exit_code);
    }

    // Handle the top-level `opi doctor` command before provider construction.
    // Doctor is network-free and must not require credentials or a provider.
    if let Some(opi_coding_agent::cli::Command::Doctor { json, scope }) = &cli.command {
        let (config, config_error) = match resolve_headless_trust_config_blocking(&cli, None) {
            Ok((config, _)) => (config, None),
            Err(StartupTrustConfigError::Config(error)) => {
                (opi_coding_agent::config::OpiConfig::default(), Some(error))
            }
            Err(error) => {
                eprintln!("opi: {error}");
                std::process::exit(error.exit_code());
            }
        };
        let exit_code = run_doctor_cli(scope.as_deref(), *json, config, config_error);
        std::process::exit(exit_code);
    }

    // Handle --export-session early — local file render only, with no provider
    // or network needed.
    if let Some(session_ref) = cli.export_session.clone() {
        let exit_code = run_export_session(
            session_ref,
            cli.output.clone(),
            cli.format,
            cli.full_tree,
            cli.exclude_tool_output,
            cli.exclude_thinking,
            cli.redact,
        );
        std::process::exit(exit_code);
    }

    // Handle --list-models early -- needs config but not a full provider session.
    if cli.list_models {
        let config = match resolve_headless_trust_config_blocking(&cli, pi_profile.as_deref()) {
            Ok((config, _)) => config,
            Err(error) => {
                eprintln!("opi: {error}");
                std::process::exit(error.exit_code());
            }
        };
        let exit_code = list_models(&config, cli.json);
        std::process::exit(exit_code);
    }

    if cli.refresh_models {
        let config = match resolve_headless_trust_config_blocking(&cli, None) {
            Ok((config, _)) => config,
            Err(error) => {
                eprintln!("opi: {error}");
                std::process::exit(error.exit_code());
            }
        };
        let exit_code = refresh_models(&config, cli.force);
        std::process::exit(exit_code);
    }

    // Handle session CLI commands first -- they don't need config or a provider.
    let (resumed_messages, resume_info) = match opi_coding_agent::session_cli::handle_session_cli(
        cli.list_sessions,
        cli.json,
        cli.resume.as_deref(),
        cli.fork.as_deref(),
        cli.delete_session.as_deref(),
    ) {
        Ok((true, Some(session))) => {
            // Build the agent buffer through the opi-agent context
            // API so resume/fork use the same deterministic reconstruction as
            // `CodingHarness::resume_session_id` (no product-only walker).
            let recovery = session.recovery.clone();
            let ctx = opi_agent::session_context::reconstruct_context(&session.entries, &recovery);
            let diagnostics = ctx.diagnostics.clone();
            let original_cwd = std::path::PathBuf::from(&session.header.cwd);
            let info = ResumeInfo {
                path: session.path,
                session_id: session.header.id,
                entries: session.entries,
                original_cwd,
                diagnostics,
                recorded_model: ctx.model,
                recorded_thinking: ctx.thinking_level,
            };
            (Some(ctx.messages), Some(info))
        }
        Ok((true, None)) => return,              // list/delete handled
        Ok((_, None | Some(_))) => (None, None), // no session command or unreachable
        Err(code) => std::process::exit(code),
    };

    let project_dir = resume_info
        .as_ref()
        .map(|info| info.original_cwd.clone())
        .or_else(|| std::env::current_dir().ok());
    let user_config_dir = opi_coding_agent::config::user_config_dir();

    let prompt_text = cli.prompt.join(" ");

    let tool_selection = resolve_tool_selection(ToolFlags {
        tools: cli.tools.clone(),
        no_tools: cli.no_tools,
        no_builtin_tools: cli.no_builtin_tools,
    });

    // RPC mode: bidirectional JSONL protocol over stdin/stdout.
    if cli.rpc {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("opi: runtime error: {e}");
                std::process::exit(1);
            }
        };
        let exit_code = rt.block_on(async {
            // Run two-stage headless trust preflight (project config
            // skipped unless explicitly trusted) before provider/runner construction.
            let (config, trust_decision) = resolve_headless_trust_config(
                &cli,
                project_dir.clone(),
                user_config_dir.clone(),
                pi_profile.as_deref(),
            )
            .await;
            run_rpc(
                &cli,
                &config,
                resumed_messages,
                resume_info,
                tool_selection,
                trust_decision,
            )
            .await
        });
        std::process::exit(exit_code);
    } else if cli.non_interactive || cli.json || !prompt_text.is_empty() {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("opi: runtime error: {e}");
                std::process::exit(1);
            }
        };

        let exit_code = rt.block_on(async {
            // Run two-stage headless trust preflight before
            // provider/runner construction.
            let (config, trust_decision) = resolve_headless_trust_config(
                &cli,
                project_dir.clone(),
                user_config_dir.clone(),
                pi_profile.as_deref(),
            )
            .await;
            // Keep the large one-shot future off the Windows main-thread stack,
            // including in unoptimized builds used by subprocess checks.
            Box::pin(run_non_interactive(
                &cli,
                &config,
                &prompt_text,
                resumed_messages,
                resume_info,
                tool_selection,
                trust_decision,
            ))
            .await
        });
        std::process::exit(exit_code);
    } else {
        // Interactive mode -- use TUI
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("opi: runtime error: {e}");
                std::process::exit(1);
            }
        };
        // Run two-stage trust-gated config plus the interactive TUI
        // prompt. `resolve_interactive_trust_config` runs `prepare_project_startup`
        // and renders the `TrustChoice` prompt for an undecided project with
        // trust-requiring resources BEFORE this returns, so `run_interactive`
        // (provider/package/harness build) provably follows the prompt.
        let (interactive_config, trust_decision) = rt.block_on(resolve_interactive_trust_config(
            &cli,
            project_dir.clone(),
            pi_profile.as_deref(),
        ));
        run_interactive_to_exit(
            rt,
            run_interactive(
                &cli,
                &interactive_config,
                trust_decision,
                resumed_messages,
                resume_info,
                tool_selection,
            ),
        );
    }
}

fn run_interactive_to_exit(
    runtime: tokio::runtime::Runtime,
    tui: impl std::future::Future<Output = ()>,
) -> ! {
    runtime.block_on(tui);
    // The TUI has settled the active session and restored the terminal.
    // Dropping the runtime here could wait on a replaced session's keychain write.
    std::process::exit(0);
}

#[derive(Debug, thiserror::Error)]
enum StartupTrustConfigError {
    #[error("config error: {0}")]
    Config(#[from] opi_coding_agent::config::ConfigError),
    #[error("trust error: {0}")]
    Trust(#[from] opi_coding_agent::project_trust::TrustError),
    #[error("runtime error: {0}")]
    Runtime(#[from] std::io::Error),
}

impl StartupTrustConfigError {
    fn exit_code(&self) -> i32 {
        match self {
            Self::Runtime(_) => 1,
            Self::Config(_) | Self::Trust(_) => 2,
        }
    }
}

fn resolve_headless_trust_config_blocking(
    cli: &Cli,
    pi_profile: Option<&std::path::Path>,
) -> Result<
    (
        opi_coding_agent::config::OpiConfig,
        opi_coding_agent::project_trust::TrustDecision,
    ),
    StartupTrustConfigError,
> {
    let project_dir = std::env::current_dir().ok();
    let user_config_dir = opi_coding_agent::config::user_config_dir();
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(resolve_headless_trust_config_core(
        ConfigSource {
            cli_model: cli.model.clone(),
            config_path: cli.config.clone(),
            env_model: std::env::var("OPI_MODEL").ok(),
            project_dir: project_dir.clone(),
            user_config_path: None,
        },
        project_dir,
        user_config_dir,
        opi_coding_agent::project_trust::ProjectTrustCli {
            trust: cli.trust,
            no_trust: cli.no_trust,
        },
        cli.execution_backend.as_deref(),
        cli.execution_strategy,
        pi_profile,
    ))
}

/// Headless two-stage trust-gated config resolution for non-interactive and RPC
/// startup.
///
/// Mirrors [`resolve_interactive_trust_config`] but resolves trust through the
/// public `prepare_project_startup` preflight with the `HeadlessPreTrustUi`,
/// maps an unresolved ask to `Untrusted` (headless modes never prompt), and
/// returns both the merged config and the decision. The decision feeds
/// `start_installed_package_runtime_with_trust` and the runner harness builder.
/// `global_default` is read from the **pre-trust** config so a project cannot
/// self-authorize via its own `[defaults] default_project_trust`. Exits with
/// code 2 on config/trust error, matching `resolve_interactive_trust_config`.
async fn resolve_headless_trust_config(
    cli: &Cli,
    project_dir: Option<std::path::PathBuf>,
    user_config_dir: std::path::PathBuf,
    pi_profile: Option<&std::path::Path>,
) -> (
    opi_coding_agent::config::OpiConfig,
    opi_coding_agent::project_trust::TrustDecision,
) {
    let result = resolve_headless_trust_config_core(
        ConfigSource {
            cli_model: cli.model.clone(),
            config_path: cli.config.clone(),
            env_model: std::env::var("OPI_MODEL").ok(),
            project_dir: project_dir.clone(),
            user_config_path: None,
        },
        project_dir,
        user_config_dir,
        opi_coding_agent::project_trust::ProjectTrustCli {
            trust: cli.trust,
            no_trust: cli.no_trust,
        },
        cli.execution_backend.as_deref(),
        cli.execution_strategy,
        pi_profile,
    )
    .await;
    match result {
        Ok(resolved) => resolved,
        Err(error) => {
            eprintln!("opi: {error}");
            std::process::exit(error.exit_code());
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_headless_trust_config_core(
    source: ConfigSource,
    project_dir: Option<std::path::PathBuf>,
    user_config_dir: std::path::PathBuf,
    trust_cli: opi_coding_agent::project_trust::ProjectTrustCli,
    execution_backend: Option<&str>,
    execution_strategy: Option<opi_coding_agent::config::ExecutionStrategy>,
    pi_profile: Option<&std::path::Path>,
) -> Result<
    (
        opi_coding_agent::config::OpiConfig,
        opi_coding_agent::project_trust::TrustDecision,
    ),
    StartupTrustConfigError,
> {
    use opi_coding_agent::config::stage_config;
    use opi_coding_agent::project_trust::{
        HeadlessPreTrustUi, ProjectTrustResolverRegistry, prepare_project_startup,
    };

    let staged = stage_config(source)?.with_pi_profile(pi_profile);
    let global_default = staged.global_default_project_trust().to_decision();
    let project_root = project_dir
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("."));
    // Standard CLI: empty resolver registry (no -e / native loader).
    let mut registry = ProjectTrustResolverRegistry::new();
    let plan = prepare_project_startup(
        trust_cli,
        &mut registry,
        &user_config_dir,
        project_root,
        global_default,
        &HeadlessPreTrustUi,
    )
    .await?;
    // Headless ask-to-untrusted: an unresolved ask denies project resources.
    let decision = plan.headless_decision();
    let config = resolve_headless_trust_config_finalization(
        staged,
        decision,
        execution_backend,
        execution_strategy,
    )?;
    Ok((config, decision))
}

fn resolve_headless_trust_config_finalization(
    staged: opi_coding_agent::config::StagedConfig,
    decision: opi_coding_agent::project_trust::TrustDecision,
    execution_backend: Option<&str>,
    execution_strategy: Option<opi_coding_agent::config::ExecutionStrategy>,
) -> Result<opi_coding_agent::config::OpiConfig, opi_coding_agent::config::ConfigError> {
    use opi_coding_agent::project_trust::TrustDecision;

    let mut config = staged.finalize_with_project(matches!(decision, TrustDecision::Trusted))?;
    // Apply --execution-backend / --execution-strategy. These touch
    // only strategy/backend and never grant trust or permission (the resolved
    // permissions map is byte-identical before and after).
    config.apply_execution_overrides(execution_backend, execution_strategy);
    opi_coding_agent::config::validate_execution_config(&config)?;
    Ok(config)
}

/// Interactive two-stage trust-gated config plus TUI prompt.
///
/// Stage 1 (`resolve_pre_trust_config`) resolves every layer except the project
/// `.opi/config.toml`. `prepare_project_startup` runs the full precedence chain
/// (CLI -> resolvers -> store -> global default -> ask); an undecided ask with
/// trust-requiring resources renders the TUI `TrustChoice` prompt via
/// `resolve_interactive_trust_decision` (persisting + mapping the choice), while
/// a pre-decided plan bypasses the prompt. The decision gates stage 2
/// (`merge_project_config`): a project not explicitly trusted has its config layer skipped
/// entirely (not loaded-then-filtered), closing the `providers.bedrock.profile`
/// vector. Because the prompt resolves BEFORE this returns, `run_interactive`
/// (provider/package/harness build) provably follows it. Returns the merged
/// config and the decision. Exits 2 on config/trust error. CLI execution
/// overrides are re-applied to the two-stage result.
async fn resolve_interactive_trust_config(
    cli: &Cli,
    project_dir: Option<std::path::PathBuf>,
    pi_profile: Option<&std::path::Path>,
) -> (
    opi_coding_agent::config::OpiConfig,
    opi_coding_agent::project_trust::TrustDecision,
) {
    use opi_coding_agent::config::{ConfigSource, stage_config};
    use opi_coding_agent::interactive::{TuiTrustPrompt, resolve_interactive_trust_decision};
    use opi_coding_agent::project_trust::{
        HeadlessPreTrustUi, ProjectTrustCli, ProjectTrustResolverRegistry, prepare_project_startup,
    };

    let source = ConfigSource {
        cli_model: cli.model.clone(),
        config_path: cli.config.clone(),
        env_model: std::env::var("OPI_MODEL").ok(),
        project_dir: project_dir.clone(),
        user_config_path: None,
    };
    let staged = match stage_config(source) {
        Ok(staged) => staged.with_pi_profile(pi_profile),
        Err(e) => {
            eprintln!("opi: config error: {e}");
            std::process::exit(2);
        }
    };
    let user_config_dir = opi_coding_agent::config::user_config_dir();
    let project_root = project_dir
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("."));
    // global_default comes from the global (pre-trust) config so a project
    // cannot self-authorize via its own [defaults] default_project_trust.
    let global_default = staged.global_default_project_trust().to_decision();
    let mut registry = ProjectTrustResolverRegistry::new();
    let plan = match prepare_project_startup(
        ProjectTrustCli {
            trust: cli.trust,
            no_trust: cli.no_trust,
        },
        &mut registry,
        &user_config_dir,
        project_root,
        global_default,
        &HeadlessPreTrustUi,
    )
    .await
    {
        Ok(plan) => plan,
        Err(e) => {
            eprintln!("opi: trust error: {e}");
            std::process::exit(2);
        }
    };
    let mut prompt = TuiTrustPrompt;
    let decision = match resolve_interactive_trust_decision(
        &plan,
        &user_config_dir,
        project_root,
        &mut prompt,
    )
    .await
    {
        Ok(decision) => decision,
        Err(e) => {
            eprintln!("opi: trust error: {e}");
            std::process::exit(2);
        }
    };
    let config = match resolve_interactive_trust_config_core(
        staged,
        decision,
        cli.execution_backend.as_deref(),
        cli.execution_strategy,
    ) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("opi: config error: {e}");
            std::process::exit(2);
        }
    };
    (config, decision)
}

/// The prompt-independent tail of [`resolve_interactive_trust_config`]
/// — `finalize_with_project` plus the CLI execution overrides. Extracted
/// so the interactive execution-override call site is testable without the
/// `TuiTrustPrompt` coupling (mirrors [`resolve_headless_trust_config_core`]):
/// it takes the already-resolved trust `decision` and the staged config, then
/// applies the same override precedence as the headless path. `--execution-backend`
/// / `--execution-strategy` touch only strategy/backend — never trust or
/// permission.
fn resolve_interactive_trust_config_core(
    staged: opi_coding_agent::config::StagedConfig,
    decision: opi_coding_agent::project_trust::TrustDecision,
    execution_backend: Option<&str>,
    execution_strategy: Option<opi_coding_agent::config::ExecutionStrategy>,
) -> Result<opi_coding_agent::config::OpiConfig, opi_coding_agent::config::ConfigError> {
    let mut config = staged.finalize_with_project(matches!(
        decision,
        opi_coding_agent::project_trust::TrustDecision::Trusted
    ))?;
    config.apply_execution_overrides(execution_backend, execution_strategy);
    opi_coding_agent::config::validate_execution_config(&config)?;
    Ok(config)
}

/// Run `--export-session` and return the exit code.
///
/// Network-free: resolves the session ref (id or path), reads the source
/// read-only, renders markdown or json with standard redaction plus
/// tool-output / thinking omission flags, and writes only `output`. The
/// source session is never opened for writing. Returns exit code 0 on
/// success, 1 on export error, 2 on argument error (missing `--output`).
fn run_export_session(
    session_ref: String,
    output: Option<std::path::PathBuf>,
    format: opi_coding_agent::cli::ExportFormat,
    full_tree: bool,
    exclude_tool_output: bool,
    exclude_thinking: bool,
    redact: opi_coding_agent::cli::ExportRedactMode,
) -> i32 {
    use opi_coding_agent::session_cli::{ExportOptions, ExportScope, export_session};

    let Some(output) = output else {
        eprintln!("opi: --export-session requires --output <file>");
        return 2;
    };

    let options = ExportOptions {
        session_ref,
        format,
        output,
        scope: if full_tree {
            ExportScope::FullTree
        } else {
            ExportScope::ActiveBranch
        },
        include_tool_output: !exclude_tool_output,
        include_thinking: !exclude_thinking,
        redact,
    };
    match export_session(&options) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("opi: {e}");
            1
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CommandOutcome {
    stdout: String,
    stderr: String,
    exit_code: i32,
}

struct CommandOutput {
    stdout: Option<Box<dyn std::io::Write + Send>>,
    stderr: Box<dyn FnMut(&str)>,
}

#[cfg(test)]
struct CapturedStdout(std::sync::Arc<std::sync::Mutex<String>>);

#[cfg(test)]
impl std::io::Write for CapturedStdout {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("stdout capture")
            .push_str(&String::from_utf8_lossy(bytes));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CommandOutput {
    fn stdio() -> Self {
        Self {
            stdout: None,
            stderr: Box::new(|text| eprintln!("{text}")),
        }
    }

    #[cfg(test)]
    fn discard() -> Self {
        Self {
            stdout: Some(Box::new(std::io::sink())),
            stderr: Box::new(|_| {}),
        }
    }

    #[cfg(test)]
    fn capturing() -> (
        Self,
        std::sync::Arc<std::sync::Mutex<String>>,
        std::sync::Arc<std::sync::Mutex<String>>,
    ) {
        let stdout = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let stdout_capture = std::sync::Arc::clone(&stdout);
        let stderr_capture = std::sync::Arc::clone(&stderr);
        (
            Self {
                stdout: Some(Box::new(CapturedStdout(stdout_capture))),
                stderr: Box::new(move |text| {
                    stderr_capture
                        .lock()
                        .expect("stderr capture")
                        .push_str(text)
                }),
            },
            stdout,
            stderr,
        )
    }

    fn write_stdout(&mut self, text: &str) {
        use std::io::Write;
        match &mut self.stdout {
            Some(writer) => writer.write_all(text.as_bytes()),
            None => std::io::stdout().write_all(text.as_bytes()),
        }
        .expect("stdout write");
    }

    fn take_stdout(&mut self) -> opi_coding_agent::runner::JsonOutputWriter {
        self.stdout
            .replace(Box::new(std::io::sink()))
            .map(Into::into)
            .unwrap_or_else(opi_coding_agent::runner::JsonOutputWriter::stdout)
    }

    fn write_stderr(&mut self, text: &str) {
        (self.stderr)(text);
    }
}

fn write_command_outcome(
    outcome: &CommandOutcome,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
) -> std::io::Result<i32> {
    stdout.write_all(outcome.stdout.as_bytes())?;
    stderr.write_all(outcome.stderr.as_bytes())?;
    Ok(outcome.exit_code)
}

fn emit_command_outcome(outcome: &CommandOutcome) -> i32 {
    let result = {
        let stdout = std::io::stdout();
        let stderr = std::io::stderr();
        write_command_outcome(outcome, &mut stdout.lock(), &mut stderr.lock())
    };
    match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("opi: output error: {error}");
            1
        }
    }
}

/// Run the top-level `opi doctor` command and return the exit code.
///
/// Network-free: config is resolved best-effort so a broken config surfaces as
/// a config-scope error diagnostic (exit 2) rather than an internal failure
/// (exit 1). An unparseable `--scope` list is an internal failure (exit 1).
fn run_doctor_cli(
    scope: Option<&str>,
    json: bool,
    config: opi_coding_agent::config::OpiConfig,
    config_error: Option<opi_coding_agent::config::ConfigError>,
) -> i32 {
    use opi_coding_agent::doctor::{DoctorContext, DoctorScope};

    let scopes = match scope {
        Some(raw) => match DoctorScope::parse_list(raw) {
            Ok(scopes) => scopes,
            Err(message) => {
                eprintln!("opi doctor: {message}");
                return 1;
            }
        },
        None => Vec::new(),
    };

    let workspace_root = std::env::current_dir().unwrap_or_default();
    let user_config_dir = opi_coding_agent::config::user_config_dir();
    let sessions_dir = opi_coding_agent::session_cli::session_dir();
    let term = std::env::var("TERM").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term_features = std::env::var("TERM_FEATURES").ok();
    let no_color = std::env::var_os("NO_COLOR").is_some();
    let colorterm = std::env::var("COLORTERM").ok();
    let env_probe = |name: &str| std::env::var(name).ok();

    let empty_store_probe = std::collections::HashMap::new();

    let ctx = DoctorContext {
        config: &config,
        config_error: config_error.as_ref(),
        workspace_root: &workspace_root,
        user_config_dir: &user_config_dir,
        sessions_dir: &sessions_dir,
        term: term.as_deref(),
        term_program: term_program.as_deref(),
        term_features: term_features.as_deref(),
        no_color,
        colorterm: colorterm.as_deref(),
        env_var: &env_probe,
        store_probe: &empty_store_probe,
    };

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("opi doctor: runtime error: {error}");
            return 1;
        }
    };
    let outcome = rt.block_on(run_doctor_command_core(
        &scopes,
        &ctx,
        json,
        user_config_dir.clone(),
        opi_coding_agent::credential_store::native_keyring_backend_factory(),
    ));
    emit_command_outcome(&outcome)
}

async fn run_doctor_command_core(
    scopes: &[opi_coding_agent::doctor::DoctorScope],
    ctx: &opi_coding_agent::doctor::DoctorContext<'_>,
    json_output: bool,
    user_config_dir: std::path::PathBuf,
    backend_factory: opi_coding_agent::credential_store::KeyringBackendFactory,
) -> CommandOutcome {
    let report =
        opi_coding_agent::doctor::run_doctor_command(scopes, ctx, user_config_dir, backend_factory)
            .await;
    let stdout = if json_output {
        format!("{}\n", opi_coding_agent::doctor::format_json(&report))
    } else {
        opi_coding_agent::doctor::format_text(&report)
    };
    CommandOutcome {
        stdout,
        stderr: String::new(),
        exit_code: report.exit_code(),
    }
}

async fn with_provider_bundle<T, F, Fut>(
    bundle: opi_coding_agent::provider_factory::ProviderBundle,
    callback: F,
) -> T
where
    F: FnOnce(
        Box<dyn opi_ai::provider::Provider>,
        std::sync::Arc<dyn opi_ai::AuthResolver>,
        std::sync::Arc<opi_coding_agent::credential_store::KeychainCredentialStore>,
        Vec<opi_agent::Diagnostic>,
        Vec<opi_coding_agent::provider_factory::ProviderAuthPair>,
    ) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let opi_coding_agent::provider_factory::ProviderBundle {
        provider,
        store,
        resolver,
        registry,
        auth_resolver,
        extra_routes,
        diagnostics,
    } = bundle;
    let result = callback(
        provider,
        auth_resolver,
        store.clone(),
        diagnostics,
        extra_routes,
    )
    .await;
    drop((store, resolver, registry));
    result
}

fn merge_provider_diagnostics(
    startup: &mut opi_coding_agent::runtime_packages::RuntimePackageStartup,
    diagnostics: Vec<opi_agent::Diagnostic>,
) {
    startup.diagnostics.extend(diagnostics);
}

struct InterruptListener(tokio::task::JoinHandle<()>);

impl Drop for InterruptListener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn complete_non_interactive_after_interrupt<Operation, Interrupt>(
    operation: Operation,
    interrupt: Interrupt,
    cancellation: tokio_util::sync::CancellationToken,
) -> opi_coding_agent::runner::NonInteractiveResult
where
    Operation: std::future::Future<Output = opi_coding_agent::runner::NonInteractiveResult>,
    Interrupt: std::future::Future<Output = ()> + Send + 'static,
{
    // JSON event subscribers synchronously wait for the output writer. Listen
    // independently on the CLI's multi-thread runtime so a slow consumer cannot
    // prevent cancellation, then await the Agent's ordinary cleanup lifecycle.
    let _listener = InterruptListener(tokio::spawn(async move {
        interrupt.await;
        cancellation.cancel();
    }));
    operation.await
}

async fn wait_for_process_interrupt() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn run_non_interactive(
    cli: &Cli,
    config: &opi_coding_agent::config::OpiConfig,
    prompt_text: &str,
    resumed_messages: Option<Vec<opi_agent::message::AgentMessage>>,
    resume_info: Option<ResumeInfo>,
    tool_selection: ToolSelection,
    trust_decision: opi_coding_agent::project_trust::TrustDecision,
) -> i32 {
    let workspace_root = resume_info
        .as_ref()
        .map(|info| info.original_cwd.clone())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    run_non_interactive_core(
        cli,
        config,
        prompt_text,
        resumed_messages,
        resume_info,
        tool_selection,
        trust_decision,
        workspace_root,
        opi_coding_agent::config::user_config_dir(),
        opi_coding_agent::credential_store::native_keyring_backend_factory(),
        None,
        CommandOutput::stdio(),
        |_| {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_non_interactive_core<Observe>(
    cli: &Cli,
    config: &opi_coding_agent::config::OpiConfig,
    prompt_text: &str,
    resumed_messages: Option<Vec<opi_agent::message::AgentMessage>>,
    resume_info: Option<ResumeInfo>,
    tool_selection: ToolSelection,
    trust_decision: opi_coding_agent::project_trust::TrustDecision,
    workspace_root: std::path::PathBuf,
    user_config_dir: std::path::PathBuf,
    backend_factory: opi_coding_agent::credential_store::KeyringBackendFactory,
    provider_override: Option<Box<dyn opi_ai::provider::Provider>>,
    mut output: CommandOutput,
    observe_result: Observe,
) -> i32
where
    Observe: FnOnce(&opi_coding_agent::runner::NonInteractiveResult),
{
    use opi_coding_agent::runner::{ExitCode, NonInteractiveRunner};

    if prompt_text.is_empty() {
        output.write_stderr("opi: no prompt provided");
        return ExitCode::ConfigError as i32;
    }

    let mut config = config.clone();
    let (mut bundle, _) = match opi_coding_agent::provider_factory::build_product_session(
        &mut config,
        user_config_dir.clone(),
        backend_factory,
        cli_catalog_startup(cli, CatalogStartup::OnDemand),
    )
    .await
    {
        Ok(p) => p,
        Err(opi_coding_agent::provider_factory::ProviderBuildError::Auth(msg)) => {
            output.write_stderr(&format!("opi: {msg}"));
            return ExitCode::AuthFailure as i32;
        }
        Err(opi_coding_agent::provider_factory::ProviderBuildError::Config(msg)) => {
            output.write_stderr(&format!("opi: {msg}"));
            return ExitCode::ConfigError as i32;
        }
        Err(opi_coding_agent::provider_factory::ProviderBuildError::Provider(e)) => {
            output.write_stderr(&format!("opi: {e}"));
            return ExitCode::ConfigError as i32;
        }
    };
    // TEST SEAM: when a provider override is injected (tests only), align the
    // model with the override's first advertised model so Models's
    // prepare_call resolves the override route. Production passes no override.
    let effective_model = provider_override
        .as_ref()
        .and_then(|p| p.models().first().map(|m| format!("{}:{}", p.id(), m.id)))
        .unwrap_or_else(|| config.defaults.model.clone());
    if let Some(provider) = provider_override {
        bundle.provider = provider;
    }

    let allow_mutating = cli.allow_mutating || config.defaults.allow_mutating_tools;

    let user_system_prompt =
        cli.system
            .as_ref()
            .and_then(|path| match std::fs::read_to_string(path) {
                Ok(content) => Some(content),
                Err(e) => {
                    output.write_stderr(&format!(
                        "opi: warning: failed to read system prompt file {}: {e}",
                        path.display()
                    ));
                    None
                }
            });

    let runtime_startup =
        opi_coding_agent::runtime_packages::start_installed_package_runtime_with_trust(
            &workspace_root,
            &user_config_dir,
            trust_decision,
        )
        .await;

    with_provider_bundle(
        bundle,
        move |provider, auth_resolver, store, provider_diagnostics, extra_routes| async move {
            let mut runtime_startup = runtime_startup;
            merge_provider_diagnostics(&mut runtime_startup, provider_diagnostics);
            if let Err(message) = validate_startup_model(
                &effective_model,
                &*provider,
                &extra_routes,
                &runtime_startup.extension_registry.collect_model_overrides(),
            ) {
                output.write_stderr(&format!("opi: {message}"));
                return ExitCode::ConfigError as i32;
            }
            let mut runner = match NonInteractiveRunner::new_with_resume_runtime_packages_and_auth(
                provider,
                effective_model.clone(),
                config.clone(),
                workspace_root,
                allow_mutating,
                user_system_prompt,
                resumed_messages.unwrap_or_default(),
                resume_info,
                tool_selection,
                runtime_startup,
                cli.trace.clone(),
                auth_resolver,
                Some(store),
                extra_routes,
            ) {
                Ok(runner) => runner,
                Err(e) => {
                    output.write_stderr(&format!("opi: {e}"));
                    return ExitCode::ConfigError as i32;
                }
            }
            .with_compact_ndjson(cli.json_compact);

            let content = if cli.image.is_empty() {
                None
            } else {
                // Load images and combine with text prompt.
                let mut content: Vec<opi_ai::message::InputContent> = Vec::new();
                content.push(opi_ai::message::InputContent::Text {
                    text: prompt_text.to_owned(),
                });
                for image_path in &cli.image {
                    match opi_coding_agent::image::load_image_with_limit(
                        image_path,
                        config.defaults.max_image_bytes,
                    ) {
                        Ok(img) => content.push(img),
                        Err(e) => {
                            output.write_stderr(&format!("opi: {e}"));
                            return ExitCode::ConfigError as i32;
                        }
                    }
                }
                Some(content)
            };
            let cancellation = runner.cancel_token();
            let operation = async {
                match (cli.json, content) {
                    (true, None) => runner.run_json_to(prompt_text, output.take_stdout()).await,
                    (false, None) => runner.run(prompt_text).await,
                    (true, Some(content)) => {
                        runner
                            .run_json_with_content_to(content, output.take_stdout())
                            .await
                    }
                    (false, Some(content)) => runner.run_with_content(content).await,
                }
            };
            let result = complete_non_interactive_after_interrupt(
                operation,
                wait_for_process_interrupt(),
                cancellation,
            )
            .await;

            observe_result(&result);
            if !result.stdout.is_empty() {
                output.write_stdout(&result.stdout);
            }
            if !result.stderr.is_empty() {
                output.write_stderr(&result.stderr);
            }

            if let Err(error) = runner.close_session().await {
                output.write_stderr(&format!("opi: session resource cleanup failed: {error}"));
                if result.exit_code == ExitCode::Success as i32 {
                    return ExitCode::RuntimeFailure as i32;
                }
            }
            result.exit_code
        },
    )
    .await
}

enum RpcTransport {
    Stdio(Option<PublicCatalogEndpoint>),
    #[cfg(test)]
    Channels {
        command_rx: tokio::sync::mpsc::UnboundedReceiver<opi_coding_agent::rpc::RpcCommand>,
        output_tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
}

fn cli_catalog_startup(cli: &Cli, online: CatalogStartup) -> CatalogStartup {
    if cli.offline {
        CatalogStartup::Offline
    } else {
        online
    }
}

async fn run_rpc(
    cli: &Cli,
    config: &opi_coding_agent::config::OpiConfig,
    resumed_messages: Option<Vec<opi_agent::message::AgentMessage>>,
    resume_info: Option<ResumeInfo>,
    tool_selection: ToolSelection,
    trust_decision: opi_coding_agent::project_trust::TrustDecision,
) -> i32 {
    let workspace_root = resume_info
        .as_ref()
        .map(|info| info.original_cwd.clone())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    run_rpc_core(
        cli,
        config,
        resumed_messages,
        resume_info,
        tool_selection,
        trust_decision,
        workspace_root,
        opi_coding_agent::config::user_config_dir(),
        opi_coding_agent::credential_store::native_keyring_backend_factory(),
        None,
        CommandOutput::stdio(),
        RpcTransport::Stdio(Some(PublicCatalogEndpoint::Production)),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_rpc_core(
    cli: &Cli,
    config: &opi_coding_agent::config::OpiConfig,
    resumed_messages: Option<Vec<opi_agent::message::AgentMessage>>,
    resume_info: Option<ResumeInfo>,
    tool_selection: ToolSelection,
    trust_decision: opi_coding_agent::project_trust::TrustDecision,
    workspace_root: std::path::PathBuf,
    user_config_dir: std::path::PathBuf,
    backend_factory: opi_coding_agent::credential_store::KeyringBackendFactory,
    provider_override: Option<Box<dyn opi_ai::provider::Provider>>,
    mut output: CommandOutput,
    transport: RpcTransport,
) -> i32 {
    use opi_coding_agent::rpc::RpcRunner;
    use opi_coding_agent::runner::ExitCode;

    let mut config = config.clone();
    let (mut bundle, startup_public_catalog) =
        match opi_coding_agent::provider_factory::build_product_session(
            &mut config,
            user_config_dir.clone(),
            backend_factory,
            cli_catalog_startup(cli, CatalogStartup::Session),
        )
        .await
        {
            Ok(p) => p,
            Err(opi_coding_agent::provider_factory::ProviderBuildError::Auth(msg)) => {
                output.write_stderr(&format!("opi: {msg}"));
                return ExitCode::AuthFailure as i32;
            }
            Err(opi_coding_agent::provider_factory::ProviderBuildError::Config(msg)) => {
                output.write_stderr(&format!("opi: {msg}"));
                return ExitCode::ConfigError as i32;
            }
            Err(opi_coding_agent::provider_factory::ProviderBuildError::Provider(e)) => {
                output.write_stderr(&format!("opi: {e}"));
                return ExitCode::ConfigError as i32;
            }
        };
    // TEST SEAM: when a provider override is injected (tests only), align the
    // model with the override's first advertised model so Models's
    // prepare_call resolves the override route. Production passes no override.
    let effective_model = provider_override
        .as_ref()
        .and_then(|p| p.models().first().map(|m| format!("{}:{}", p.id(), m.id)))
        .unwrap_or_else(|| config.defaults.model.clone());
    if let Some(provider) = provider_override {
        bundle.provider = provider;
    }

    let allow_mutating = cli.allow_mutating || config.defaults.allow_mutating_tools;

    let user_system_prompt =
        cli.system
            .as_ref()
            .and_then(|path| match std::fs::read_to_string(path) {
                Ok(content) => Some(content),
                Err(e) => {
                    output.write_stderr(&format!(
                        "opi: warning: failed to read system prompt file {}: {e}",
                        path.display()
                    ));
                    None
                }
            });

    let runtime_startup =
        opi_coding_agent::runtime_packages::start_installed_package_runtime_with_trust(
            &workspace_root,
            &user_config_dir,
            trust_decision,
        )
        .await;

    with_provider_bundle(
        bundle,
        move |provider, auth_resolver, store, provider_diagnostics, extra_routes| async move {
            let mut runtime_startup = runtime_startup;
            merge_provider_diagnostics(&mut runtime_startup, provider_diagnostics);
            if let Err(message) = validate_startup_model(
                &effective_model,
                &*provider,
                &extra_routes,
                &runtime_startup.extension_registry.collect_model_overrides(),
            ) {
                output.write_stderr(&format!("opi: {message}"));
                return ExitCode::ConfigError as i32;
            }
            let mut runner = match RpcRunner::new_with_runtime_packages_and_auth(
                provider,
                effective_model.clone(),
                config.clone(),
                workspace_root,
                allow_mutating,
                tool_selection,
                user_system_prompt,
                resumed_messages.unwrap_or_default(),
                runtime_startup,
                resume_info,
                cli.trace.clone(),
                auth_resolver,
                Some(store),
                extra_routes,
            ) {
                Ok(runner) => runner,
                Err(e) => {
                    output.write_stderr(&format!("opi: {e}"));
                    return ExitCode::ConfigError as i32;
                }
            };

            match transport {
                RpcTransport::Stdio(endpoint) => {
                    runner.set_startup_public_catalog(startup_public_catalog.zip(endpoint));
                    runner.run().await
                }
                #[cfg(test)]
                RpcTransport::Channels {
                    command_rx,
                    output_tx,
                } => runner.run_with_channels(command_rx, output_tx).await,
            }
        },
    )
    .await
}

async fn run_interactive(
    cli: &Cli,
    config: &opi_coding_agent::config::OpiConfig,
    trust_decision: opi_coding_agent::project_trust::TrustDecision,
    resumed_messages: Option<Vec<opi_agent::message::AgentMessage>>,
    resume_info: Option<ResumeInfo>,
    tool_selection: ToolSelection,
) {
    use opi_coding_agent::interactive;

    let workspace_root = resume_info
        .as_ref()
        .map(|info| info.original_cwd.clone())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    run_interactive_core(
        cli,
        config,
        trust_decision,
        resumed_messages,
        resume_info,
        tool_selection,
        workspace_root,
        opi_coding_agent::config::user_config_dir(),
        opi_coding_agent::credential_store::native_keyring_backend_factory(),
        Some(PublicCatalogEndpoint::Production),
        |harness, model_display, theme_name, keybindings| async move {
            interactive::run_interactive_tui(harness, model_display, &theme_name, keybindings).await
        },
    )
    .await;
}

/// Credential-aware interactive startup core shared verbatim by production
/// and the launch-boundary ordering test.
#[allow(clippy::too_many_arguments)]
async fn run_interactive_core<Launch, LaunchFuture>(
    cli: &Cli,
    config: &opi_coding_agent::config::OpiConfig,
    trust_decision: opi_coding_agent::project_trust::TrustDecision,
    resumed_messages: Option<Vec<opi_agent::message::AgentMessage>>,
    resume_info: Option<ResumeInfo>,
    tool_selection: ToolSelection,
    workspace_root: std::path::PathBuf,
    user_config_dir: std::path::PathBuf,
    backend_factory: opi_coding_agent::credential_store::KeyringBackendFactory,
    public_catalog_endpoint: Option<PublicCatalogEndpoint>,
    launch_tui: Launch,
) where
    Launch: FnOnce(
        opi_coding_agent::harness::CodingHarness,
        String,
        String,
        opi_tui::Keybindings,
    ) -> LaunchFuture,
    LaunchFuture: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    use opi_coding_agent::harness::{CodingHarness, InteractiveCodingHooks};

    let mut config = config.clone();
    let (mut bundle, startup_public_catalog) =
        match opi_coding_agent::provider_factory::build_product_session(
            &mut config,
            user_config_dir.clone(),
            backend_factory,
            cli_catalog_startup(cli, CatalogStartup::Session),
        )
        .await
        {
            Ok(b) => b,
            Err(opi_coding_agent::provider_factory::ProviderBuildError::Auth(msg)) => {
                eprintln!("opi: {msg}");
                std::process::exit(3);
            }
            Err(opi_coding_agent::provider_factory::ProviderBuildError::Config(msg)) => {
                eprintln!("opi: {msg}");
                std::process::exit(2);
            }
            Err(opi_coding_agent::provider_factory::ProviderBuildError::Provider(e)) => {
                eprintln!("opi: {e}");
                std::process::exit(2);
            }
        };
    let provider_diagnostics = std::mem::take(&mut bundle.diagnostics);

    let user_system_prompt = cli
        .system
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok());

    let hooks = Box::new(InteractiveCodingHooks::new(true));
    let initial_messages = resumed_messages.unwrap_or_default();
    // trust_decision was resolved (with the TUI prompt when
    // needed) BEFORE run_interactive_core was entered, so provider/package/
    // harness construction below provably follows trust resolution.
    let mut runtime_startup =
        opi_coding_agent::runtime_packages::start_installed_package_runtime_with_trust(
            &workspace_root,
            &user_config_dir,
            trust_decision,
        )
        .await;
    merge_provider_diagnostics(&mut runtime_startup, provider_diagnostics);

    // A mistyped startup model must exit with a typed diagnostic, not panic
    // inside harness construction (`build()` resolves the startup route with
    // an expect). Validated against the same dispatchable set the harness
    // will assemble: active provider, extra routes, extension overrides.
    if let Err(message) = validate_startup_model(
        &config.defaults.model,
        &*bundle.provider,
        &bundle.extra_routes,
        &runtime_startup.extension_registry.collect_model_overrides(),
    ) {
        eprintln!("opi: {message}");
        std::process::exit(2);
    }

    let provider = bundle.provider;
    let tool_config =
        ToolRuntimeConfig::resolve(RunMode::Interactive, true, tool_selection.clone())
            .expect("interactive tool config should be valid");
    let mut builder = CodingHarness::builder(
        provider,
        config.defaults.model.clone(),
        config.clone(),
        workspace_root,
        trust_decision,
    )
    .hooks(hooks)
    .initial_messages(initial_messages)
    .tool_selection(tool_selection)
    .tool_config(tool_config)
    .runtime_input_source(opi_coding_agent::evidence::CLI_ASSEMBLY.clone())
    .extension_registry(runtime_startup.extension_registry)
    .installed_packages(runtime_startup.installed_packages)
    .startup_diagnostics(runtime_startup.diagnostics)
    .trust_decision(trust_decision)
    // Production supplies the real per-call auth resolver (built
    // alongside the active provider in the ProviderBundle) plus the eagerly
    // built extra dispatch routes. The harness registers them all on the one
    // dispatch collection so prepare_call resolves auth once per turn and a
    // cross-provider /model switch resolves without reconstructing the Agent.
    // bundle.resolver (CredentialResolver) stays owned by the bundle for /login
    // and CredentialNeeded retry paths.
    .auth_resolver(bundle.auth_resolver.clone())
    .credential_store(bundle.store)
    .extra_routes(bundle.extra_routes);
    if let Some(prompt) = user_system_prompt {
        builder = builder.user_system_prompt(prompt);
    }
    if let Some(resume_info) = resume_info {
        builder = builder.resume(resume_info);
    }
    if cli.fork.is_some() {
        builder = builder.fork_on_start();
    }
    if let Some(path) = cli.trace.clone() {
        builder = builder.evidence(opi_coding_agent::evidence::EvidenceBuilderConfig {
            recorder: std::sync::Arc::new(opi_coding_agent::evidence::FileEvidenceSink::new(path)),
            source: opi_coding_agent::evidence::CLI_ASSEMBLY.clone(),
        });
    }
    let harness = builder.build();

    let mut harness = harness;

    // Load --image files for the first interactive prompt.
    if !cli.image.is_empty() {
        let mut images = Vec::new();
        for image_path in &cli.image {
            match opi_coding_agent::image::load_image_with_limit(
                image_path,
                config.defaults.max_image_bytes,
            ) {
                Ok(img) => images.push(img),
                Err(e) => {
                    eprintln!("opi: {e}");
                    std::process::exit(2);
                }
            }
        }
        harness.queue_images(images);
    }

    let model_display = config.defaults.model.clone();
    let theme_name = config.defaults.theme.clone();
    let keybindings = parse_keybindings(&config.keybindings);
    // The store was attached at collection construction; the interactive
    // commands also use this registry for login and CredentialNeeded retry.
    harness.oauth_registry = Some(bundle.registry);
    harness.set_startup_public_catalog(startup_public_catalog.zip(public_catalog_endpoint));

    if let Err(e) = launch_tui(harness, model_display, theme_name, keybindings).await {
        eprintln!("opi: TUI error: {e}");
        std::process::exit(1);
    }
}

/// Model ids one dispatchable provider serves once extension model overrides
/// are applied: the provider's advertised catalog plus overrides targeting it
/// (an override replaces a same-id model or adds a new one), mirroring how
/// harness assembly materializes overrides onto the dispatch collection.
fn effective_startup_models(
    provider: &dyn opi_ai::provider::Provider,
    extension_overrides: &[(String, opi_ai::ModelInfo)],
) -> Vec<String> {
    let mut models: Vec<String> = provider
        .models()
        .iter()
        .map(|model| model.id.clone())
        .collect();
    for (provider_id, model) in extension_overrides {
        if provider_id == provider.id() && !models.contains(&model.id) {
            models.push(model.id.clone());
        }
    }
    models
}

/// Validate the configured startup model against the dispatchable routes
/// assembled at startup (active provider plus extra dispatch routes), so a
/// mistyped `--model` or config default exits with a typed diagnostic here
/// instead of panicking inside harness construction. A canonical
/// `provider:model` spec must name a dispatchable provider and one of its
/// effective models; a bare model must match exactly one dispatchable
/// provider.
fn validate_startup_model(
    model: &str,
    active_provider: &dyn opi_ai::provider::Provider,
    extra_routes: &[opi_coding_agent::provider_factory::ProviderAuthPair],
    extension_overrides: &[(String, opi_ai::ModelInfo)],
) -> Result<(), String> {
    let mut dispatchable: Vec<(&str, Vec<String>)> = vec![(
        active_provider.id(),
        effective_startup_models(active_provider, extension_overrides),
    )];
    for (provider, _) in extra_routes {
        dispatchable.push((
            provider.id(),
            effective_startup_models(&**provider, extension_overrides),
        ));
    }
    let provider_ids: Vec<&str> = dispatchable.iter().map(|(id, _)| *id).collect();

    if model.contains(':') {
        let (provider_id, model_id) =
            match opi_coding_agent::provider_factory::parse_model_spec(model) {
                Ok(parts) => parts,
                Err(error) => return Err(format!("invalid startup model: {error}")),
            };
        let Some((_, models)) = dispatchable.iter().find(|(id, _)| *id == provider_id) else {
            return Err(format!(
                "unknown provider '{provider_id}' in startup model '{model}'; dispatchable providers: {}",
                provider_ids.join(", ")
            ));
        };
        if !models.iter().any(|candidate| candidate == model_id) {
            return Err(format!(
                "unknown model '{model_id}' for provider '{provider_id}' in startup model '{model}'"
            ));
        }
        return Ok(());
    }

    let model_id = model.trim();
    let matches: Vec<&str> = dispatchable
        .iter()
        .filter(|(_, models)| models.iter().any(|candidate| candidate == model_id))
        .map(|(id, _)| *id)
        .collect();
    match matches.as_slice() {
        [_] => Ok(()),
        [] => Err(format!(
            "startup model '{model}' matches no model of a dispatchable provider; dispatchable providers: {}",
            provider_ids.join(", ")
        )),
        many => Err(format!(
            "startup model '{model}' is ambiguous across dispatchable providers: {}",
            many.join(", ")
        )),
    }
}

fn parse_keybindings(config: &opi_coding_agent::config::KeybindingsConfig) -> opi_tui::Keybindings {
    use std::collections::HashMap;

    let map = HashMap::from([
        ("submit".to_string(), config.submit.clone()),
        ("abort".to_string(), config.abort.clone()),
        ("new_line".to_string(), config.new_line.clone()),
    ]);
    match opi_tui::Keybindings::from_config_map(&map) {
        Ok(kb) => kb,
        Err(e) => {
            eprintln!("opi: warning: invalid keybindings config ({e}), using defaults");
            opi_tui::Keybindings::default()
        }
    }
}

fn refresh_models(config: &opi_coding_agent::config::OpiConfig, force: bool) -> i32 {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("opi: runtime error: {error}");
            return 1;
        }
    };
    rt.block_on(async {
        let token = tokio_util::sync::CancellationToken::new();
        let interrupt_token = token.clone();
        let _listener = InterruptListener(tokio::spawn(async move {
            wait_for_process_interrupt().await;
            interrupt_token.cancel();
        }));
        match opi_coding_agent::provider_factory::refresh_model_catalogs(
            config,
            &opi_coding_agent::config::user_config_dir(),
            opi_coding_agent::credential_store::native_keyring_backend_factory(),
            force,
            &token,
        )
        .await
        {
            Ok(()) => {
                println!("Model catalogs checked");
                0
            }
            Err(message) => {
                eprintln!("opi: {message}");
                if token.is_cancelled() { 130 } else { 1 }
            }
        }
    })
}

/// List available models from all configured providers.
/// Returns exit code: 0 on success, 1 if no models found, 2 on config error.
fn list_models(config: &opi_coding_agent::config::OpiConfig, json_output: bool) -> i32 {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("opi: runtime error: {error}");
            return 1;
        }
    };
    let outcome = rt.block_on(run_list_models_command_core(
        config,
        json_output,
        opi_coding_agent::config::user_config_dir(),
        opi_coding_agent::credential_store::native_keyring_backend_factory(),
    ));
    emit_command_outcome(&outcome)
}

async fn run_list_models_command_core(
    config: &opi_coding_agent::config::OpiConfig,
    json_output: bool,
    user_config_dir: std::path::PathBuf,
    backend_factory: opi_coding_agent::credential_store::KeyringBackendFactory,
) -> CommandOutcome {
    let (collection, diagnostics) =
        match opi_coding_agent::provider_factory::build_listing_with_radius(
            config,
            user_config_dir,
            backend_factory,
        )
        .await
        {
            Ok(result) => result,
            Err(opi_coding_agent::provider_factory::ListModelsError::MissingCredentials) => {
                return CommandOutcome {
                    stdout: String::new(),
                    stderr: "opi: no models available (configure API keys to list models)\n"
                        .to_owned(),
                    exit_code: 1,
                };
            }
            Err(opi_coding_agent::provider_factory::ListModelsError::Config(msg)) => {
                return CommandOutcome {
                    stdout: String::new(),
                    stderr: format!("opi: config error: {msg}\n"),
                    exit_code: 2,
                };
            }
        };
    let mut stderr = String::new();
    for diagnostic in diagnostics {
        stderr.push_str(&format!("opi: warning: {}\n", diagnostic.message));
    }
    let entries =
        match opi_coding_agent::provider_factory::available_model_entries(&collection).await {
            Ok(entries) => entries,
            Err(message) => {
                return CommandOutcome {
                    stdout: String::new(),
                    stderr: format!("opi: auth check failed: {message}\n"),
                    exit_code: 1,
                };
            }
        };

    if entries.is_empty() {
        stderr.push_str("opi: no models available (configure API keys to list models)\n");
        return CommandOutcome {
            stdout: String::new(),
            stderr,
            exit_code: 1,
        };
    }

    let mut stdout = String::new();
    if json_output {
        for entry in &entries {
            let json = serde_json::json!({
                "model": entry.model_id,
                "provider": entry.provider_id,
                "display_name": entry.display_name,
            });
            stdout.push_str(&format!("{json}\n"));
        }
    } else {
        // Compute column widths
        let max_id = entries.iter().map(|e| e.model_id.len()).max().unwrap_or(10);
        let max_name = entries
            .iter()
            .map(|e| e.display_name.len())
            .max()
            .unwrap_or(12);
        let max_prov = entries
            .iter()
            .map(|e| e.provider_id.len())
            .max()
            .unwrap_or(8);

        // Header
        stdout.push_str(&format!(
            "{:<width_prov$}  {:<width_id$}  DISPLAY NAME\n",
            "PROVIDER",
            "MODEL ID",
            width_prov = max_prov,
            width_id = max_id,
        ));
        stdout.push_str(&format!(
            "{}  {}  {}\n",
            "-".repeat(max_prov),
            "-".repeat(max_id),
            "-".repeat(max_name),
        ));

        for entry in &entries {
            stdout.push_str(&format!(
                "{:<width_prov$}  {:<width_id$}  {}\n",
                entry.provider_id,
                entry.model_id,
                entry.display_name,
                width_prov = max_prov,
                width_id = max_id,
            ));
        }
    }

    CommandOutcome {
        stdout,
        stderr,
        exit_code: 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use clap::Parser;

    use super::{
        CommandOutcome, CommandOutput, RpcTransport, resolve_headless_trust_config_core,
        resolve_headless_trust_config_finalization, resolve_interactive_trust_config_core,
        run_doctor_command_core, run_interactive_core, run_list_models_command_core,
        run_non_interactive_core, run_rpc_core, with_provider_bundle, write_command_outcome,
    };
    use opi_coding_agent::cli::Cli;
    use opi_coding_agent::config::{CredentialBackendSource, OpiConfig, ProviderProxyConfig};
    use opi_coding_agent::credential_store::{
        BackendError, FakeKeyringBackend, KEYCHAIN_PRESENCE_SERVICE, KEYCHAIN_SERVICE,
        KeyringBackend, KeyringBackendFactory,
    };
    use opi_coding_agent::doctor::{DoctorContext, DoctorScope};

    const FIX_F_SECRET_CANARY: &str = "sk-fix-f-command-core-DO-NOT-LEAK";
    const FIX_G_API_KEY_ENV: &str = "OPI_TEST_PHASE14_BACKEND_FALLBACK_KEY";
    const FIX_G_SECRET_CANARY: &str = "sk-fix-g-backend-fallback-DO-NOT-LEAK";
    const FIX_I_STORED_CANARY: &str = "fix-i-stored-wrong-type-DO-NOT-LEAK";
    const FIX_I_FALLBACK_CANARY: &str = "fix-i-env-fallback-DO-NOT-LEAK";
    const FIX_I_FALLBACK_ENV: &str = "OPI_TEST_FIX_I_FALLBACK_KEY";
    const FIX_I_REDACTED_MALFORMED_DIAGNOSTIC: &str = "invalid provider configuration: [REDACTED]";

    #[test]
    fn cached_catalog_model_can_send_through_the_configured_cli_route() {
        use opi_ai::catalog::{ModelsStore, decode_document};
        use serde_json::{Value, json};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_lock = PROVIDER_ENV_LOCK.lock().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let user_dir = tempfile::tempdir().unwrap();
        let session_dir = tempfile::tempdir().unwrap();
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[("OPI_SESSIONS_DIR", session_blocker.as_os_str())]);
        // The CLI core's debug-build poll chain (catalog listing, then an
        // `openai-responses` call) exceeds the 2 MiB default test-thread stack.
        // Drive it on an 8 MiB thread, the stack the conformance replay harness
        // gives the product binary (`RUST_MIN_STACK=8388608`). The core future is
        // `!Send` (`CommandOutput`), so `block_on` stays on that thread.
        let workspace_root = workspace.path().to_owned();
        let user_config_dir = user_dir.path().to_owned();
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Runtime::new().unwrap().block_on(async {
                    let server = MockServer::start().await;
                    Mock::given(method("POST"))
                        .and(path("/v1/responses"))
                        .and(header("authorization", "Bearer synthetic-catalog-check"))
                        .respond_with(ResponseTemplate::new(200).set_body_raw(concat!(
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"cached route\"}\n\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"cached\",\"status\":\"completed\",\"output\":[]}}\n\n",
                        ), "text/event-stream"))
                        .expect(1)
                        .mount(&server)
                        .await;
                    let catalogs = decode_document(&json!({"providers": {"openai": {
                        "lastModified": 1796086923000_i64,
                        "models": [{
                            "id": "fixture-chat", "name": "Cached fixture", "api": "openai-responses",
                            "baseUrl": "http://127.0.0.1:1/unused", "headers": {"x-catalog-origin": "remote"},
                            "input": ["text"], "reasoning": false, "contextWindow": 16000, "maxTokens": 1024,
                        }],
                    }}})).unwrap();
                    ModelsStore::open(user_config_dir.join("remote-models.json")).unwrap()
                        .begin().commit(catalogs).await.unwrap();
                    let backend = FakeKeyringBackend::new();
                    backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "openai", "api_key");
                    backend.seed_credential(KEYCHAIN_SERVICE, "openai", &opi_ai::Credential::ApiKey("synthetic-catalog-check".into()));
                    let mut config = OpiConfig::default();
                    config.defaults.model = "openai:fixture-chat".into();
                    config.defaults.credential_backend = Some(CredentialBackendSource::Keychain);
                    config.providers.openai.base_url = Some(format!("{}/v1", server.uri()));
                    let listing = run_list_models_command_core(&config, true, user_config_dir.clone(), {
                        let backend = backend.clone();
                        Box::new(move || Box::new(backend))
                    }).await;
                    assert_eq!(listing.exit_code, 0, "{}", listing.stderr);
                    assert!(listing.stdout.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
                        .any(|entry| entry["provider"] == "openai" && entry["model"] == "fixture-chat" && entry["display_name"] == "Cached fixture"));
                    let (output, stdout, stderr) = CommandOutput::capturing();
                    let exit = run_non_interactive_core(
                        &Cli::parse_from(["opi", "--no-tools"]),
                        &config, "prompt for the cached model", None, None,
                        opi_coding_agent::policy::ToolSelection::Disabled,
                        opi_coding_agent::project_trust::TrustDecision::Untrusted,
                        workspace_root, user_config_dir,
                        Box::new(move || Box::new(backend)), None, output, |_| {},
                    ).await;
                    assert_eq!(exit, 0, "{}", stderr.lock().unwrap());
                    assert!(stdout.lock().unwrap().contains("cached route"));
                    let requests = server.received_requests().await.unwrap();
                    assert_eq!(requests.len(), 1);
                    assert!(!requests[0].headers.contains_key("x-catalog-origin"));
                    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
                    assert_eq!(body["model"], "fixture-chat");
                    assert_eq!(body["max_output_tokens"], 1024);
                });
            })
            .unwrap()
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        assert!(session_blocker.is_file());
    }

    #[test]
    fn interactive_cli_exits_after_tui_without_joining_outgoing_work() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const MARKER_ENV: &str = "OPI_TEST_INTERACTIVE_EXIT_MARKER";
        if let Some(marker) = std::env::var_os(MARKER_ENV) {
            let runtime = tokio::runtime::Runtime::new().expect("fixture runtime");
            let (started, ready) = tokio::sync::oneshot::channel();
            let (_release, hold) = std::sync::mpsc::sync_channel::<()>(0);
            runtime.spawn(async move {
                started.send(()).expect("announce blocking call");
                let _ = hold.recv();
            });
            super::run_interactive_to_exit(runtime, async {
                ready.await.expect("outgoing work has started");
                std::fs::write(marker, b"tui returned").expect("write exit marker");
            });
        }

        let temp = tempfile::tempdir().expect("fixture directory");
        let marker = temp.path().join("tui-returned");
        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "tests::interactive_cli_exits_after_tui_without_joining_outgoing_work",
            ])
            .env(MARKER_ENV, &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("start interactive exit child");
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = child.try_wait().expect("poll interactive exit child") {
                assert!(status.success(), "child exited with {status}");
                assert_eq!(
                    std::fs::read(marker).expect("TUI returned"),
                    b"tui returned"
                );
                break;
            }
            if Instant::now() >= deadline {
                child.kill().expect("stop blocked fixture child");
                child.wait().expect("reap blocked fixture child");
                assert!(
                    marker.is_file(),
                    "fixture child never returned from the TUI"
                );
                panic!("the process still waits for outgoing work after the TUI returned");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[derive(Clone, Copy)]
    enum CanaryReply {
        Present,
        BackendUnavailable,
    }

    #[derive(Default)]
    struct CanaryCounts {
        factory_calls: AtomicUsize,
        presence_get_calls: AtomicUsize,
        protected_get_calls: AtomicUsize,
        set_calls: AtomicUsize,
        delete_calls: AtomicUsize,
    }

    struct CanaryKeyringBackend {
        reply: CanaryReply,
        counts: Arc<CanaryCounts>,
    }

    impl KeyringBackend for CanaryKeyringBackend {
        fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
            if service == KEYCHAIN_PRESENCE_SERVICE {
                self.counts
                    .presence_get_calls
                    .fetch_add(1, Ordering::SeqCst);
                return match self.reply {
                    CanaryReply::Present => {
                        Ok((provider_id == "anthropic").then(|| "api_key".to_owned()))
                    }
                    CanaryReply::BackendUnavailable => Err(BackendError::BackendUnavailable(
                        "fix-f-canary-backend-unavailable".to_owned(),
                    )),
                };
            }

            self.counts
                .protected_get_calls
                .fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Other(format!(
                "protected credential read forbidden: {FIX_F_SECRET_CANARY}"
            )))
        }

        fn set(
            &self,
            _service: &str,
            _provider_id: &str,
            _value: &str,
        ) -> Result<(), BackendError> {
            self.counts.set_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Other("unexpected canary set".to_owned()))
        }

        fn delete(&self, _service: &str, _provider_id: &str) -> Result<(), BackendError> {
            self.counts.delete_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Other("unexpected canary delete".to_owned()))
        }
    }

    fn canary_factory(reply: CanaryReply, counts: Arc<CanaryCounts>) -> KeyringBackendFactory {
        Box::new(move || {
            counts.factory_calls.fetch_add(1, Ordering::SeqCst);
            Box::new(CanaryKeyringBackend { reply, counts })
        })
    }

    fn assert_canary_route(counts: &CanaryCounts, outcome: &CommandOutcome) {
        assert_eq!(counts.factory_calls.load(Ordering::SeqCst), 1);
        assert!(counts.presence_get_calls.load(Ordering::SeqCst) > 0);
        assert_eq!(counts.protected_get_calls.load(Ordering::SeqCst), 0);
        assert_eq!(counts.set_calls.load(Ordering::SeqCst), 0);
        assert_eq!(counts.delete_calls.load(Ordering::SeqCst), 0);
        assert!(!outcome.stdout.contains(FIX_F_SECRET_CANARY));
        assert!(!outcome.stderr.contains(FIX_F_SECRET_CANARY));
    }

    fn keychain_config() -> OpiConfig {
        let mut config = OpiConfig::default();
        config.defaults.model = "anthropic:claude-fix-f".to_owned();
        config.defaults.credential_backend = Some(CredentialBackendSource::Keychain);
        config
    }

    static PROVIDER_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct ProviderEnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl ProviderEnvGuard {
        fn clear() -> Self {
            Self::scoped(&[])
        }

        fn scoped(overrides: &[(&'static str, &std::ffi::OsStr)]) -> Self {
            let mut names = vec![
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_OAUTH_TOKEN",
                "OPENAI_API_KEY",
                "OPENROUTER_API_KEY",
                "MISTRAL_API_KEY",
                "GEMINI_API_KEY",
                "AZURE_OPENAI_API_KEY",
                "VERTEX_ACCESS_TOKEN",
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_PROFILE",
            ];
            for (name, _) in overrides {
                if !names.contains(name) {
                    names.push(name);
                }
            }
            let original = names
                .iter()
                .copied()
                .map(|name| (name, std::env::var_os(name)))
                .collect();
            for name in &names {
                // SAFETY: command-core tests serialize and restore these variables.
                unsafe { std::env::remove_var(name) };
            }
            for (name, value) in overrides {
                // SAFETY: command-core tests serialize and restore these variables.
                unsafe { std::env::set_var(name, value) };
            }
            Self(original)
        }
    }

    impl Drop for ProviderEnvGuard {
        fn drop(&mut self) {
            for (name, value) in self.0.drain(..) {
                match value {
                    Some(value) => {
                        // SAFETY: command-core tests serialize and restore these variables.
                        unsafe { std::env::set_var(name, value) };
                    }
                    None => {
                        // SAFETY: command-core tests serialize and restore these variables.
                        unsafe { std::env::remove_var(name) };
                    }
                }
            }
        }
    }

    fn doctor_context<'a>(
        config: &'a OpiConfig,
        dir: &'a std::path::Path,
        config_error: Option<&'a opi_coding_agent::config::ConfigError>,
    ) -> DoctorContext<'a> {
        static EMPTY_PROBES: std::sync::LazyLock<
            std::collections::HashMap<String, opi_ai::CredentialSource>,
        > = std::sync::LazyLock::new(std::collections::HashMap::new);
        DoctorContext {
            config,
            config_error,
            workspace_root: dir,
            user_config_dir: dir,
            sessions_dir: dir,
            term: None,
            term_program: None,
            term_features: None,
            no_color: false,
            colorterm: None,
            env_var: &|_| None,
            store_probe: &EMPTY_PROBES,
        }
    }

    #[test]
    fn headless_trust_core_skips_untrusted_project_config() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join(".opi")).expect("project config dir");
        std::fs::write(
            workspace.path().join(".opi").join("config.toml"),
            "[defaults]\nmodel = \"project:model\"\n",
        )
        .expect("project config");
        let user = tempfile::tempdir().expect("user config");
        std::fs::write(
            user.path().join("config.toml"),
            "[defaults]\nmodel = \"user:model\"\ndefault_project_trust = \"never\"\n",
        )
        .expect("user config");

        let (config, decision) = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(resolve_headless_trust_config_core(
                opi_coding_agent::config::ConfigSource {
                    cli_model: None,
                    config_path: None,
                    env_model: None,
                    project_dir: Some(workspace.path().to_path_buf()),
                    user_config_path: Some(user.path().join("config.toml")),
                },
                Some(workspace.path().to_path_buf()),
                user.path().to_path_buf(),
                opi_coding_agent::project_trust::ProjectTrustCli {
                    trust: false,
                    no_trust: false,
                },
                None,
                None,
                None,
            ))
            .expect("headless trust resolution");

        assert_eq!(
            decision,
            opi_coding_agent::project_trust::TrustDecision::Untrusted
        );
        assert_eq!(config.defaults.model, "user:model");
    }

    #[test]
    fn headless_trust_core_skips_undecided_project_config_and_resources() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join(".opi")).expect("project config dir");
        std::fs::write(
            workspace.path().join(".opi").join("config.toml"),
            "[defaults]\nmodel = \"project:model\"\n[extensions]\npaths = [\"project-extension\"]\n",
        )
        .expect("project config");
        let user = tempfile::tempdir().expect("user config");
        std::fs::write(
            user.path().join("config.toml"),
            "[defaults]\nmodel = \"user:model\"\n",
        )
        .expect("user config");
        let staged =
            opi_coding_agent::config::stage_config(opi_coding_agent::config::ConfigSource {
                cli_model: None,
                config_path: None,
                env_model: None,
                project_dir: Some(workspace.path().to_path_buf()),
                user_config_path: Some(user.path().join("config.toml")),
            })
            .expect("stage config");

        let config = resolve_headless_trust_config_finalization(
            staged,
            opi_coding_agent::project_trust::TrustDecision::Undecided,
            None,
            None,
        )
        .expect("undecided finalization");

        assert_eq!(config.defaults.model, "user:model");
        assert!(config.extensions.paths.is_empty());
    }

    #[test]
    fn headless_trust_core_applies_execution_overrides_from_cli_flags() {
        // D.2 flagged (L-D3): `apply_execution_overrides` is covered as a direct
        // method call elsewhere; this drives the PRODUCTION resolver call site
        // (resolve_headless_trust_config_core -> config.apply_execution_overrides)
        // with non-None execution arguments so deleting that call would fail.
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join(".opi")).expect("project config dir");
        let user = tempfile::tempdir().expect("user config");
        std::fs::write(
            user.path().join("config.toml"),
            "[defaults]\ndefault_project_trust = \"never\"\n",
        )
        .expect("user config");

        let (config, _decision) = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(resolve_headless_trust_config_core(
                opi_coding_agent::config::ConfigSource {
                    cli_model: None,
                    config_path: None,
                    env_model: None,
                    project_dir: Some(workspace.path().to_path_buf()),
                    user_config_path: Some(user.path().join("config.toml")),
                },
                Some(workspace.path().to_path_buf()),
                user.path().to_path_buf(),
                opi_coding_agent::project_trust::ProjectTrustCli {
                    trust: false,
                    no_trust: false,
                },
                // --execution-backend opi-sandbox --execution-strategy model
                Some("opi-sandbox"),
                Some(opi_coding_agent::config::ExecutionStrategy::Model),
                None,
            ))
            .expect("headless trust resolution");

        // The CLI overrides reached config.execution via apply_execution_overrides
        // (backend sets Fixed, then strategy overrides to Model, keeping backend).
        assert_eq!(config.execution.backend, "opi-sandbox");
        assert_eq!(
            config.execution.strategy,
            opi_coding_agent::config::ExecutionStrategy::Model
        );
        // apply_execution_overrides touches only strategy/backend; the resolved
        // permissions map is unaffected (default-empty here).
        assert!(config.execution.permissions.is_empty());
    }

    #[test]
    fn headless_invalid_rules_override_fails_during_config_resolution() {
        let workspace = tempfile::tempdir().expect("workspace");
        let user = tempfile::tempdir().expect("user config");
        std::fs::write(
            user.path().join("config.toml"),
            "[defaults]\ndefault_project_trust = \"never\"\n",
        )
        .expect("user config");
        let error = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(resolve_headless_trust_config_core(
                opi_coding_agent::config::ConfigSource {
                    cli_model: None,
                    config_path: None,
                    env_model: None,
                    project_dir: Some(workspace.path().to_path_buf()),
                    user_config_path: Some(user.path().join("config.toml")),
                },
                Some(workspace.path().to_path_buf()),
                user.path().to_path_buf(),
                opi_coding_agent::project_trust::ProjectTrustCli {
                    trust: false,
                    no_trust: false,
                },
                None,
                Some(opi_coding_agent::config::ExecutionStrategy::Rules),
                None,
            ))
            .expect_err("rules override without rules must fail as config");
        assert!(matches!(error, super::StartupTrustConfigError::Config(_)));
    }

    #[test]
    fn interactive_trust_core_applies_execution_overrides_from_cli_flags() {
        // D.2 must-fix (L-D3): the interactive resolver's `apply_execution_overrides`
        // call site lives in the prompt-independent `resolve_interactive_trust_config_core`
        // (the tail of `resolve_interactive_trust_config`, extracted so it is testable
        // without the TuiTrustPrompt coupling). Deleting that call fails this test,
        // closing the gap the headless path already closed.
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join(".opi")).expect("project config dir");
        let user = tempfile::tempdir().expect("user config");
        std::fs::write(
            user.path().join("config.toml"),
            "[defaults]\ndefault_project_trust = \"never\"\n",
        )
        .expect("user config");
        let staged =
            opi_coding_agent::config::stage_config(opi_coding_agent::config::ConfigSource {
                cli_model: None,
                config_path: None,
                env_model: None,
                project_dir: Some(workspace.path().to_path_buf()),
                user_config_path: Some(user.path().join("config.toml")),
            })
            .expect("stage config");
        let config = resolve_interactive_trust_config_core(
            staged,
            opi_coding_agent::project_trust::TrustDecision::Trusted,
            // --execution-backend opi-sandbox --execution-strategy model
            Some("opi-sandbox"),
            Some(opi_coding_agent::config::ExecutionStrategy::Model),
        )
        .expect("interactive trust core resolves");
        assert_eq!(config.execution.backend, "opi-sandbox");
        assert_eq!(
            config.execution.strategy,
            opi_coding_agent::config::ExecutionStrategy::Model
        );
        assert!(config.execution.permissions.is_empty());
    }

    #[test]
    fn interactive_trust_core_skips_undecided_project_config_and_resources() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join(".opi")).expect("project config dir");
        std::fs::write(
            workspace.path().join(".opi").join("config.toml"),
            "[defaults]\nmodel = \"project:model\"\n[extensions]\npaths = [\"project-extension\"]\n",
        )
        .expect("project config");
        let user = tempfile::tempdir().expect("user config");
        std::fs::write(
            user.path().join("config.toml"),
            "[defaults]\nmodel = \"user:model\"\n",
        )
        .expect("user config");
        let staged =
            opi_coding_agent::config::stage_config(opi_coding_agent::config::ConfigSource {
                cli_model: None,
                config_path: None,
                env_model: None,
                project_dir: Some(workspace.path().to_path_buf()),
                user_config_path: Some(user.path().join("config.toml")),
            })
            .expect("stage config");

        let config = resolve_interactive_trust_config_core(
            staged,
            opi_coding_agent::project_trust::TrustDecision::Undecided,
            None,
            None,
        )
        .expect("undecided finalization");

        assert_eq!(config.defaults.model, "user:model");
        assert!(config.extensions.paths.is_empty());
    }

    #[test]
    fn interactive_invalid_rules_override_fails_during_config_resolution() {
        let user = tempfile::tempdir().expect("user config");
        let staged =
            opi_coding_agent::config::stage_config(opi_coding_agent::config::ConfigSource {
                cli_model: None,
                config_path: None,
                env_model: None,
                project_dir: None,
                user_config_path: Some(user.path().join("missing.toml")),
            })
            .expect("stage config");
        let error = resolve_interactive_trust_config_core(
            staged,
            opi_coding_agent::project_trust::TrustDecision::Untrusted,
            None,
            Some(opi_coding_agent::config::ExecutionStrategy::Rules),
        )
        .expect_err("rules override without rules must fail as config");
        assert!(matches!(
            error,
            opi_coding_agent::config::ConfigError::InvalidExecutionConfig { .. }
        ));
    }

    #[test]
    fn list_models_command_core_uses_injected_present_backend() {
        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let _env = ProviderEnvGuard::clear();
        let dir = tempfile::tempdir().expect("temp dir");
        let counts = Arc::new(CanaryCounts::default());
        let outcome = tokio::runtime::Runtime::new().expect("runtime").block_on(
            run_list_models_command_core(
                &keychain_config(),
                false,
                dir.path().to_path_buf(),
                canary_factory(CanaryReply::Present, Arc::clone(&counts)),
            ),
        );

        assert_canary_route(&counts, &outcome);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
        assert!(outcome.stdout.contains("PROVIDER"));
        assert!(outcome.stdout.contains("anthropic"));
        assert!(outcome.stdout.contains("claude"));
    }

    #[test]
    fn list_models_command_core_uses_injected_unavailable_backend() {
        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let _env = ProviderEnvGuard::clear();
        let dir = tempfile::tempdir().expect("temp dir");
        let counts = Arc::new(CanaryCounts::default());
        let outcome = tokio::runtime::Runtime::new().expect("runtime").block_on(
            run_list_models_command_core(
                &keychain_config(),
                false,
                dir.path().to_path_buf(),
                canary_factory(CanaryReply::BackendUnavailable, Arc::clone(&counts)),
            ),
        );

        assert_canary_route(&counts, &outcome);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.stderr.is_empty());
        assert!(
            !outcome.stdout.contains("github-copilot"),
            "{}",
            outcome.stdout
        );
    }

    #[test]
    fn list_models_command_core_preserves_json_and_config_error_contract() {
        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let _env = ProviderEnvGuard::clear();
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");

        let json_counts = Arc::new(CanaryCounts::default());
        let json = runtime.block_on(run_list_models_command_core(
            &keychain_config(),
            true,
            dir.path().to_path_buf(),
            canary_factory(CanaryReply::Present, Arc::clone(&json_counts)),
        ));
        assert_canary_route(&json_counts, &json);
        assert_eq!(json.exit_code, 0);
        assert!(json.stderr.is_empty());
        for line in json.stdout.lines() {
            let value: serde_json::Value = serde_json::from_str(line).expect("NDJSON model row");
            assert!(value.get("model").is_some());
            assert!(value.get("provider").is_some());
            assert!(value.get("display_name").is_some());
        }

        let mut invalid = keychain_config();
        invalid.providers.anthropic.proxy = Some(ProviderProxyConfig {
            url: "not a proxy url".to_owned(),
            no_proxy: None,
        });
        let error_counts = Arc::new(CanaryCounts::default());
        let error = runtime.block_on(run_list_models_command_core(
            &invalid,
            false,
            dir.path().to_path_buf(),
            canary_factory(CanaryReply::Present, Arc::clone(&error_counts)),
        ));
        assert_canary_route(&error_counts, &error);
        assert_eq!(error.exit_code, 2);
        assert!(error.stdout.is_empty());
        assert!(error.stderr.contains("opi: config error:"));
        assert!(
            error
                .stderr
                .contains("failed to build HTTP client with proxy config")
        );
    }

    #[test]
    fn doctor_command_core_uses_injected_present_backend() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = keychain_config();
        let counts = Arc::new(CanaryCounts::default());
        let outcome =
            tokio::runtime::Runtime::new()
                .expect("runtime")
                .block_on(run_doctor_command_core(
                    &[DoctorScope::Provider],
                    &doctor_context(&config, dir.path(), None),
                    false,
                    dir.path().to_path_buf(),
                    canary_factory(CanaryReply::Present, Arc::clone(&counts)),
                ));

        assert_canary_route(&counts, &outcome);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.stderr.is_empty());
        assert!(outcome.stdout.contains("credentials present"));
    }

    #[test]
    fn doctor_command_core_uses_injected_unavailable_backend() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = keychain_config();
        let counts = Arc::new(CanaryCounts::default());
        let outcome =
            tokio::runtime::Runtime::new()
                .expect("runtime")
                .block_on(run_doctor_command_core(
                    &[DoctorScope::Provider],
                    &doctor_context(&config, dir.path(), None),
                    true,
                    dir.path().to_path_buf(),
                    canary_factory(CanaryReply::BackendUnavailable, Arc::clone(&counts)),
                ));

        assert_canary_route(&counts, &outcome);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.stderr.is_empty());
        assert!(
            outcome
                .stdout
                .contains("doctor_provider_credential_backend")
        );
        assert!(outcome.stdout.contains("fix-f-canary-backend-unavailable"));
    }

    #[test]
    fn doctor_command_core_preserves_scope_and_config_error_contract() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = keychain_config();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");

        let subset_counts = Arc::new(CanaryCounts::default());
        let subset = runtime.block_on(run_doctor_command_core(
            &[DoctorScope::Config, DoctorScope::Rpc],
            &doctor_context(&config, dir.path(), None),
            true,
            dir.path().to_path_buf(),
            canary_factory(CanaryReply::Present, Arc::clone(&subset_counts)),
        ));
        assert_canary_route(&subset_counts, &subset);
        assert_eq!(subset.exit_code, 0);
        let scopes: std::collections::HashSet<_> = subset
            .stdout
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("doctor NDJSON row")["scope"]
                    .as_str()
                    .expect("scope string")
                    .to_owned()
            })
            .collect();
        assert_eq!(scopes, ["config".to_owned(), "rpc".to_owned()].into());

        let config_error = opi_coding_agent::config::ConfigError::Read {
            path: dir.path().join("broken.toml"),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, "broken config"),
        };
        let error_counts = Arc::new(CanaryCounts::default());
        let error = runtime.block_on(run_doctor_command_core(
            &[DoctorScope::Config],
            &doctor_context(&config, dir.path(), Some(&config_error)),
            true,
            dir.path().to_path_buf(),
            canary_factory(CanaryReply::BackendUnavailable, Arc::clone(&error_counts)),
        ));
        assert_canary_route(&error_counts, &error);
        assert_eq!(error.exit_code, 2);
        assert!(error.stderr.is_empty());
        assert!(error.stdout.contains("\"source\":\"config\""));
        assert!(error.stdout.contains("\"severity\":\"error\""));
    }

    #[test]
    fn write_command_outcome_preserves_stdout_stderr_and_exit_code() {
        let outcome = CommandOutcome {
            stdout: "stdout bytes\n".to_owned(),
            stderr: "stderr bytes\n".to_owned(),
            exit_code: 2,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit_code = write_command_outcome(&outcome, &mut stdout, &mut stderr)
            .expect("in-memory output write");

        assert_eq!(stdout, b"stdout bytes\n");
        assert_eq!(stderr, b"stderr bytes\n");
        assert_eq!(exit_code, 2);
    }

    #[tokio::test]
    async fn print_and_json_interrupt_cancel_the_shared_token_and_return_the_lifecycle_result() {
        let cancellation = tokio_util::sync::CancellationToken::new();
        let observed = cancellation.clone();
        let operation = async move {
            observed.cancelled().await;
            opi_coding_agent::runner::NonInteractiveResult {
                stdout: "lifecycle-result-canary".to_owned(),
                stderr: "cancelled".to_owned(),
                exit_code: opi_coding_agent::runner::ExitCode::Interrupted as i32,
            }
        };

        let result = super::complete_non_interactive_after_interrupt(
            operation,
            std::future::ready(()),
            cancellation,
        )
        .await;

        assert_eq!(result.stdout, "lifecycle-result-canary");
        assert_eq!(result.stderr, "cancelled");
        assert_eq!(
            result.exit_code,
            opi_coding_agent::runner::ExitCode::Interrupted as i32
        );
    }

    #[test]
    fn interrupt_listener_runs_while_the_cli_operation_waits_synchronously() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let observed = cancellation.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let operation = async move {
            started.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !observed.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                observed.is_cancelled(),
                "interrupt must progress independently of output backpressure"
            );
            opi_coding_agent::runner::NonInteractiveResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 130,
            }
        };
        let result = runtime.block_on(super::complete_non_interactive_after_interrupt(
            operation,
            async move {
                waiting.await.unwrap();
            },
            cancellation,
        ));
        assert_eq!(result.exit_code, 130);
    }

    struct OrderingKeyringBackend {
        inner: FakeKeyringBackend,
        events: Arc<Mutex<Vec<&'static str>>>,
        live: Arc<AtomicBool>,
    }

    impl OrderingKeyringBackend {
        fn inner(&self) -> &FakeKeyringBackend {
            &self.inner
        }

        fn record_entry_creation(&self) {
            assert!(
                self.live.load(Ordering::SeqCst),
                "entry creation must follow test-owned store installation"
            );
            self.events
                .lock()
                .expect("ordering events")
                .push("entry_creation");
        }
    }

    impl KeyringBackend for OrderingKeyringBackend {
        fn get(&self, service: &str, provider_id: &str) -> Result<Option<String>, BackendError> {
            self.record_entry_creation();
            self.inner().get(service, provider_id)
        }

        fn set(&self, service: &str, provider_id: &str, value: &str) -> Result<(), BackendError> {
            self.record_entry_creation();
            self.inner().set(service, provider_id, value)
        }

        fn delete(&self, service: &str, provider_id: &str) -> Result<(), BackendError> {
            self.record_entry_creation();
            self.inner().delete(service, provider_id)
        }
    }

    impl Drop for OrderingKeyringBackend {
        fn drop(&mut self) {
            self.live.store(false, Ordering::SeqCst);
            self.events
                .lock()
                .expect("ordering events")
                .push("guard_drop");
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn native_keyring_precedes_interactive_startup() {
        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[("OPI_SESSIONS_DIR", session_blocker.as_os_str())]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let live = Arc::new(AtomicBool::new(false));
        let factory_events = Arc::clone(&events);
        let factory_live = Arc::clone(&live);
        let backend_factory: KeyringBackendFactory = Box::new(move || {
            let backend = FakeKeyringBackend::new();
            factory_live.store(true, Ordering::SeqCst);
            factory_events
                .lock()
                .expect("ordering events")
                .push("native_install");
            backend.seed_raw(
                KEYCHAIN_SERVICE,
                "openai",
                r#"{"version":1,"kind":"api_key","api_key":"test-interactive-ordering"}"#,
            );
            backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "openai", "api_key");
            Box::new(OrderingKeyringBackend {
                inner: backend,
                events: Arc::clone(&factory_events),
                live: Arc::clone(&factory_live),
            })
        });

        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let mut config = opi_coding_agent::config::OpiConfig::default();
        config.defaults.model = "openai:gpt-4o".into();
        let cli = Cli::parse_from(["opi"]);
        let launch_events = Arc::clone(&events);
        let launch_live = Arc::clone(&live);
        assert!(
            events.lock().expect("ordering events").is_empty(),
            "backend construction must remain lazy until interactive core"
        );
        run_interactive_core(
            &cli,
            &config,
            opi_coding_agent::project_trust::TrustDecision::Trusted,
            None,
            None,
            opi_coding_agent::policy::ToolSelection::Default,
            workspace_dir.path().to_path_buf(),
            user_config_dir.path().to_path_buf(),
            backend_factory,
            None,
            move |_harness, _model, _theme_name, _keybindings| async move {
                assert!(
                    launch_live.load(Ordering::SeqCst),
                    "test-owned store must remain installed at the TUI launch boundary"
                );
                launch_events
                    .lock()
                    .expect("ordering events")
                    .push("tui_launch");
                Ok::<(), Box<dyn std::error::Error>>(())
            },
        )
        .await;
        assert!(!live.load(Ordering::SeqCst));
        assert!(
            session_blocker.is_file(),
            "session path must remain blocked"
        );

        let events = events.lock().expect("ordering events");
        assert_eq!(events.first(), Some(&"native_install"), "{events:?}");
        let first_entry = events
            .iter()
            .position(|event| *event == "entry_creation")
            .expect("at least one keyring entry creation");
        let tui_launch = events
            .iter()
            .position(|event| *event == "tui_launch")
            .expect("actual TUI launch boundary");
        let guard_drop = events
            .iter()
            .position(|event| *event == "guard_drop")
            .expect("native guard drop event");
        assert!(
            0 < first_entry && first_entry < tui_launch && tui_launch < guard_drop,
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&"guard_drop"), "{events:?}");
    }

    async fn assert_store_lives_through_run_callback(run_mode: &'static str) {
        let backend = FakeKeyringBackend::new();
        backend.seed_raw(
            KEYCHAIN_SERVICE,
            "anthropic",
            r#"{"version":1,"kind":"api_key","api_key":"test-run-lifetime"}"#,
        );
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
        let events = Arc::new(Mutex::new(vec!["native_install"]));
        let live = Arc::new(AtomicBool::new(true));

        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = opi_coding_agent::config::OpiConfig::default();
        config.defaults.model = "anthropic:claude-sonnet-4-5-20250514".into();
        let bundle = opi_coding_agent::provider_factory::build_provider_bundle(
            &config,
            dir.path().to_path_buf(),
            Box::new({
                let events = Arc::clone(&events);
                let live = Arc::clone(&live);
                move || {
                    Box::new(OrderingKeyringBackend {
                        inner: backend,
                        events,
                        live,
                    })
                }
            }),
        )
        .await
        .expect("ordinary API-key provider bundle");

        let callback_live = Arc::clone(&live);
        let completed = with_provider_bundle(
            bundle,
            move |provider, _auth_resolver, _store, _diagnostics, _extra_routes| async move {
                assert_eq!(provider.id(), "anthropic");
                assert!(
                    callback_live.load(Ordering::SeqCst),
                    "test-owned store must remain installed throughout {run_mode} callback"
                );
                tokio::task::yield_now().await;
                assert!(
                    callback_live.load(Ordering::SeqCst),
                    "test-owned store must remain installed after an await in {run_mode} callback"
                );
                true
            },
        )
        .await;

        assert!(completed);
        assert!(
            !live.load(Ordering::SeqCst),
            "test-owned store must be dropped after {run_mode} callback returns"
        );
    }

    #[tokio::test]
    async fn native_store_lives_through_noninteractive_run_callback() {
        assert_store_lives_through_run_callback("noninteractive").await;
    }

    #[tokio::test]
    async fn native_store_lives_through_rpc_run_callback() {
        assert_store_lives_through_run_callback("rpc").await;
    }

    fn backend_fallback_config() -> OpiConfig {
        let mut config = OpiConfig::default();
        config.defaults.model = "anthropic:claude-sonnet-4-5-20250514".into();
        config.providers.anthropic.api_key_env = FIX_G_API_KEY_ENV.into();
        config
    }

    fn unavailable_backend_factory() -> KeyringBackendFactory {
        Box::new(|| Box::new(FakeKeyringBackend::new().with_unavailable()))
    }

    fn empty_backend_factory() -> KeyringBackendFactory {
        Box::new(|| Box::new(FakeKeyringBackend::new()))
    }

    fn configured_backend_factory() -> KeyringBackendFactory {
        let backend = FakeKeyringBackend::new();
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
        backend.seed_raw(
            KEYCHAIN_SERVICE,
            "anthropic",
            r#"{"version":1,"kind":"api_key","api_key":"test-command-core"}"#,
        );
        Box::new(move || Box::new(backend.clone()))
    }

    fn malformed_backend_factory() -> KeyringBackendFactory {
        let backend = FakeKeyringBackend::new();
        backend.seed_raw(KEYCHAIN_PRESENCE_SERVICE, "anthropic", "api_key");
        backend.seed_raw(
            KEYCHAIN_SERVICE,
            "anthropic",
            &format!(
                r#"{{"version":"{FIX_I_STORED_CANARY}","kind":"api_key","api_key":"stored"}}"#
            ),
        );
        Box::new(move || Box::new(backend.clone()))
    }

    fn malformed_keychain_config() -> OpiConfig {
        let mut config = keychain_config();
        config.providers.anthropic.api_key_env = FIX_I_FALLBACK_ENV.into();
        config
    }

    fn session_blocker(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("sessions-must-stay-disabled");
        std::fs::write(&path, b"not a directory").expect("session blocker file");
        path
    }

    #[test]
    fn credential_aware_production_core_tests_isolate_sessions() {
        let source = include_str!("main.rs");
        let core_markers = [
            ["run_", "interactive_core("].concat(),
            ["run_", "non_interactive_core("].concat(),
            ["run_", "rpc_core("].concat(),
        ];
        let required_markers = [
            ["PROVIDER_ENV", "_LOCK"].concat(),
            ["ProviderEnvGuard", "::scoped"].concat(),
            ["OPI_SESSIONS", "_DIR"].concat(),
            ["session_blocker", ".is_file()"].concat(),
        ];
        let mut current_test = None::<String>;
        let mut test_chunks = Vec::new();

        for line in source.lines() {
            let trimmed = line.trim();
            let starts_test = line.starts_with("    #[")
                && (trimmed == "#[test]" || trimmed.starts_with("#[tokio::test"));
            if starts_test && let Some(chunk) = current_test.replace(String::new()) {
                test_chunks.push(chunk);
            }
            if let Some(chunk) = &mut current_test {
                chunk.push_str(line);
                chunk.push('\n');
            }
        }
        if let Some(chunk) = current_test {
            test_chunks.push(chunk);
        }

        let mut failures = Vec::new();
        for chunk in test_chunks {
            if !core_markers.iter().any(|marker| chunk.contains(marker)) {
                continue;
            }
            let name = chunk
                .lines()
                .find_map(|line| {
                    let signature = line
                        .trim()
                        .strip_prefix("fn ")
                        .or_else(|| line.trim().strip_prefix("async fn "))?;
                    signature.split('(').next()
                })
                .unwrap_or("unknown test");
            for required in &required_markers {
                if !chunk.contains(required) {
                    failures.push(format!("{name} is missing `{required}`"));
                }
            }
        }

        assert!(
            failures.is_empty(),
            "credential-aware production-core tests must isolate session IO:\n{}",
            failures.join("\n")
        );
    }

    fn assert_single_backend_fallback(diagnostics: &[serde_json::Value]) {
        use opi_agent::diagnostic::SOURCE_PROVIDER;

        let matches: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic["code"] == "provider_credential_backend_unavailable")
            .collect();
        assert_eq!(matches.len(), 1, "{diagnostics:?}");
        let diagnostic = matches[0];
        assert_eq!(diagnostic["source"], SOURCE_PROVIDER);
        assert_eq!(diagnostic["severity"], "warning");
        assert_eq!(diagnostic["details"]["provider"], "anthropic");
        assert_eq!(diagnostic["details"]["env_var"], FIX_G_API_KEY_ENV);
        assert_eq!(
            diagnostic["details"]["credential_source"],
            "environment_fallback"
        );
        assert!(
            !serde_json::to_string(diagnostic)
                .expect("diagnostic serializes")
                .contains(FIX_G_SECRET_CANARY),
            "fallback diagnostic must not leak the API key canary"
        );
    }

    #[test]
    fn noninteractive_auth_failure_uses_production_core_in_text_and_json_modes() {
        use opi_ai::provider::ProviderError;
        use opi_ai::test_support::{MockProvider, MockResponse};
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[("OPI_SESSIONS_DIR", session_blocker.as_os_str())]);

        for json in [false, true] {
            let cli = if json {
                Cli::parse_from(["opi", "--json"])
            } else {
                Cli::parse_from(["opi"])
            };
            let observed = Arc::new(AtomicBool::new(false));
            let observed_result = Arc::clone(&observed);
            let (output, stdout, stderr) = CommandOutput::capturing();
            let exit_code = tokio::runtime::Runtime::new().expect("runtime").block_on(
                run_non_interactive_core(
                    &cli,
                    &keychain_config(),
                    "hello",
                    None,
                    None,
                    opi_coding_agent::policy::ToolSelection::Default,
                    opi_coding_agent::project_trust::TrustDecision::Trusted,
                    workspace_dir.path().to_path_buf(),
                    user_config_dir.path().to_path_buf(),
                    empty_backend_factory(),
                    Some(Box::new(MockProvider::new_with_errors(
                        "anthropic",
                        vec![MockResponse::Error(ProviderError::CredentialNeeded {
                            provider_id: "anthropic".into(),
                        })],
                    ))),
                    output,
                    move |_| observed_result.store(true, Ordering::SeqCst),
                ),
            );

            assert_eq!(exit_code, ExitCode::AuthFailure as i32);
            assert!(observed.load(Ordering::SeqCst));
            let stdout = stdout.lock().expect("stdout capture").clone();
            if json {
                let remediation_events: Vec<_> = stdout
                    .lines()
                    .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                    .filter(|line| line["type"] == "CredentialNeeded")
                    .collect();
                assert_eq!(
                    remediation_events.len(),
                    1,
                    "expected exactly one typed stream-time credential remediation"
                );
                let remediation = &remediation_events[0];
                assert_eq!(remediation["provider_id"], "anthropic");
                assert_eq!(remediation["remediation"], "/login anthropic");
            } else {
                assert!(stdout.is_empty());
            }
            let stderr = stderr.lock().expect("stderr capture").clone();
            assert!(stderr.contains("credential needed"), "{stderr}");
            assert!(stderr.contains("/login anthropic"), "{stderr}");
        }
        assert!(session_blocker.is_file());
    }

    #[test]
    fn rpc_auth_failure_uses_production_core_after_ready() {
        use opi_ai::provider::ProviderError;
        use opi_ai::test_support::{MockProvider, MockResponse};
        use opi_coding_agent::rpc::RpcCommand;
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[("OPI_SESSIONS_DIR", session_blocker.as_os_str())]);
        let cli = Cli::parse_from(["opi", "--rpc"]);
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
        let (output, stdout, stderr) = CommandOutput::capturing();
        let config = keychain_config();

        let (exit_code, emitted) =
            tokio::runtime::Runtime::new()
                .expect("runtime")
                .block_on(async {
                    let run = run_rpc_core(
                        &cli,
                        &config,
                        None,
                        None,
                        opi_coding_agent::policy::ToolSelection::Default,
                        opi_coding_agent::project_trust::TrustDecision::Trusted,
                        workspace_dir.path().to_path_buf(),
                        user_config_dir.path().to_path_buf(),
                        empty_backend_factory(),
                        Some(Box::new(MockProvider::new_with_errors(
                            "anthropic",
                            vec![MockResponse::Error(ProviderError::CredentialNeeded {
                                provider_id: "anthropic".into(),
                            })],
                        ))),
                        output,
                        RpcTransport::Channels {
                            command_rx,
                            output_tx,
                        },
                    );
                    let drive = async move {
                        let mut emitted = Vec::new();
                        let ready = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            output_rx.recv(),
                        )
                        .await
                        .expect("rpc_ready timeout")
                        .expect("rpc_ready");
                        assert_eq!(ready["type"], "rpc_ready");
                        emitted.push(ready);
                        command_tx
                            .send(RpcCommand::prompt {
                                id: Some("auth-prompt".into()),
                                message: "hello".into(),
                            })
                            .expect("queue prompt");
                        loop {
                            let line = tokio::time::timeout(
                                std::time::Duration::from_secs(2),
                                output_rx.recv(),
                            )
                            .await
                            .unwrap_or_else(|_| {
                                panic!("credential event timeout; emitted={emitted:?}")
                            })
                            .expect("credential event");
                            let credential_needed = line["type"] == "CredentialNeeded";
                            emitted.push(line);
                            if credential_needed {
                                break;
                            }
                        }
                        command_tx
                            .send(RpcCommand::quit {
                                id: Some("quit-after-auth".into()),
                            })
                            .expect("queue quit");
                        tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            while let Some(line) = output_rx.recv().await {
                                emitted.push(line);
                            }
                        })
                        .await
                        .expect("RPC output channel closes after quit");
                        emitted
                    };
                    tokio::join!(run, drive)
                });

        assert_eq!(exit_code, ExitCode::Success as i32);
        let remediation_events: Vec<_> = emitted
            .iter()
            .filter(|line| line["type"] == "CredentialNeeded")
            .collect();
        assert_eq!(
            remediation_events.len(),
            1,
            "expected exactly one typed stream-time RPC remediation"
        );
        let remediation = remediation_events[0];
        assert_eq!(remediation["provider_id"], "anthropic");
        assert_eq!(remediation["remediation"], "/login anthropic");
        assert!(stdout.lock().expect("stdout capture").is_empty());
        assert!(stderr.lock().expect("stderr capture").is_empty());
        assert!(session_blocker.is_file());
    }

    #[test]
    fn retired_subscription_defaults_are_config_errors_in_noninteractive_and_rpc_modes() {
        assert_retired_default_config_error("github-copilot", "gpt-4.1");
        assert_retired_default_config_error("github-copilot", "claude-opus-5");
        for model in ["gpt-5.3-codex-spark", "gpt-5.4", "gpt-5.4-mini", "gpt-5.5"] {
            assert_retired_default_config_error("openai-codex", model);
        }
    }

    #[test]
    fn retired_openai_defaults_are_config_errors_in_noninteractive_and_rpc_modes() {
        for provider in ["openai", "openai-responses"] {
            for model in [
                "gpt-5.2-chat-latest",
                "gpt-5.3-chat-latest",
                "gpt-realtime-2.1",
                "gpt-4",
            ] {
                assert_retired_default_config_error(provider, model);
            }
        }
    }

    #[test]
    fn retired_azure_defaults_are_config_errors_in_noninteractive_and_rpc_modes() {
        for model in [
            "gpt-5.2-chat-latest",
            "gpt-5.3-chat-latest",
            "gpt-realtime-2.1",
            "gpt-4",
        ] {
            assert_retired_default_config_error("azure", model);
        }
    }

    #[test]
    fn retired_google_defaults_are_config_errors_in_noninteractive_and_rpc_modes() {
        for model in [
            "gemini-2.0-flash",
            "gemini-3.1-flash-lite-image",
            "gemini-3.1-flash-live-preview",
            "gemini-3.1-flash-lite-preview",
        ] {
            assert_retired_default_config_error("google", model);
        }
    }

    #[test]
    fn retired_vertex_default_is_a_config_error_in_noninteractive_and_rpc_modes() {
        assert_retired_default_config_error("google-vertex", "gemini-3.1-flash-lite-image");
    }

    fn assert_retired_default_config_error(provider: &str, model: &str) {
        use opi_coding_agent::policy::ToolSelection;
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let session_blocker = session_blocker(&sessions);
        let _env = ProviderEnvGuard::scoped(&[("OPI_SESSIONS_DIR", session_blocker.as_os_str())]);
        let mut config = OpiConfig::default();
        config.defaults.model = format!("{provider}:{model}");
        let diagnostic = format!("unknown model '{model}' for provider '{provider}'");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (output, stdout, stderr) = CommandOutput::capturing();
        let exit = runtime.block_on(run_non_interactive_core(
            &Cli::parse_from(["opi", "--json"]),
            &config,
            "hello",
            None,
            None,
            ToolSelection::Default,
            opi_coding_agent::project_trust::TrustDecision::Trusted,
            workspace.path().to_path_buf(),
            config_dir.path().to_path_buf(),
            empty_backend_factory(),
            None,
            output,
            |_| panic!("a retired model cannot start a turn"),
        ));
        assert_eq!(exit, ExitCode::ConfigError as i32);
        assert!(stdout.lock().unwrap().is_empty());
        assert!(stderr.lock().unwrap().contains(&diagnostic));

        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(command_tx);
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
        let (output, stdout, stderr) = CommandOutput::capturing();
        let exit = runtime.block_on(run_rpc_core(
            &Cli::parse_from(["opi", "--rpc"]),
            &config,
            None,
            None,
            ToolSelection::Default,
            opi_coding_agent::project_trust::TrustDecision::Trusted,
            workspace.path().to_path_buf(),
            config_dir.path().to_path_buf(),
            empty_backend_factory(),
            None,
            output,
            RpcTransport::Channels {
                command_rx,
                output_tx,
            },
        ));
        assert_eq!(exit, ExitCode::ConfigError as i32);
        assert!(stdout.lock().unwrap().is_empty());
        assert!(output_rx.try_recv().is_err());
        assert!(stderr.lock().unwrap().contains(&diagnostic));
        assert!(session_blocker.is_file());
    }

    #[test]
    fn malformed_startup_errors_are_captured_and_redacted_through_both_cores() {
        use opi_ai::test_support::{MockProvider, text_response};
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[
            (
                FIX_I_FALLBACK_ENV,
                std::ffi::OsStr::new(FIX_I_FALLBACK_CANARY),
            ),
            ("OPI_SESSIONS_DIR", session_blocker.as_os_str()),
        ]);
        let config = malformed_keychain_config();

        let cli = Cli::parse_from(["opi", "--json"]);
        let observed = Arc::new(AtomicBool::new(false));
        let observed_result = Arc::clone(&observed);
        let (output, stdout, stderr) = CommandOutput::capturing();
        let noninteractive_exit =
            tokio::runtime::Runtime::new()
                .expect("runtime")
                .block_on(run_non_interactive_core(
                    &cli,
                    &config,
                    "hello",
                    None,
                    None,
                    opi_coding_agent::policy::ToolSelection::Default,
                    opi_coding_agent::project_trust::TrustDecision::Trusted,
                    workspace_dir.path().to_path_buf(),
                    user_config_dir.path().to_path_buf(),
                    malformed_backend_factory(),
                    Some(Box::new(MockProvider::new(
                        "anthropic",
                        vec![text_response("must not run")],
                    ))),
                    output,
                    move |_| observed_result.store(true, Ordering::SeqCst),
                ));
        assert_eq!(noninteractive_exit, ExitCode::ConfigError as i32);
        assert!(!observed.load(Ordering::SeqCst));
        assert!(stdout.lock().expect("stdout capture").is_empty());
        let diagnostic = stderr.lock().expect("stderr capture").clone();
        assert!(diagnostic.starts_with("opi: "), "{diagnostic}");
        assert!(
            diagnostic.contains(FIX_I_REDACTED_MALFORMED_DIAGNOSTIC),
            "unexpected non-interactive classification: {diagnostic}"
        );
        for canary in [FIX_I_STORED_CANARY, FIX_I_FALLBACK_CANARY] {
            assert!(
                !diagnostic.contains(canary),
                "leaked {canary}: {diagnostic}"
            );
        }

        let cli = Cli::parse_from(["opi", "--rpc"]);
        let (_command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
        let (output, stdout, stderr) = CommandOutput::capturing();
        let rpc_exit = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_rpc_core(
                &cli,
                &config,
                None,
                None,
                opi_coding_agent::policy::ToolSelection::Default,
                opi_coding_agent::project_trust::TrustDecision::Trusted,
                workspace_dir.path().to_path_buf(),
                user_config_dir.path().to_path_buf(),
                malformed_backend_factory(),
                Some(Box::new(MockProvider::new(
                    "anthropic",
                    vec![text_response("must not run")],
                ))),
                output,
                RpcTransport::Channels {
                    command_rx,
                    output_tx,
                },
            ));
        assert_eq!(rpc_exit, ExitCode::ConfigError as i32);
        assert!(
            output_rx.try_recv().is_err(),
            "rpc_ready must not be emitted"
        );
        assert!(stdout.lock().expect("stdout capture").is_empty());
        let diagnostic = stderr.lock().expect("stderr capture").clone();
        assert!(diagnostic.starts_with("opi: "), "{diagnostic}");
        assert!(
            diagnostic.contains(FIX_I_REDACTED_MALFORMED_DIAGNOSTIC),
            "unexpected RPC classification: {diagnostic}"
        );
        for canary in [FIX_I_STORED_CANARY, FIX_I_FALLBACK_CANARY] {
            assert!(
                !diagnostic.contains(canary),
                "leaked {canary}: {diagnostic}"
            );
        }
        assert!(session_blocker.is_file());
    }

    #[test]
    fn rpc_production_core_preserves_ready_correlation_and_installed_packages() {
        use opi_ai::test_support::MockProvider;
        use opi_coding_agent::package_resolver::local_lock_entry;
        use opi_coding_agent::package_store::{PackageDeclaration, PackageStore};
        use opi_coding_agent::rpc::RpcCommand;
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[("OPI_SESSIONS_DIR", session_blocker.as_os_str())]);

        let package_dir = workspace_dir.path().join("vendor").join("rpc-suite");
        std::fs::create_dir_all(&package_dir).expect("package dir");
        std::fs::write(
            package_dir.join("package.toml"),
            "name = \"rpc-suite\"\ndescription = \"RPC suite\"\nversion = \"0.1.0\"\n",
        )
        .expect("package manifest");
        let store = PackageStore::project(workspace_dir.path().to_path_buf());
        store
            .write_declarations(&[PackageDeclaration {
                source: "./vendor/rpc-suite".into(),
                filters: Default::default(),
            }])
            .expect("package declarations");
        store
            .write_lock(
                &[local_lock_entry("./vendor/rpc-suite".into(), &package_dir)
                    .expect("package lock entry")],
            )
            .expect("package lock");

        let cli = Cli::parse_from(["opi", "--rpc"]);
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        command_tx
            .send(RpcCommand::session_info {
                id: Some("session-1".into()),
            })
            .expect("queue first session_info");
        command_tx
            .send(RpcCommand::session_info {
                id: Some("session-2".into()),
            })
            .expect("queue second session_info");
        command_tx
            .send(RpcCommand::quit {
                id: Some("quit-1".into()),
            })
            .expect("queue quit");
        drop(command_tx);
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();

        let exit_code = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_rpc_core(
                &cli,
                &keychain_config(),
                None,
                None,
                opi_coding_agent::policy::ToolSelection::Default,
                opi_coding_agent::project_trust::TrustDecision::Trusted,
                workspace_dir.path().to_path_buf(),
                user_config_dir.path().to_path_buf(),
                configured_backend_factory(),
                Some(Box::new(MockProvider::new("anthropic", Vec::new()))),
                CommandOutput::discard(),
                RpcTransport::Channels {
                    command_rx,
                    output_tx,
                },
            ));

        assert_eq!(exit_code, ExitCode::Success as i32);
        let output: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
        assert_eq!(output[0]["type"], "rpc_ready", "{output:?}");
        for id in ["session-1", "session-2"] {
            let response = output
                .iter()
                .find(|line| line["type"] == "response" && line["id"] == id)
                .unwrap_or_else(|| panic!("missing correlated response {id}: {output:?}"));
            assert_eq!(response["success"], true);
            assert!(
                response["data"]["resources"]["packages"]
                    .as_array()
                    .is_some_and(|packages| packages.iter().any(|name| name == "rpc-suite")),
                "installed package missing from session_info: {response}"
            );
        }
        assert!(output.iter().any(|line| {
            line["type"] == "response"
                && line["command"] == "quit"
                && line["id"] == "quit-1"
                && line["success"] == true
        }));
        assert!(session_blocker.is_file());
    }

    #[test]
    fn provider_backend_fallback_reaches_noninteractive_startup_diagnostics_once() {
        use opi_ai::test_support::{MockProvider, text_response};
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[
            (FIX_G_API_KEY_ENV, std::ffi::OsStr::new(FIX_G_SECRET_CANARY)),
            ("OPI_SESSIONS_DIR", session_blocker.as_os_str()),
        ]);
        let config = backend_fallback_config();
        let cli = Cli::parse_from(["opi", "--json"]);
        let observed = Arc::new(AtomicBool::new(false));
        let observed_result = Arc::clone(&observed);

        let (output, stdout, _) = CommandOutput::capturing();

        let exit_code =
            tokio::runtime::Runtime::new()
                .expect("runtime")
                .block_on(run_non_interactive_core(
                    &cli,
                    &config,
                    "hello",
                    None,
                    None,
                    opi_coding_agent::policy::ToolSelection::Default,
                    opi_coding_agent::project_trust::TrustDecision::Trusted,
                    workspace_dir.path().to_path_buf(),
                    user_config_dir.path().to_path_buf(),
                    unavailable_backend_factory(),
                    Some(Box::new(MockProvider::new(
                        "anthropic",
                        vec![text_response("done")],
                    ))),
                    output,
                    move |result| {
                        observed_result.store(true, Ordering::SeqCst);
                        assert_eq!(result.exit_code, ExitCode::Success as i32);
                        assert!(result.stdout.is_empty());
                        let captured = stdout.lock().expect("streamed stdout");
                        let lines: Vec<serde_json::Value> = captured
                            .lines()
                            .map(|line| serde_json::from_str(line).expect("NDJSON line"))
                            .collect();
                        let startup: Vec<_> = lines
                            .iter()
                            .filter(|line| line["type"] == "StartupDiagnostics")
                            .collect();
                        assert_eq!(startup.len(), 1, "{lines:?}");
                        assert_single_backend_fallback(
                            startup[0]["diagnostics"]
                                .as_array()
                                .expect("startup diagnostics array"),
                        );
                    },
                ));

        assert_eq!(exit_code, ExitCode::Success as i32);
        assert!(observed.load(Ordering::SeqCst));
        assert!(
            session_blocker.is_file(),
            "session path must remain blocked"
        );
    }

    #[test]
    fn provider_backend_fallback_reaches_rpc_ready_once() {
        use opi_coding_agent::rpc::RpcCommand;
        use opi_coding_agent::runner::ExitCode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[
            (FIX_G_API_KEY_ENV, std::ffi::OsStr::new(FIX_G_SECRET_CANARY)),
            ("OPI_SESSIONS_DIR", session_blocker.as_os_str()),
        ]);
        let config = backend_fallback_config();
        let cli = Cli::parse_from(["opi", "--rpc"]);
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        command_tx
            .send(RpcCommand::quit { id: None })
            .expect("queue quit command");
        drop(command_tx);
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();

        let exit_code = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_rpc_core(
                &cli,
                &config,
                None,
                None,
                opi_coding_agent::policy::ToolSelection::Default,
                opi_coding_agent::project_trust::TrustDecision::Trusted,
                workspace_dir.path().to_path_buf(),
                user_config_dir.path().to_path_buf(),
                unavailable_backend_factory(),
                None,
                CommandOutput::discard(),
                RpcTransport::Channels {
                    command_rx,
                    output_tx,
                },
            ));

        assert_eq!(exit_code, ExitCode::Success as i32);
        let output: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
        let ready: Vec<_> = output
            .iter()
            .filter(|line| line["type"] == "rpc_ready")
            .collect();
        assert_eq!(ready.len(), 1, "{output:?}");
        assert_single_backend_fallback(
            ready[0]["startup_diagnostics"]
                .as_array()
                .expect("rpc_ready startup diagnostics array"),
        );
        assert!(
            session_blocker.is_file(),
            "session path must remain blocked"
        );
    }

    #[test]
    fn provider_backend_fallback_reaches_interactive_launcher_once() {
        use opi_agent::diagnostic::RedactionMode;

        let _env_lock = PROVIDER_ENV_LOCK.lock().expect("provider env lock");
        let workspace_dir = tempfile::tempdir().expect("workspace temp dir");
        let user_config_dir = tempfile::tempdir().expect("user config temp dir");
        let session_dir = tempfile::tempdir().expect("session temp dir");
        let session_blocker = session_blocker(&session_dir);
        let _env = ProviderEnvGuard::scoped(&[
            (FIX_G_API_KEY_ENV, std::ffi::OsStr::new(FIX_G_SECRET_CANARY)),
            ("OPI_SESSIONS_DIR", session_blocker.as_os_str()),
        ]);
        let config = backend_fallback_config();
        let cli = Cli::parse_from(["opi"]);
        let launch_count = Arc::new(AtomicUsize::new(0));
        let observed_launches = Arc::clone(&launch_count);

        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_interactive_core(
                &cli,
                &config,
                opi_coding_agent::project_trust::TrustDecision::Trusted,
                None,
                None,
                opi_coding_agent::policy::ToolSelection::Default,
                workspace_dir.path().to_path_buf(),
                user_config_dir.path().to_path_buf(),
                unavailable_backend_factory(),
                None,
                move |harness, _model, _theme_name, _keybindings| async move {
                    observed_launches.fetch_add(1, Ordering::SeqCst);
                    let diagnostics = harness
                        .resource_metadata()
                        .diagnostic_payloads(RedactionMode::Summary)
                        .into_iter()
                        .map(|diagnostic| {
                            serde_json::to_value(diagnostic).expect("diagnostic serializes")
                        })
                        .collect::<Vec<_>>();
                    assert_single_backend_fallback(&diagnostics);
                    Ok::<(), Box<dyn std::error::Error>>(())
                },
            ));

        assert_eq!(launch_count.load(Ordering::SeqCst), 1);
        assert!(
            session_blocker.is_file(),
            "session path must remain blocked"
        );
    }

    fn is_pre_provider_subprocess(file: &str, context: &str) -> bool {
        match file {
            "doctor_cli.rs" => context.contains(".args([\"doctor\", \"--scope\", \"bogus\"])"),
            "early_command_trust.rs" => context.contains(".args(args)"),
            "oauth_auth.rs" => context.contains(".arg(\"--help\")"),
            "package_cli.rs" => {
                context.starts_with("opi_command(opi:") || context.contains(".args([\"package\",")
            }
            "session_cli.rs" => {
                [
                    ".arg(\"--list-sessions\")",
                    ".arg(\"--delete-session\")",
                    ".arg(\"--export-session\")",
                ]
                .iter()
                .any(|flag| context.contains(flag))
                    || (context.contains(".arg(\"--resume\")")
                        && context.contains(".arg(\"nonexistent-session\")"))
            }
            "shell_completions.rs" => context.contains(".arg(\"--generate-completion\")"),
            _ => false,
        }
    }

    #[test]
    fn session_resume_classifier_rejects_provider_reaching_fixture() {
        let existing_resume = r#"std::process::Command::new(opi_binary())
            .arg("--resume")
            .arg("existing-session")
            .output()"#;
        assert!(!is_pre_provider_subprocess(
            "session_cli.rs",
            existing_resume
        ));
    }

    #[test]
    fn real_opi_subprocesses_are_early_exits_or_isolated_loopback() {
        let tests_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
        let allowed = [
            (
                "doctor_cli.rs",
                "std::process::Command::new(&bin)",
                1usize,
                "fn opi_bin()",
                1usize,
                1usize,
            ),
            (
                "early_command_trust.rs",
                "Command::new(env!(\"CARGO_BIN_EXE_opi\"))",
                1,
                "CARGO_BIN_EXE_opi",
                1,
                1,
            ),
            (
                "oauth_auth.rs",
                "std::process::Command::new(&binary)",
                1,
                "CARGO_BIN_EXE_opi",
                1,
                1,
            ),
            (
                // Execution-package lifecycle/remediation tests grew the count
                // to 20 (one `fn opi_command(` definition + 19 call sites);
                // all are `opi package ...` invocations handled before
                // provider construction, so they remain pre-provider early
                // exits and the per-site classifier below re-checks each one.
                "package_cli.rs",
                "opi_command(",
                20,
                "fn opi_binary()",
                1,
                5,
            ),
            (
                "session_cli.rs",
                "std::process::Command::new(opi_binary())",
                5,
                "fn opi_binary()",
                1,
                6,
            ),
            (
                "shell_completions.rs",
                "Command::new(bin)",
                4,
                "fn opi_bin()",
                1,
                4,
            ),
        ];
        let forbidden_markers = [
            "CARGO_BIN_EXE_opi",
            "opi_bin(",
            "opi_binary(",
            "opi_binary_path(",
            "Command::new(\"opi\")",
            "target/debug/opi",
        ];
        for mutation in [
            "let binary = opi_bin();",
            "let binary = opi_binary();",
            "let binary = opi_binary_path();",
        ] {
            assert!(
                forbidden_markers
                    .iter()
                    .any(|marker| mutation.contains(marker)),
                "generic opi-binary calls must remain classified: {mutation}"
            );
        }
        let mut failures = Vec::new();

        for entry in std::fs::read_dir(&tests_dir).expect("integration test directory") {
            let path = entry.expect("test entry").path();
            if path.extension().and_then(|value| value.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("integration test source");
            let file = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            // The streaming regression must exercise real stdout while a local
            // response is open. It is the only provider-capable CLI fixture:
            // an empty environment and explicit loopback-only synthetic auth
            // replace every ambient provider/configuration source.
            if file == "json_streaming_cli.rs" {
                for marker in [
                    "Command::new(env!(\"CARGO_BIN_EXE_opi\"))",
                    ".env_clear()",
                    "TcpListener::bind((\"127.0.0.1\", 0))",
                    "command.env(\"OPI_TEST_STREAM_KEY\", \"synthetic-loopback-only-key\")",
                    ".all(|parent| !parent.join(\".env\").exists())",
                ] {
                    if source.matches(marker).count() != 1 {
                        failures.push(format!(
                            "{file} must retain exactly one isolation marker `{marker}`"
                        ));
                    }
                }
                if source.matches("Command::new(").count() != 1 {
                    failures.push(format!("{file} must have only its isolated launch site"));
                }
                continue;
            }
            let Some((
                _,
                launch_marker,
                expected_count,
                binary_marker,
                expected_binary_markers,
                expected_commands,
            )) = allowed
                .iter()
                .find(|(allowed_file, ..)| *allowed_file == file)
            else {
                for marker in forbidden_markers {
                    if source.contains(marker) {
                        failures.push(format!(
                            "{} contains forbidden real-opi marker `{marker}`",
                            path.display()
                        ));
                    }
                }
                continue;
            };

            let count = source.matches(launch_marker).count();
            if count != *expected_count {
                failures.push(format!(
                    "{} expected {expected_count} `{launch_marker}` occurrences, found {count}",
                    path.display()
                ));
                continue;
            }
            let binary_marker_count = source.matches(binary_marker).count();
            if binary_marker_count != *expected_binary_markers {
                failures.push(format!(
                    "{} expected {expected_binary_markers} `{binary_marker}` occurrences, found {binary_marker_count}",
                    path.display()
                ));
            }
            let command_count = source.matches("Command::new(").count();
            if command_count != *expected_commands {
                failures.push(format!(
                    "{} expected {expected_commands} subprocess launch sites, found {command_count}",
                    path.display()
                ));
            }

            for (index, _) in source.match_indices(launch_marker) {
                let context = &source[index..(index + 500).min(source.len())];
                let early_exit = is_pre_provider_subprocess(file, context);
                if !early_exit {
                    failures.push(format!(
                        "{} has an unclassified `{launch_marker}` invocation",
                        path.display()
                    ));
                }
            }
        }

        for target in ["json_mode.rs", "non_interactive.rs", "rpc_jsonl.rs"] {
            let source =
                std::fs::read_to_string(tests_dir.join(target)).expect("target test source");
            let command_count = source.matches("Command::new(").count();
            if command_count != 0 {
                failures.push(format!(
                    "{target} must contain no subprocess launch sites, found {command_count}"
                ));
            }
            for marker in forbidden_markers {
                if source.contains(marker) {
                    failures.push(format!(
                        "{target} must not contain real-opi marker `{marker}`"
                    ));
                }
            }
        }

        assert!(
            failures.is_empty(),
            "real opi subprocesses must be proven early exits or isolated loopback:\n{}",
            failures.join("\n")
        );
    }
}

#[cfg(test)]
mod startup_model_validation_tests {
    //! Typed startup-model validation: a mistyped `--model`/config default
    //! must produce a diagnostic naming the provider or model, never reach
    //! harness construction (which resolves the startup route with an expect).

    use super::{effective_startup_models, validate_startup_model};
    use opi_ai::ModelCapabilities;
    use opi_ai::ModelInfo;
    use opi_ai::model_info::WireApi;
    use opi_ai::test_support::MockProvider;

    fn model(id: &str) -> ModelInfo {
        ModelInfo::new(
            id,
            id,
            WireApi::AnthropicMessages,
            ModelCapabilities::new(8_192, 1_024),
        )
    }

    fn provider(id: &str, models: &[&str]) -> Box<dyn opi_ai::provider::Provider> {
        Box::new(MockProvider::new_with_models(
            id,
            models.iter().map(|m| model(m)).collect(),
            Vec::new(),
        ))
    }

    fn resolver() -> std::sync::Arc<dyn opi_ai::auth::AuthResolver> {
        std::sync::Arc::new(opi_ai::auth::StaticAuthResolver::new(
            opi_ai::auth::AuthScheme::ApiKey,
            secrecy::SecretString::from("startup-validation-test"),
        ))
    }

    fn active(models: &[&str]) -> Box<dyn opi_ai::provider::Provider> {
        provider("alpha", models)
    }

    #[test]
    fn canonical_spec_on_active_provider_passes() {
        assert!(
            validate_startup_model(
                "alpha:alpha-model",
                &*active(&["alpha-model", "other"]),
                &[],
                &[]
            )
            .is_ok()
        );
    }

    #[test]
    fn canonical_spec_on_extra_route_passes() {
        let extra = vec![(provider("beta", &["beta-model"]), resolver())];
        assert!(
            validate_startup_model("beta:beta-model", &*active(&["alpha-model"]), &extra, &[])
                .is_ok()
        );
    }

    #[test]
    fn mistyped_model_id_is_a_typed_unknown_model_error() {
        let error = validate_startup_model(
            "alpha:not-a-real-model",
            &*active(&["alpha-model"]),
            &[],
            &[],
        )
        .unwrap_err();
        assert!(
            error.contains("unknown model 'not-a-real-model' for provider 'alpha'"),
            "got: {error}"
        );
    }

    #[test]
    fn unknown_provider_error_lists_dispatchable_providers() {
        let extra = vec![(provider("beta", &["beta-model"]), resolver())];
        let error =
            validate_startup_model("gamma:gamma-model", &*active(&["alpha-model"]), &extra, &[])
                .unwrap_err();
        assert!(
            error.contains("unknown provider 'gamma'") && error.contains("alpha, beta"),
            "got: {error}"
        );
    }

    #[test]
    fn malformed_spec_is_a_typed_parse_error() {
        let error =
            validate_startup_model("alpha:", &*active(&["alpha-model"]), &[], &[]).unwrap_err();
        assert!(error.contains("invalid startup model"), "got: {error}");
    }

    #[test]
    fn unique_bare_model_passes_and_ambiguous_bare_model_fails() {
        let extra = vec![(provider("beta", &["shared-model"]), resolver())];
        // Unique: only the active provider serves it.
        assert!(
            validate_startup_model("alpha-model", &*active(&["alpha-model"]), &[], &[]).is_ok()
        );
        // Ambiguous across two dispatchable providers.
        let error =
            validate_startup_model("shared-model", &*active(&["shared-model"]), &extra, &[])
                .unwrap_err();
        assert!(
            error.contains("ambiguous") && error.contains("alpha") && error.contains("beta"),
            "got: {error}"
        );
        // Missing everywhere.
        let error =
            validate_startup_model("no-such-model", &*active(&["alpha-model"]), &extra, &[])
                .unwrap_err();
        assert!(
            error.contains("matches no model") && error.contains("alpha, beta"),
            "got: {error}"
        );
    }

    #[test]
    fn extension_overrides_extend_the_effective_catalog() {
        let overrides = vec![("alpha".to_owned(), model("extension-model"))];
        assert!(
            validate_startup_model(
                "alpha:extension-model",
                &*active(&["alpha-model"]),
                &[],
                &overrides
            )
            .is_ok()
        );
        assert!(
            validate_startup_model(
                "alpha:extension-model",
                &*active(&["alpha-model"]),
                &[],
                &[]
            )
            .is_err()
        );
        // The effective-catalog helper applies overrides only to the targeted
        // provider.
        let models = effective_startup_models(&*active(&["alpha-model"]), &overrides);
        assert!(models.contains(&"extension-model".to_owned()));
        assert!(models.contains(&"alpha-model".to_owned()));
    }
}
