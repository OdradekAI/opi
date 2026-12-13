//! JSON mode contract tests (task 2.14).
//!
//! DoD: "one AgentSessionEvent JSON object per line to stdout,
//!       schema version field, contract tests for framing"
//!
//! The `session_summary` line is the `AgentSessionEvent::SessionSummary`
//! variant (renamed for wire compatibility); all stdout lines after the
//! header round-trip through `AgentSessionEvent`.

mod common;

use opi_agent::session::{SessionHeader, SessionWriter};
use opi_agent::session_event::AgentSessionEvent;
use opi_ai::provider::{Provider, ProviderError, ProviderErrorSummary};
use opi_ai::test_support::{self, MockProvider, MockResponse};
use opi_coding_agent::config::{ExecutionStrategy, OpiConfig, PermissionDecision};
use opi_coding_agent::harness::ResumeInfo;
use opi_coding_agent::policy::ToolSelection;
use opi_coding_agent::runner::{ExitCode, NDJSON_SCHEMA_VERSION, NonInteractiveRunner};
use opi_coding_agent::runtime_packages::RuntimePackageStartup;

/// Parse NDJSON output into individual JSON values, one per line.
fn parse_ndjson(output: &str) -> Vec<serde_json::Value> {
    output
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("invalid JSON: {line}")))
        .collect()
}

#[derive(Clone, Default)]
struct StreamingCapture(std::sync::Arc<std::sync::Mutex<(Vec<u8>, usize)>>);

impl std::io::Write for StreamingCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().unwrap().1 += 1;
        Ok(())
    }
}

#[tokio::test]
async fn json_stream_writer_flushes_every_line_and_does_not_retain_previous_runs() {
    let session_dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(
        "mock",
        vec![
            test_support::text_response("first"),
            test_support::text_response("second"),
        ],
    );
    let mut runner =
        runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None);
    let first = StreamingCapture::default();
    let result = runner.run_json_to("one", first.clone()).await;
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert!(
        result.stdout.is_empty(),
        "streamed bytes must not accumulate in the result"
    );
    let original = first.0.lock().unwrap().0.clone();
    let second = StreamingCapture::default();
    let result = runner
        .run_json_with_content_to(
            vec![opi_ai::message::InputContent::Text { text: "two".into() }],
            second.clone(),
        )
        .await;
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert_eq!(
        first.0.lock().unwrap().0,
        original,
        "an old sink must be detached"
    );
    for capture in [first, second] {
        let (bytes, flushes) = &*capture.0.lock().unwrap();
        let lines = parse_ndjson(std::str::from_utf8(bytes).unwrap());
        assert_eq!(*flushes, lines.len());
        assert_eq!(lines[0]["type"], "session_header");
        assert_eq!(lines[1]["type"], "StartupDiagnostics");
        assert_eq!(lines.last().unwrap()["type"], "session_summary");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line["event"]["type"] == "AgentEnd")
                .count(),
            1
        );
    }
}

struct FailingJsonWriter {
    fail_flush: bool,
}

struct FailAfterTool;

impl std::io::Write for FailAfterTool {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains("ToolExecutionEnd") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "private-late-output-error",
            ));
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn json_stream_failure_after_tool_cancels_before_provider_continuation() {
    let session_dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(
        "mock",
        vec![
            test_support::tool_call_response(
                "call1",
                "read",
                r#"{"path":"missing-stream-test.txt"}"#,
            ),
            test_support::text_response("must not continue"),
        ],
    );
    let calls = provider.call_log_handle();
    let mut runner =
        runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None);
    let result = runner.run_json_to("one", FailAfterTool).await;
    assert_eq!(
        result.exit_code,
        ExitCode::RuntimeFailure as i32,
        "{}",
        result.stderr
    );
    assert!(result.stderr.contains("BrokenPipe"));
    assert!(!result.stderr.contains("private-late-output-error"));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

struct PausedJsonWriter {
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl std::io::Write for PausedJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains("AgentStart") {
            self.started.send(()).unwrap();
            self.release.recv().unwrap();
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn json_stream_cancellation_does_not_join_a_blocked_writer() {
    let session_dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new("mock", vec![test_support::text_response("unused")]);
    let calls = provider.call_log_handle();
    let mut runner =
        runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None);
    let cancel = runner.cancel_token();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (returned_tx, returned_rx) = std::sync::mpsc::channel();
    let control = std::thread::spawn(move || {
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        cancel.cancel();
        // Always release the owned writer, even on a regression, so the test
        // demonstrates a failure without abandoning its blocked thread.
        let returned_before_release = returned_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok();
        release_tx.send(()).unwrap();
        returned_before_release
    });
    let result = runner
        .run_json_to(
            "one",
            PausedJsonWriter {
                started: started_tx,
                release: release_rx,
            },
        )
        .await;
    let _ = returned_tx.send(());
    assert!(
        control.join().unwrap(),
        "run waited for the blocked writer instead of cancellation"
    );
    assert_eq!(
        result.exit_code,
        ExitCode::Interrupted as i32,
        "{}",
        result.stderr
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn json_stream_slow_writer_backpressures_without_dropping_or_failing() {
    let session_dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new("mock", vec![test_support::text_response("done")]);
    let calls = provider.call_log_handle();
    let mut runner =
        runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let control = std::thread::spawn(move || {
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let dispatched_while_blocked = calls.lock().unwrap().len();
        release_tx.send(()).unwrap();
        dispatched_while_blocked
    });
    let result = runner
        .run_json_to(
            "one",
            PausedJsonWriter {
                started: started_tx,
                release: release_rx,
            },
        )
        .await;
    assert_eq!(
        control.join().unwrap(),
        0,
        "provider must wait for the preceding event to flush"
    );
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
}

impl std::io::Write for FailingJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.fail_flush {
            Ok(bytes.len())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "private-io-error-canary",
            ))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "private-io-error-canary",
        ))
    }
}

#[tokio::test]
async fn json_stream_write_or_flush_failure_prevents_dispatch_without_exposing_io_text() {
    for fail_flush in [false, true] {
        let session_dir = tempfile::tempdir().unwrap();
        let provider = MockProvider::new("mock", vec![test_support::text_response("must not run")]);
        let calls = provider.call_log_handle();
        let mut runner =
            runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None);
        let result = runner
            .run_json_to("one", FailingJsonWriter { fail_flush })
            .await;
        assert_eq!(result.exit_code, ExitCode::RuntimeFailure as i32);
        assert!(result.stderr.contains("JSON output"), "{}", result.stderr);
        assert!(!result.stderr.contains("private-io-error-canary"));
        assert!(calls.lock().unwrap().is_empty());
        assert!(result.stdout.is_empty());
    }
}

fn runner_with_isolated_session(
    provider: Box<dyn Provider>,
    model: &str,
    session_dir: &tempfile::TempDir,
    runtime_startup: Option<RuntimePackageStartup>,
) -> NonInteractiveRunner {
    let workspace = std::env::current_dir().expect("workspace cwd");
    let session_id = "json-mode-summary".to_owned();
    let session_path = session_dir.path().join(format!("{session_id}.jsonl"));
    let header = SessionHeader::new_for_test(
        session_id.clone(),
        "2026-07-14T00:00:00Z".into(),
        workspace.display().to_string(),
        None,
    );
    SessionWriter::create(&session_path, header).expect("create isolated session");
    let resume = ResumeInfo {
        path: session_path,
        session_id,
        entries: Vec::new(),
        original_cwd: workspace.clone(),
        diagnostics: Vec::new(),
        recorded_model: None,
        recorded_thinking: None,
    };

    match runtime_startup {
        Some(startup) => NonInteractiveRunner::new_with_resume_and_runtime_packages(
            provider,
            model.into(),
            OpiConfig::default(),
            workspace,
            false,
            None,
            Vec::new(),
            Some(resume),
            ToolSelection::Default,
            startup,
            None,
            Vec::new(),
        ),
        None => NonInteractiveRunner::new_with_resume(
            provider,
            model.into(),
            OpiConfig::default(),
            workspace,
            false,
            None,
            Vec::new(),
            Some(resume),
            ToolSelection::Default,
            opi_coding_agent::project_trust::TrustDecision::Trusted,
        ),
    }
    .expect("isolated non-interactive runner")
}

/// Phase 11.8 D2 wire-compat: a `ToolExecutionEnd` with empty diagnostics omits
/// the `diagnostics` key (`skip_serializing_if`), an old payload without the
/// field round-trips back via `#[serde(default)]`, and populated diagnostics
/// serialize as `{code,message,context}` entries.
#[test]
fn tool_execution_end_diagnostics_field_is_wire_compat() {
    use opi_agent::event::AgentEvent;
    use opi_agent::tool::ToolDiagnostic;

    // Empty diagnostics: the key is omitted on the wire.
    let with_empty = AgentEvent::ToolExecutionEnd {
        tool_call_id: "c1".into(),
        tool_name: "read".into(),
        result: serde_json::json!([]),
        details: None,
        is_error: false,
        truncated: false,
        diagnostics: Vec::new(),
    };
    let json = serde_json::to_string(&with_empty).expect("serializes");
    assert!(
        !json.contains("\"diagnostics\""),
        "empty diagnostics must be omitted (skip_serializing_if): {json}"
    );

    // Old payload (no diagnostics field) deserializes via #[serde(default)].
    let old = r#"{"type":"ToolExecutionEnd","tool_call_id":"c2","tool_name":"read","result":[],"details":null,"is_error":false,"truncated":false}"#;
    let back: AgentEvent = serde_json::from_str(old).expect("old payload round-trips");
    match back {
        AgentEvent::ToolExecutionEnd { diagnostics, .. } => {
            assert!(diagnostics.is_empty(), "defaults empty for old payload");
        }
        other => panic!("expected ToolExecutionEnd, got {other:?}"),
    }

    // Populated diagnostics serialize as an array of {code,message,context}.
    let with_diag = AgentEvent::ToolExecutionEnd {
        tool_call_id: "c3".into(),
        tool_name: "bash".into(),
        result: serde_json::json!([]),
        details: None,
        is_error: true,
        truncated: false,
        diagnostics: vec![ToolDiagnostic {
            code: "tool_execution_failed".into(),
            message: "command exited non-zero".into(),
            context: serde_json::json!({ "exit_code": 1 }),
        }],
    };
    let v: serde_json::Value = serde_json::to_value(&with_diag).expect("serializes");
    assert_eq!(v["diagnostics"][0]["code"], "tool_execution_failed");
    assert_eq!(v["diagnostics"][0]["context"]["exit_code"], 1);
}

// ---------------------------------------------------------------------------
// SC16-14 cross-surface: a stable execution-failure code reaches the NDJSON wire
// ---------------------------------------------------------------------------

/// Headless fixed-local `ask` is refused while the harness is built, without a
/// prompt. NDJSON carries the stable `permission_required` startup diagnostic
/// with its headless-specific remediation intact (bash omitted, no fallback).
#[tokio::test]
async fn ndjson_refuses_local_ask_at_startup_without_prompt() {
    let response = test_support::text_response("hi");
    let provider = MockProvider::new("mock", vec![response]);
    let call_log = provider.call_log_handle();
    let mut config = OpiConfig::default();
    config.execution.strategy = ExecutionStrategy::Fixed;
    config.execution.backend = "local".into();
    config
        .execution
        .permissions
        .insert("local".into(), PermissionDecision::Ask);
    // The runner resolves this refusal synchronously during construction. The
    // isolated config dir makes the result independent of host package state.
    let _env_guard = common::empty_user_config_dir();
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        config,
        std::env::current_dir().unwrap(),
        true,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );
    // The guard stays held through the run: the redirected config dir (and
    // its tempdir) must remain alive for the session-persist step.
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), runner.run_json("hello"))
        .await
        .expect("headless local ask must not wait for a permission prompt");
    assert_eq!(result.exit_code, ExitCode::Success as i32);
    let calls = call_log.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let advertised = opi_ai::transcript::get_current_tools(calls[0].context.messages());
    assert!(
        advertised.iter().all(|tool| tool.name != "bash"),
        "headless ask must omit bash instead of falling back to local: {:?}",
        advertised
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );

    let lines = parse_ndjson(&result.stdout);
    let startup = lines
        .iter()
        .find(|line| line["type"] == "StartupDiagnostics")
        .expect("a StartupDiagnostics line must be emitted");
    let diags = startup["diagnostics"]
        .as_array()
        .expect("startup diagnostics array");
    let permission_required = diags
        .iter()
        .find(|d| d["details"]["code"] == "permission_required");
    assert!(
        permission_required.is_some(),
        "the stable permission_required code must surface in NDJSON startup diagnostics: {startup}"
    );
    let diagnostic = permission_required.expect("found");
    let remediation = diagnostic["details"]["remediation"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !remediation.is_empty(),
        "remediation text must ride along and be actionable: {diagnostic}"
    );
    assert!(
        remediation.contains("cannot be granted non-interactively")
            && remediation.contains("run interactively"),
        "remediation must carry the headless-specific actionable fragment: {remediation}"
    );
}

// ---------------------------------------------------------------------------
// Schema version header
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_schema_version_header() {
    // Session persistence resolves under HOME: hold the env-isolation guard
    // for the whole test (the static mutex also serializes these runs — a
    // concurrently dropped guard deletes the redirected dir mid-persist).
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("hi");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("hello").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let lines = parse_ndjson(&result.stdout);
    assert!(!lines.is_empty(), "should have at least a header line");

    let header = &lines[0];
    assert_eq!(header["type"], "session_header");
    assert_eq!(header["schema_version"], NDJSON_SCHEMA_VERSION);
}

// ---------------------------------------------------------------------------
// Each line is valid JSON with a type field
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_each_line_valid_json_with_type() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("hello world");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let lines = parse_ndjson(&result.stdout);
    assert!(lines.len() > 1, "should have header + at least one event");

    for (i, line) in lines.iter().enumerate() {
        assert!(
            line.get("type").is_some(),
            "line {i} missing 'type' field: {line}"
        );
    }
}

// ---------------------------------------------------------------------------
// Agent events are wrapped in AgentSessionEvent::Agent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_agent_events_emitted() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("response text");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("prompt").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let lines = parse_ndjson(&result.stdout);

    // After header, all lines should be valid AgentSessionEvent::Agent
    let agent_events: Vec<_> = lines[1..].iter().filter(|v| v["type"] == "Agent").collect();
    assert!(
        !agent_events.is_empty(),
        "should have at least one Agent event"
    );
}

// ---------------------------------------------------------------------------
// AgentSessionEvent round-trip deserialization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_events_deserialize_as_session_events() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("hello");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    // Every line after the schema header should deserialize as an
    // AgentSessionEvent. The wire contract is "one AgentSessionEvent per line",
    // so the session_summary line is now part of the union — no special-casing.
    for line in result.stdout.lines().skip(1) {
        if line.is_empty() {
            continue;
        }
        let parsed: Result<AgentSessionEvent, _> = serde_json::from_str(line);
        assert!(
            parsed.is_ok(),
            "failed to deserialize as AgentSessionEvent: {line}: {:?}",
            parsed.err(),
        );
    }
}

// ---------------------------------------------------------------------------
// NDJSON framing: no blank lines between events
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_no_blank_lines() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("ok");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;

    for (i, line) in result.stdout.lines().enumerate() {
        assert!(
            !line.trim().is_empty(),
            "line {i} is blank — NDJSON framing violation"
        );
    }
}

// ---------------------------------------------------------------------------
// Provider error still emits events with proper exit code
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_provider_error_exit_code() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::error_response("rate limited");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;

    assert_eq!(
        result.exit_code,
        ExitCode::ProviderFailure as i32,
        "should exit 4 on provider error"
    );
    // Error info goes to stderr, not stdout. An in-band stream error terminal
    // fails the run with the typed stream-failure diagnostic (the raw
    // error-class text from the provider stays redacted).
    assert!(
        result.stderr.contains("provider stream failed"),
        "stderr should contain a redacted provider error class: {:?}",
        result.stderr
    );
    // Still should have header even on error
    let lines = parse_ndjson(&result.stdout);
    assert_eq!(lines[0]["type"], "session_header");
}

#[tokio::test]
async fn json_mode_provider_error_stderr_is_redacted() {
    let _env_guard = common::empty_user_config_dir();

    let secret = "sk-proj-1234567890abcdefghijklmnopqrstuv";
    let provider = MockProvider::new_with_errors(
        "mock",
        vec![MockResponse::Error(ProviderError::RequestFailed(
            ProviderErrorSummary::from_untrusted(format!(
                "HTTP 500: body contained {secret} at C:\\Users\\alice\\.config\\opi\\config.toml"
            )),
        ))],
    );
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;

    assert_eq!(result.exit_code, ExitCode::ProviderFailure as i32);
    assert!(
        !result.stderr.contains(secret),
        "stderr leaked provider secret: {}",
        result.stderr
    );
    assert!(
        !result.stderr.contains("alice"),
        "stderr leaked absolute path user component: {}",
        result.stderr
    );
    assert!(
        result.stderr.contains("provider request failed"),
        "stderr should retain a useful static error class: {}",
        result.stderr
    );
}

#[tokio::test]
async fn json_mode_credential_needed_emits_typed_remediation_without_prompt() {
    let _env_guard = common::empty_user_config_dir();

    let provider = MockProvider::new_with_errors(
        "anthropic",
        vec![MockResponse::Error(ProviderError::CredentialNeeded {
            provider_id: "anthropic".into(),
        })],
    );
    let call_log = provider.call_log_handle();
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "anthropic:mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), runner.run_json("hello"))
        .await
        .expect("JSON credential remediation must not prompt or block");

    assert_eq!(result.exit_code, ExitCode::AuthFailure as i32);
    let lines = parse_ndjson(&result.stdout);
    assert_eq!(lines[0]["schema_version"], NDJSON_SCHEMA_VERSION);
    let raw_remediations: Vec<_> = result
        .stdout
        .lines()
        .filter(|line| line.contains("\"type\":\"CredentialNeeded\""))
        .collect();
    assert_eq!(
        raw_remediations.len(),
        1,
        "expected exactly one raw CredentialNeeded remediation line"
    );
    println!("{}", raw_remediations[0]);
    let remediation_events: Vec<_> = lines
        .iter()
        .filter(|line| line["type"] == "CredentialNeeded")
        .collect();
    assert_eq!(
        remediation_events.len(),
        1,
        "expected exactly one typed CredentialNeeded remediation record"
    );
    let remediation = remediation_events[0];
    let typed: AgentSessionEvent = serde_json::from_value(remediation.clone())
        .expect("credential remediation remains inside AgentSessionEvent");
    match typed {
        AgentSessionEvent::CredentialNeeded {
            provider_id,
            remediation,
            diagnostic,
        } => {
            assert_eq!(provider_id, "anthropic");
            assert_eq!(remediation, "/login anthropic");
            assert_eq!(diagnostic.code, "provider_credential_needed");
        }
        other => panic!("unexpected remediation event: {other:?}"),
    }
    assert_eq!(call_log.lock().unwrap().len(), 1, "no automatic retry");
}

#[tokio::test]
async fn json_mode_account_id_missing_emits_typed_remediation_without_prompt() {
    let _env_guard = common::empty_user_config_dir();

    // C-3.2: an AccountIdMissing auth failure (e.g. a Codex token lacking
    // chatgpt_account_id) must surface in JSON mode as a typed /login
    // remediation with an AuthFailure exit code, not a generic provider error.
    let provider = MockProvider::new_with_errors(
        "openai-codex",
        vec![MockResponse::Error(ProviderError::AccountIdMissing {
            provider_id: "openai-codex".into(),
        })],
    );
    let call_log = provider.call_log_handle();
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "openai-codex:mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), runner.run_json("hello"))
        .await
        .expect("JSON account-id-missing remediation must not prompt or block");

    assert_eq!(result.exit_code, ExitCode::AuthFailure as i32);
    let lines = parse_ndjson(&result.stdout);
    assert_eq!(lines[0]["schema_version"], NDJSON_SCHEMA_VERSION);
    let raw_remediations: Vec<_> = result
        .stdout
        .lines()
        .filter(|line| line.contains("\"type\":\"CredentialNeeded\""))
        .collect();
    assert_eq!(
        raw_remediations.len(),
        1,
        "expected exactly one raw CredentialNeeded remediation line"
    );
    let remediation_events: Vec<_> = lines
        .iter()
        .filter(|line| line["type"] == "CredentialNeeded")
        .collect();
    assert_eq!(
        remediation_events.len(),
        1,
        "expected exactly one typed CredentialNeeded remediation record"
    );
    let remediation = remediation_events[0];
    let typed: AgentSessionEvent = serde_json::from_value(remediation.clone())
        .expect("credential remediation remains inside AgentSessionEvent");
    match typed {
        AgentSessionEvent::CredentialNeeded {
            provider_id,
            remediation,
            diagnostic,
        } => {
            assert_eq!(provider_id, "openai-codex");
            assert_eq!(remediation, "/login openai-codex");
            assert_eq!(diagnostic.code, "provider_auth_failed");
        }
        other => panic!("unexpected remediation event: {other:?}"),
    }
    assert_eq!(call_log.lock().unwrap().len(), 1, "no automatic retry");
}

/// Phase 12 task 12.2 — provider errors visible through the non-interactive
/// NDJSON public surface must not leak credentials. A retryable `Network`
/// error carrying a secret triggers an `AutoRetryStart` event whose
/// `error_message` is the provider-error string; the public emit boundary
/// (`AgentEvent::redacted_for_public`) must scrub it before it reaches stdout.
#[tokio::test]
async fn provider_errors_are_redacted() {
    let _env_guard = common::empty_user_config_dir();

    let secret = "sk-proj-1234567890abcdefghijklmnopqrstuv";
    // Retryable Network error carrying a secret -> AutoRetryStart before the
    // final failure. Default RetryConfig retries, so an AutoRetry event fires.
    let make_err = || {
        MockResponse::Error(ProviderError::Network(
            ProviderErrorSummary::from_untrusted(format!("conn reset; echoed key {secret}")),
        ))
    };
    let provider = MockProvider::new_with_errors(
        "mock",
        vec![
            make_err(),
            make_err(),
            make_err(),
            make_err(),
            make_err(),
            make_err(),
        ],
    );
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;

    assert_eq!(result.exit_code, ExitCode::ProviderFailure as i32);
    assert!(
        !result.stdout.contains(secret),
        "stdout NDJSON leaked provider secret via an AutoRetry event: {}",
        result.stdout
    );
    assert!(
        !result.stderr.contains(secret),
        "stderr leaked provider secret: {}",
        result.stderr
    );
}

// ---------------------------------------------------------------------------
// Tool call events emitted in JSON mode
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_tool_call_events() {
    let _env_guard = common::empty_user_config_dir();

    let first = test_support::tool_call_response(
        "tc-1",
        "read",
        r#"{"path":"Cargo.toml","offset":1,"limit":5}"#,
    );
    let second = test_support::text_response("file contents here");
    let provider = MockProvider::new("mock", vec![first, second]);

    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("Read Cargo.toml").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let lines = parse_ndjson(&result.stdout);
    // Should have tool execution events
    let tool_events: Vec<_> = lines[1..]
        .iter()
        .filter(|v| {
            let evt = &v["event"];
            evt.get("type")
                .map(|t| t.as_str().unwrap_or("").starts_with("ToolExecution"))
                .unwrap_or(false)
        })
        .collect();
    assert!(!tool_events.is_empty(), "should have tool execution events");
}

// ---------------------------------------------------------------------------
// Phase 11.4: write audit details cross the NDJSON output boundary.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn write_tool_result_carries_write_audit_details() {
    let _env_guard = common::empty_user_config_dir();

    let first = test_support::tool_call_response(
        "tc-write",
        "write",
        r#"{"path":"out.txt","content":"payload"}"#,
    );
    let second = test_support::text_response("done");
    let provider = MockProvider::new("mock", vec![first, second]);

    let workspace = std::env::temp_dir().join(format!("opi-write-json-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&workspace);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        workspace.clone(),
        true, // allow_mutating: write must be executable
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("Write out.txt").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let lines = parse_ndjson(&result.stdout);
    let end = lines
        .iter()
        .find(|v| v["event"]["type"] == "ToolExecutionEnd" && v["event"]["tool_name"] == "write")
        .expect("expected a write ToolExecutionEnd event in the NDJSON stream");

    assert_eq!(end["event"]["is_error"], false);
    assert_eq!(end["event"]["truncated"], false);
    let details = &end["event"]["details"];
    assert!(
        details.is_object(),
        "details must be an object, got: {details}"
    );
    assert_eq!(details["action"], "created");
    assert_eq!(details["bytes_written"], 7); // "payload" == 7 bytes

    let _ = std::fs::remove_file(workspace.join("out.txt"));
    let _ = std::fs::remove_dir_all(&workspace);
}

// ---------------------------------------------------------------------------
// run_json does not duplicate stdout text (no plain text mixed in)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_mode_stdout_is_only_ndjson() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("plain text response");
    let provider = MockProvider::new("mock", vec![response]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("test").await;

    // Every line should be valid JSON (not raw text)
    for (i, line) in result.stdout.lines().enumerate() {
        let parsed: Result<serde_json::Value, _> = serde_json::from_str(line);
        assert!(parsed.is_ok(), "line {i} is not valid JSON: {line}");
    }
}

#[tokio::test]
async fn json_mode_emits_session_summary_with_token_totals() {
    let _env_guard = common::empty_user_config_dir();

    let response = test_support::text_response("hi");
    // Phase 17.5: the harness dispatches via Models::prepare_call,
    // which strictly resolves the `provider:model` spec. Register the asserted
    // model under provider id "anthropic" so "anthropic:claude-sonnet-4" resolves
    // and the session summary records exactly that canonical spec.
    let provider = MockProvider::new_with_models(
        "anthropic",
        vec![opi_ai::provider::ModelInfo::new(
            "claude-sonnet-4",
            "Claude Sonnet 4",
            opi_ai::model_info::WireApi::OpenAiCompletions,
            opi_ai::registry::ModelCapabilities::new(100_000, 4_096)
                .with_images(true)
                .with_streaming(true),
        )],
        vec![response],
    );
    let session_dir = tempfile::tempdir().expect("session dir");
    let mut runner = runner_with_isolated_session(
        Box::new(provider),
        "anthropic:claude-sonnet-4",
        &session_dir,
        None,
    );

    let result = runner.run_json("test").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let parsed = parse_ndjson(&result.stdout);
    let summary = parsed
        .iter()
        .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("session_summary"))
        .expect("session_summary line should be emitted");

    assert!(
        summary.get("session_id").is_some(),
        "summary has session_id"
    );
    assert!(summary.get("turns").is_some(), "summary has turn count");
    assert!(summary.get("tokens").is_some(), "summary has token totals");
    assert_eq!(
        summary
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
        "anthropic:claude-sonnet-4"
    );
}

#[tokio::test]
async fn json_mode_session_summary_roundtrips_through_agent_session_event() {
    let _env_guard = common::empty_user_config_dir();

    // The session_summary line must be the AgentSessionEvent::SessionSummary
    // variant — not an ad-hoc JSON shape. Consumers parsing the NDJSON stream
    // as a sequence of AgentSessionEvent values rely on this.
    let response = test_support::text_response("hi");
    // Phase 17.5: register the asserted model under provider id "anthropic" so
    // prepare_call strictly resolves "anthropic:claude-sonnet-4" and the summary
    // records that canonical spec.
    let provider = MockProvider::new_with_models(
        "anthropic",
        vec![opi_ai::provider::ModelInfo::new(
            "claude-sonnet-4",
            "Claude Sonnet 4",
            opi_ai::model_info::WireApi::OpenAiCompletions,
            opi_ai::registry::ModelCapabilities::new(100_000, 4_096)
                .with_images(true)
                .with_streaming(true),
        )],
        vec![response],
    );
    let session_dir = tempfile::tempdir().expect("session dir");
    let mut runner = runner_with_isolated_session(
        Box::new(provider),
        "anthropic:claude-sonnet-4",
        &session_dir,
        None,
    );

    let result = runner.run_json("test").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    let summary_line = result
        .stdout
        .lines()
        .find(|l| l.contains(r#""type":"session_summary""#))
        .expect("session_summary line emitted");

    let parsed: AgentSessionEvent = serde_json::from_str(summary_line)
        .unwrap_or_else(|e| panic!("session_summary line must round-trip: {e}: {summary_line}"));
    match parsed {
        AgentSessionEvent::SessionSummary {
            ref model, turns, ..
        } => {
            assert_eq!(model, "anthropic:claude-sonnet-4");
            assert!(turns >= 1, "turns should advance after a successful run");
        }
        other => panic!("expected SessionSummary, got {other:?}"),
    }
}

// ===========================================================================
// Phase 7 task 7.5 — JSON exposure: startup diagnostics, run-summary
// diagnostic counts, and the versioned redacted trace envelope.
// ===========================================================================

mod phase7 {
    use super::parse_ndjson;
    use opi_agent::diagnostic::{Diagnostic, SOURCE_PACKAGE, SOURCE_SESSION, Severity, code};
    use opi_agent::extension::ExtensionRegistry;
    use opi_agent::session::{SessionHeader, SessionWriter};
    use opi_agent::session_event::AgentSessionEvent;
    use opi_ai::provider::{Provider, ProviderError};
    use opi_ai::test_support::{self, MockProvider, MockResponse};
    use opi_coding_agent::config::OpiConfig;
    use opi_coding_agent::harness::ResumeInfo;
    use opi_coding_agent::policy::ToolSelection;
    use opi_coding_agent::runner::{ExitCode, NonInteractiveRunner};
    use opi_coding_agent::runtime_packages::RuntimePackageStartup;

    fn workspace_root() -> std::path::PathBuf {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    }

    fn runner_with_startup(
        provider: Box<dyn Provider>,
        diagnostics: Vec<Diagnostic>,
        trace_path: Option<std::path::PathBuf>,
    ) -> NonInteractiveRunner {
        NonInteractiveRunner::new_with_resume_and_runtime_packages(
            provider,
            "mock-model".into(),
            OpiConfig::default(),
            workspace_root(),
            false,
            None,
            Vec::new(),
            None,
            ToolSelection::Default,
            RuntimePackageStartup {
                extension_registry: ExtensionRegistry::new(),
                installed_packages: Vec::new(),
                diagnostics,
                trust_decision: opi_coding_agent::project_trust::TrustDecision::Trusted,
            },
            trace_path,
            Vec::new(),
        )
        .expect("non-interactive tool policy should be valid")
    }

    /// Startup diagnostics appear before accepted prompt output (clause 1).
    #[tokio::test]
    async fn phase7_startup_diagnostics_and_counts() {
        let _env_guard = super::common::empty_user_config_dir();

        let provider = MockProvider::new("mock", vec![test_support::text_response("hi")]);
        let startup_diag = Diagnostic::new(
            Severity::Warning,
            code::CODE_PACKAGE_DIAGNOSTIC,
            SOURCE_PACKAGE,
            "phase7 startup warn",
        );
        let mut runner = runner_with_startup(Box::new(provider), vec![startup_diag], None);
        let result = runner.run_json("hello").await;
        assert_eq!(result.exit_code, ExitCode::Success as i32);

        let lines = parse_ndjson(&result.stdout);
        // lines[0] is the session_header; the startup diagnostics line must
        // follow it and precede the first Agent event.
        assert_eq!(lines[0]["type"], "session_header", "first line is header");
        assert_eq!(
            lines[1]["type"], "StartupDiagnostics",
            "second line must be startup diagnostics"
        );
        assert_eq!(
            lines[1]["diagnostics"][0]["message"], "phase7 startup warn",
            "startup diagnostic carried as a structured payload"
        );
        assert_eq!(
            lines[1]["diagnostics"][0]["code"],
            code::CODE_PACKAGE_DIAGNOSTIC
        );
        let agent_idx = lines
            .iter()
            .position(|l| l["type"] == "Agent")
            .expect("at least one Agent event");
        assert!(
            agent_idx > 1,
            "startup diagnostics must precede the first Agent event"
        );
    }

    #[tokio::test]
    async fn phase7_resume_diagnostics_are_startup_diagnostics() {
        let _env_guard = super::common::empty_user_config_dir();

        let provider = MockProvider::new("mock", vec![test_support::text_response("hi")]);
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let session_path = workspace.path().join("resume.jsonl");
        SessionWriter::create(
            &session_path,
            SessionHeader::new_for_test(
                "resume".into(),
                "2026-08-15T00:00:00Z".into(),
                workspace.path().display().to_string(),
                None,
            ),
        )
        .expect("create resumable session");
        let resume_info = ResumeInfo {
            path: session_path,
            session_id: "resume".into(),
            entries: Vec::new(),
            original_cwd: workspace.path().to_path_buf(),
            diagnostics: vec![Diagnostic::new(
                Severity::Warning,
                code::CODE_SESSION_TRUNCATED_LINE,
                SOURCE_SESSION,
                "session file ended with a truncated line",
            )],
            recorded_model: None,
            recorded_thinking: None,
        };
        let mut runner = NonInteractiveRunner::new_with_resume_and_runtime_packages(
            Box::new(provider),
            "mock-model".into(),
            OpiConfig::default(),
            workspace.path().to_path_buf(),
            false,
            None,
            Vec::new(),
            Some(resume_info),
            ToolSelection::Default,
            RuntimePackageStartup {
                extension_registry: ExtensionRegistry::new(),
                installed_packages: Vec::new(),
                diagnostics: Vec::new(),
                trust_decision: opi_coding_agent::project_trust::TrustDecision::Trusted,
            },
            None,
            Vec::new(),
        )
        .expect("non-interactive runner");

        let result = runner.run_json("hello").await;
        assert_eq!(result.exit_code, ExitCode::Success as i32);
        let lines = parse_ndjson(&result.stdout);
        let diagnostics = lines[1]["diagnostics"]
            .as_array()
            .expect("startup diagnostics array");
        assert!(
            diagnostics
                .iter()
                .any(|d| d["code"] == code::CODE_SESSION_TRUNCATED_LINE
                    && d["source"] == SOURCE_SESSION),
            "resume recovery diagnostic should be emitted as startup diagnostics: {diagnostics:?}"
        );
    }

    /// Phase 11.8 S4: JSON/NDJSON output exposes tool result details,
    /// diagnostics, is_error, and truncated for a failing tool result. bash
    /// nonzero-exit carries operation details AND a tool-owned diagnostic, so
    /// all four fields are observable in one result.
    #[tokio::test]
    async fn tool_result_details_diagnostics_and_truncated_shape() {
        let _env_guard = super::common::empty_user_config_dir();

        let cmd = if cfg!(windows) {
            "cmd /C exit 1"
        } else {
            "exit 1"
        };
        let args =
            serde_json::to_string(&serde_json::json!({ "command": cmd })).expect("args serialize");
        let provider = MockProvider::new(
            "mock",
            vec![
                test_support::tool_call_response("c1", "bash", &args),
                test_support::text_response("done"),
            ],
        );
        let mut runner = NonInteractiveRunner::new(
            Box::new(provider),
            "mock-model".into(),
            OpiConfig::default(),
            workspace_root(),
            true, // allow_mutating so bash is an active built-in
            None,
            Vec::new(),
            opi_coding_agent::project_trust::TrustDecision::Trusted,
        );
        let result = runner.run_json("run it").await;
        assert_eq!(
            result.exit_code,
            ExitCode::Success as i32,
            "stderr: {}",
            result.stderr
        );

        let lines = parse_ndjson(&result.stdout);
        let tee = lines
            .iter()
            .filter_map(|l| {
                if l["type"] == "Agent" && l["event"]["type"] == "ToolExecutionEnd" {
                    Some(&l["event"])
                } else {
                    None
                }
            })
            .next()
            .expect("a ToolExecutionEnd event on the NDJSON stream");
        assert_eq!(tee["is_error"], true, "nonzero exit is_error: {tee}");
        assert!(
            tee["details"].is_object(),
            "operation details present (command/exit_code/...): {tee}"
        );
        assert_eq!(tee["truncated"], false, "no truncation: {tee}");
        let diags = tee["diagnostics"]
            .as_array()
            .expect("diagnostics array present on ToolExecutionEnd (Phase 11.8 D2)");
        assert!(
            diags
                .iter()
                .any(|d| d["code"] == "tool_execution_failed" && d["context"]["exit_code"] == 1),
            "bash operation diagnostic (exit_code=1) surfaces in NDJSON: {diags:?}"
        );
    }

    /// Run summary carries structured diagnostic counts (clause 2).
    #[tokio::test]
    async fn phase7_run_summary_carries_diagnostic_counts() {
        let _env_guard = super::common::empty_user_config_dir();

        // One retryable error then success: emits a Warning retry-attempt and
        // an Info retry-succeeded diagnostic, which must aggregate into counts.
        let provider = MockProvider::new_with_errors(
            "mock",
            vec![
                MockResponse::Error(ProviderError::RateLimited {
                    retry_after_ms: Some(1),
                }),
                MockResponse::Events(test_support::text_response("ok")),
            ],
        );
        let session_dir = tempfile::tempdir().expect("session dir");
        let mut runner = super::runner_with_isolated_session(
            Box::new(provider),
            "mock-model",
            &session_dir,
            Some(RuntimePackageStartup {
                extension_registry: ExtensionRegistry::new(),
                installed_packages: Vec::new(),
                diagnostics: Vec::new(),
                trust_decision: opi_coding_agent::project_trust::TrustDecision::Trusted,
            }),
        );
        let result = runner.run_json("hello").await;
        assert_eq!(result.exit_code, ExitCode::Success as i32);

        let summary_line = result
            .stdout
            .lines()
            .find(|l| l.contains(r#""type":"session_summary""#))
            .expect("session_summary line emitted");
        let parsed: AgentSessionEvent = serde_json::from_str(summary_line).unwrap();
        match parsed {
            AgentSessionEvent::SessionSummary {
                diagnostics: Some(counts),
                ..
            } => {
                assert!(
                    counts.warning >= 1,
                    "expected >=1 warning (retry attempt), got {}",
                    counts.warning
                );
                assert!(
                    counts.info >= 1,
                    "expected >=1 info (retry succeeded), got {}",
                    counts.info
                );
            }
            AgentSessionEvent::SessionSummary {
                diagnostics: None, ..
            } => {
                panic!("run summary must carry diagnostic counts")
            }
            other => panic!("expected SessionSummary, got {other:?}"),
        }
    }

    /// Phase 8 task 8.6 — closes the vacuous H5 guard on
    /// `StartupDiagnostics` redaction. The phase 7 redaction test seeded its
    /// secrets into the user prompt (not into the startup diagnostic), so it
    /// could not prove that a real `RuntimePackageStartup.diagnostics` payload
    /// is scrubbed before it reaches NDJSON. This test seeds every supported
    /// sensitive class — real-format API keys, a GitHub token, a credentialed
    /// URL, and a Windows absolute path — directly into a structured
    /// `Diagnostic` (across `message`, `details`, and `action`), then asserts
    /// the emitted `StartupDiagnostics` line is both redacted AND still a
    /// structured `Diagnostic` (carrying `code` / `source` / `severity`),
    /// proving the runtime did not collapse it to a free-text string.
    #[tokio::test]
    async fn phase8_startup_diagnostics_are_structured_and_redacted() {
        let _env_guard = super::common::empty_user_config_dir();

        let provider = MockProvider::new("mock", vec![test_support::text_response("hi")]);
        let diagnostic = Diagnostic::new(
            Severity::Error,
            code::CODE_PACKAGE_RESOLUTION_FAILED,
            SOURCE_PACKAGE,
            "failed to read config at C:\\Users\\alice\\.config\\opi\\config.toml with key sk-proj-1234567890abcdefghijklmnopqrstuv",
        )
        .details(serde_json::json!({
            "upstream": "https://alice:s3cr3t@github.example.com/o/r.git",
            "token": "sk-ant-api03-1234567890abcdefghijklmnopqrstuv",
        }))
        .action("rotate ghp_1234567890abcdefghijklmnopqrstuvwxyz and retry");
        let mut runner = runner_with_startup(Box::new(provider), vec![diagnostic], None);
        let result = runner.run_json("hi").await;
        assert_eq!(result.exit_code, ExitCode::Success as i32);

        let lines = parse_ndjson(&result.stdout);
        assert_eq!(lines[0]["type"], "session_header", "first line is header");
        assert_eq!(
            lines[1]["type"], "StartupDiagnostics",
            "second line must be startup diagnostics"
        );

        let serialized = serde_json::to_string(&lines[1]).unwrap_or_default();

        // Redaction: none of the seeded secrets survive the startup boundary.
        let leaked_secrets = [
            "sk-proj-1234567890abcdefghijklmnopqrstuv",
            "sk-ant-api03-1234567890abcdefghijklmnopqrstuv",
            "ghp_1234567890abcdefghijklmnopqrstuvwxyz",
            "s3cr3t",
            "alice",
        ];
        for secret in leaked_secrets {
            assert!(
                !serialized.contains(secret),
                "StartupDiagnostics leaked a sensitive value: {secret}\n{serialized}"
            );
        }
        // A redaction marker must be present, proving the scrubber ran rather
        // than dropping the content silently.
        assert!(
            serialized.contains("[REDACTED]"),
            "StartupDiagnostics should carry at least one redaction marker\n{serialized}"
        );

        // Structure: the payload is still a Diagnostic, not a flattened string.
        // Asserting code/source/severity here is the non-vacuous core of H5.
        let diag = &lines[1]["diagnostics"][0];
        assert_eq!(
            diag["code"],
            code::CODE_PACKAGE_RESOLUTION_FAILED,
            "structured code field survives redaction"
        );
        assert_eq!(
            diag["source"], SOURCE_PACKAGE,
            "structured source field survives redaction"
        );
        assert_eq!(
            diag["severity"], "error",
            "structured severity field survives redaction"
        );
        // message is present and redacted (not absent), proving the field was
        // scrubbed in place rather than dropped.
        assert!(
            diag.get("message").and_then(|v| v.as_str()).is_some(),
            "message field must remain after redaction: {diag}"
        );
    }
}

#[tokio::test]
async fn json_mode_read_tool_result_does_not_leak_workspace_root() {
    let _env_guard = common::empty_user_config_dir();

    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::write(workspace.path().join("safe.txt"), "secret body").unwrap();

    let first = test_support::tool_call_response("tc-read", "read", r#"{"path":"safe.txt"}"#);
    let second = test_support::text_response("done");
    let provider = MockProvider::new("mock", vec![first, second]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        workspace.path().to_path_buf(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("read safe.txt").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);
    let root = workspace.path().display().to_string();
    assert!(
        !result.stdout.contains(&root),
        "NDJSON leaked workspace root {root}: {}",
        result.stdout
    );
    assert!(
        result.stdout.contains("safe.txt"),
        "NDJSON should retain useful relative path context"
    );
}

#[tokio::test]
async fn json_mode_runtime_messages_have_nonzero_timestamps() {
    let _env_guard = common::empty_user_config_dir();

    let provider = MockProvider::new("mock", vec![test_support::text_response("hi")]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );

    let result = runner.run_json("hello").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);
    let lines = parse_ndjson(&result.stdout);
    let mut timestamps = Vec::new();
    for value in lines {
        if value["type"].as_str() != Some("Agent") {
            continue;
        }
        if let Some(ts) = value["event"]["message"]["timestamp_ms"].as_i64() {
            timestamps.push(ts);
        }
    }
    assert!(
        !timestamps.is_empty(),
        "expected streamed message timestamps"
    );
    assert!(
        timestamps.iter().all(|ts| *ts > 0),
        "all runtime timestamps must be nonzero: {timestamps:?}"
    );
}

#[tokio::test]
async fn json_mode_session_summary_reports_provider_turns() {
    let _env_guard = common::empty_user_config_dir();

    let first = test_support::tool_call_response(
        "tc-read",
        "read",
        r#"{"path":"Cargo.toml","offset":1,"limit":1}"#,
    );
    let second = test_support::text_response("done");
    let provider = MockProvider::new("mock", vec![first, second]);
    let session_dir = tempfile::tempdir().expect("session dir");
    let mut runner =
        runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None);

    let result = runner.run_json("read Cargo.toml").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);
    let lines = parse_ndjson(&result.stdout);
    let provider_turns_seen = lines
        .iter()
        .filter(|v| {
            v["type"].as_str() == Some("Agent") && v["event"]["type"].as_str() == Some("TurnStart")
        })
        .count() as u64;
    let summary = lines
        .iter()
        .find(|v| v["type"].as_str() == Some("session_summary"))
        .expect("summary");

    assert_eq!(
        summary["turns"], 1,
        "legacy turns remains user prompt count"
    );
    assert_eq!(
        summary["provider_turns"].as_u64(),
        Some(provider_turns_seen),
        "provider_turns must match TurnStart events"
    );
    assert!(
        provider_turns_seen > 1,
        "tool loop should require more than one provider turn"
    );
}

fn thinking_tool_text_stream(
    count: usize,
) -> (
    Vec<opi_ai::stream::AssistantStreamEvent>,
    opi_ai::message::AssistantMessage,
) {
    use opi_ai::message::{AssistantContent, ToolCall};
    use opi_ai::stream::{AssistantStreamEvent, StopReason};

    let mut partial = test_support::base_assistant();
    partial.usage.cost = opi_ai::CostBreakdown {
        input_cost: 0.125,
        output_cost: 0.25,
        total: 0.5,
        total_from_provider: true,
        ..Default::default()
    };
    let mut events = vec![AssistantStreamEvent::Start {
        partial: partial.clone(),
    }];
    partial.content.push(AssistantContent::Thinking {
        thinking: String::new(),
        signature: None,
    });
    events.push(AssistantStreamEvent::ThinkingStart {
        content_index: 0,
        partial: partial.clone(),
    });
    let thinking_delta = "thinking chunk ";
    for i in 1..=count {
        partial.content[0] = AssistantContent::Thinking {
            thinking: thinking_delta.repeat(i),
            signature: None,
        };
        events.push(AssistantStreamEvent::ThinkingDelta {
            content_index: 0,
            delta: thinking_delta.into(),
            partial: partial.clone(),
        });
    }
    partial.content[0] = AssistantContent::Thinking {
        thinking: thinking_delta.repeat(count),
        signature: Some("signature+/=".repeat(count)),
    };
    events.push(AssistantStreamEvent::ThinkingEnd {
        content_index: 0,
        content: thinking_delta.repeat(count),
        partial: partial.clone(),
    });
    partial.content.push(AssistantContent::RedactedThinking {
        data: "opaque+/=".repeat(count),
    });
    partial.content.push(AssistantContent::Thinking {
        thinking: String::new(),
        signature: Some("signature-only+/=".repeat(count)),
    });

    let mut tool_call = ToolCall {
        id: "stream-read".into(),
        name: "read".into(),
        arguments: String::new(),
        namespace: None,
        arguments_error: None,
        signature: None,
    };
    partial.content.push(AssistantContent::ToolCall {
        tool_call: tool_call.clone(),
    });
    events.push(AssistantStreamEvent::ToolCallStart {
        content_index: 3,
        partial: partial.clone(),
    });
    let fragments = std::iter::once(r#"{"path":"Cargo.toml","offset":1,"limit":1,"note":""#)
        .chain(std::iter::repeat_n("argument chunk ", count))
        .chain(std::iter::once(r#""}"#));
    for delta in fragments {
        tool_call.arguments.push_str(delta);
        partial.content[3] = AssistantContent::ToolCall {
            tool_call: tool_call.clone(),
        };
        events.push(AssistantStreamEvent::ToolCallDelta {
            content_index: 3,
            delta: delta.into(),
            partial: partial.clone().into(),
        });
    }
    events.push(AssistantStreamEvent::ToolCallEnd {
        content_index: 3,
        tool_call,
        partial: partial.clone(),
    });
    // Later text updates carry the completed thinking and tool-argument snapshots.
    partial.content.push(AssistantContent::Text {
        text: String::new(),
        signature: None,
    });
    for i in 1..=count {
        partial.content[4] = AssistantContent::Text {
            text: "text chunk ".repeat(i),
            signature: None,
        };
        events.push(AssistantStreamEvent::TextDelta {
            content_index: 4,
            delta: "text chunk ".into(),
            partial: partial.clone(),
        });
    }
    partial.stop_reason = StopReason::ToolUse;
    events.push(AssistantStreamEvent::Done {
        reason: StopReason::ToolUse,
        message: partial.clone(),
    });
    (events, partial)
}

#[tokio::test]
async fn json_mode_compact_text_deltas_are_constant_size() {
    use opi_agent::AgentMessage;
    use opi_agent::event::AgentEvent;
    use opi_agent::session::SessionReader;
    use opi_agent::session_context::reconstruct_context;
    use opi_ai::message::{InputContent, Message};
    use opi_ai::replay::ReplayFacts;
    use opi_ai::transcript::{
        ProjectionFacts, ProjectionMode, SourcePrefix, TemporalProjectionFacts,
    };
    use sha2::{Digest as _, Sha256};

    let _env_guard = common::empty_user_config_dir();
    for with_content in [false, true] {
        let mut sizes = Vec::new();
        let mut event_sizes = std::collections::BTreeMap::new();
        for count in [128, 256] {
            let (events, complete) = thinking_tool_text_stream(count);
            let expected_usage = serde_json::to_value(&complete.usage).unwrap();
            let provider =
                MockProvider::new("mock", vec![events, test_support::text_response("done")]);
            let calls = provider.call_log_handle();
            let session_dir = tempfile::tempdir().unwrap();
            let mut runner =
                runner_with_isolated_session(Box::new(provider), "mock-model", &session_dir, None)
                    .with_compact_ndjson(true);
            let result = if with_content {
                runner
                    .run_json_with_content(vec![InputContent::Text {
                        text: "stream".into(),
                    }])
                    .await
            } else {
                runner.run_json("stream").await
            };
            assert_eq!(
                result.exit_code,
                ExitCode::Success as i32,
                "{}",
                result.stderr
            );
            let lines = parse_ndjson(&result.stdout);
            for (kind, index, delta) in [
                ("thinking_delta", 0, "thinking chunk "),
                ("text_delta", 4, "text chunk "),
            ] {
                let updates: Vec<_> = lines
                    .iter()
                    .filter(|v| {
                        v["event"]["assistant_event"]["type"] == kind
                            && v["event"]["assistant_event"]["content_index"] == index
                    })
                    .collect();
                assert_eq!(updates.len(), count);
                for update in updates {
                    assert_eq!(update["event"]["assistant_event"]["delta"], delta);
                    // Exclude the envelope's changing sequence/timing fields.
                    // Fixed message metadata, including cost, may grow with
                    // the schema; cumulative stream content must not grow here.
                    let event = &update["event"];
                    let bytes = serde_json::to_vec(event).unwrap().len();
                    let expected_bytes = *event_sizes.entry(kind).or_insert(bytes);
                    assert_eq!(
                        bytes, expected_bytes,
                        "compact {kind} size grew with cumulative content"
                    );
                    assert!(event["assistant_event"].get("partial").is_none());
                    assert_eq!(event["message"]["usage"], expected_usage);
                    for block in event["message"]["content"].as_array().unwrap() {
                        match block["type"].as_str().unwrap() {
                            "text" => assert_eq!(block["text"], ""),
                            "thinking" => {
                                assert_eq!(block["thinking"], "");
                                assert!(block.get("signature").is_none());
                            }
                            "redacted_thinking" => assert_eq!(block["data"], ""),
                            "tool_call" => assert_eq!(block["tool_call"]["arguments"], ""),
                            other => panic!("unexpected fixture block: {other}"),
                        }
                    }
                    if kind == "text_delta" {
                        assert_eq!(
                            update["event"]["message"]["content"][3]["tool_call"]["id"],
                            "stream-read"
                        );
                        assert_eq!(
                            update["event"]["message"]["content"][3]["tool_call"]["name"],
                            "read"
                        );
                    }
                }
            }
            let mut complete = complete;
            {
                let calls = calls.lock().unwrap();
                let canonical = calls.first().unwrap().context.messages();
                assert_eq!(canonical.len(), 2);
                assert!(matches!(canonical[0], Message::System(_)));
                assert!(matches!(canonical[1], Message::User(_)));
                complete.projection = Some(ProjectionFacts {
                    source_prefix: SourcePrefix {
                        message_count: 2,
                        sha256: format!(
                            "{:x}",
                            Sha256::digest(serde_json::to_vec(canonical).unwrap())
                        ),
                    },
                    temporal: TemporalProjectionFacts {
                        mode: ProjectionMode::Lossless,
                        affected_ranges: Vec::new(),
                    },
                    replay: ReplayFacts::default(),
                });
            }
            let public_end = AgentEvent::MessageEnd {
                message: AgentMessage::Llm(Message::Assistant(complete.clone())),
            }
            .redacted_for_public();
            let expected = serde_json::to_value(public_end).unwrap();
            let end = lines
                .iter()
                .find(|v| {
                    v["event"]["type"] == "MessageEnd"
                        && v["event"]["message"]["stop_reason"] == "tool_use"
                })
                .unwrap();
            assert_eq!(
                end["event"], expected,
                "terminal content must remain complete"
            );
            assert_eq!(lines.last().unwrap()["type"], "session_summary");
            let calls = calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                2,
                "tool continuation reaches the next mock request"
            );
            assert!(
                calls[1]
                    .context
                    .messages()
                    .contains(&Message::Assistant(complete.clone()))
            );
            let (_, entries, recovery) =
                SessionReader::read_with_recovery(runner.session().unwrap().session_path())
                    .unwrap();
            assert!(recovery.is_clean());
            let restored = reconstruct_context(&entries, &recovery);
            assert!(restored.diagnostics.is_empty());
            // Sessions retain thinking verbatim, but already apply the public
            // redaction/canonicalization policy to tool arguments.
            assert!(
                restored
                    .messages
                    .iter()
                    .any(|m| serde_json::to_value(m).unwrap() == expected["message"]),
                "durable content must retain its existing session projection"
            );
            sizes.push(result.stdout.len());
        }
        assert!(
            sizes[1] <= sizes[0] * 22 / 10,
            "doubling stream content must grow output at most linearly: {sizes:?}"
        );
        println!("compact with_content={with_content}: N/2N bytes={sizes:?}");
    }
}

#[tokio::test]
async fn json_mode_default_output_still_carries_partial() {
    let _env_guard = common::empty_user_config_dir();

    let (events, complete) = thinking_tool_text_stream(8);
    let provider = MockProvider::new("mock", vec![events, test_support::text_response("done")]);
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    ); // no with_compact_ndjson -> default mode

    let result = runner.run_json("stream").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);
    let lines = parse_ndjson(&result.stdout);
    for kind in ["thinking_delta", "text_delta"] {
        let updates: Vec<_> = lines
            .iter()
            .filter(|v| v["event"]["assistant_event"]["type"] == kind)
            .collect();
        assert!(updates.len() >= 8);
        for update in updates {
            let event = &update["event"];
            assert_eq!(
                event["assistant_event"]["partial"]["content"], event["message"]["content"],
                "full JSON must retain both cumulative snapshots"
            );
            serde_json::from_value::<AgentSessionEvent>(update.clone())
                .expect("full JSON event round-trip");
        }
    }
    let last_text = lines
        .iter()
        .rfind(|v| {
            v["event"]["assistant_event"]["type"] == "text_delta"
                && v["event"]["assistant_event"]["content_index"] == 4
        })
        .unwrap();
    let snapshot = &last_text["event"]["message"]["content"];
    let complete = serde_json::to_value(complete).unwrap();
    for index in [0, 1, 2, 4] {
        assert_eq!(
            snapshot[index], complete["content"][index],
            "full JSON content is unchanged"
        );
    }
    let arguments = |value: &serde_json::Value| {
        serde_json::from_str::<serde_json::Value>(
            value[3]["tool_call"]["arguments"].as_str().unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        arguments(snapshot),
        opi_agent::diagnostic::redact_public_value(&arguments(&complete["content"]))
    );
}

// ---------------------------------------------------------------------------
// Phase 17 task 17.7 (P17-A10): a canary secret in the prompt must not leak
// into the JSON/NDJSON diagnostic-bearing events (redaction is applied at the
// diagnostic boundary). The conversation message stream legitimately echoes the
// user's own prompt, so only diagnostic-bearing events are inspected.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn phase17_canary_is_absent_from_json_and_ndjson() {
    let canary = "sk-canary-ZZZZZZZZZZZZZZZZZZleak";
    // A retryable Network error carries the canary in its error message, which
    // flows through the AutoRetryStart/AutoRetryEnd public events (redacted via
    // redact_text) into the NDJSON stdout. Non-vacuous: the error body reaches
    // the JSON/NDJSON output surface before redaction.
    let make_err = || {
        MockResponse::Error(ProviderError::Network(
            ProviderErrorSummary::from_untrusted(format!("conn reset; echoed secret {canary}")),
        ))
    };
    let provider =
        MockProvider::new_with_errors("mock", vec![make_err(), make_err(), make_err(), make_err()]);
    let _env_guard = common::empty_user_config_dir();
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        true,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );
    drop(_env_guard);
    let result = runner.run_json("test").await;
    assert!(
        !result.stdout.contains(canary),
        "JSON/NDJSON stdout leaked the canary: {}",
        result.stdout
    );
    assert!(
        !result.stderr.contains(canary),
        "JSON/NDJSON stderr leaked the canary: {}",
        result.stderr
    );
    assert!(
        !result.stdout.is_empty() || !result.stderr.is_empty(),
        "the provider error must surface redacted output"
    );
}

// ---------------------------------------------------------------------------
// Phase 17 remediation (AUD-17-007): the conversation-echo event shapes
// (AgentEnd/TurnEnd/ToolExecutionEnd) legitimately carry user prompts and
// tool results, but recognized credential patterns must be scrubbed at the
// public boundary instead of crossing byte-for-byte into NDJSON stdout.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn phase17_conversation_echo_events_scrub_secret_canaries_on_ndjson() {
    let key_canary = "sk-ant-canary-0123456789abcdef0123";
    let jwt_canary =
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJjYW5hcnkifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    let workspace = tempfile::tempdir().unwrap();
    let fixture_name = "credential-scan-fixture.txt";
    let ordinary_line = "3 configuration entries scanned, nothing else matched";
    std::fs::write(
        workspace.path().join(fixture_name),
        format!("{ordinary_line}\napi_key={key_canary}\nbearer {jwt_canary}\n"),
    )
    .unwrap();

    let provider = MockProvider::new_with_errors(
        "mock",
        vec![
            MockResponse::Events(test_support::tool_call_response(
                "ndjson-echo-canary-read",
                "read",
                &serde_json::json!({ "path": fixture_name }).to_string(),
            )),
            MockResponse::Events(test_support::text_response("scan complete")),
        ],
    );
    let _env_guard = common::empty_user_config_dir();
    let mut runner = NonInteractiveRunner::new(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        workspace.path().to_path_buf(),
        false,
        None,
        Vec::new(),
        opi_coding_agent::project_trust::TrustDecision::Trusted,
    );
    // The guard stays held through the run: the redirected config dir (and
    // its tempdir) must remain alive for the session-persist step.
    let result = runner
        .run_json(&format!(
            "read {fixture_name} and report (key {key_canary})"
        ))
        .await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    // The canary-bearing shapes must actually be present so the absence
    // assertions below are non-vacuous.
    let lines = parse_ndjson(&result.stdout);
    let event_types = |event_type: &str| {
        lines
            .iter()
            .filter(|line| line["type"] == "Agent" && line["event"]["type"] == event_type)
            .count()
    };
    assert!(
        event_types("AgentEnd") >= 1,
        "AgentEnd must reach NDJSON for the scan to be meaningful: {}",
        result.stdout
    );
    assert!(
        event_types("ToolExecutionEnd") >= 1,
        "ToolExecutionEnd must reach NDJSON for the scan to be meaningful: {}",
        result.stdout
    );
    assert!(
        event_types("TurnEnd") >= 1,
        "TurnEnd must reach NDJSON for the scan to be meaningful: {}",
        result.stdout
    );

    for canary in [key_canary, jwt_canary] {
        assert!(
            !result.stdout.contains(canary),
            "NDJSON stdout leaked the secret-shaped canary {canary}: {}",
            result.stdout
        );
        assert!(
            !result.stderr.contains(canary),
            "NDJSON stderr leaked the secret-shaped canary {canary}: {}",
            result.stderr
        );
    }
    assert!(
        result.stdout.contains("[REDACTED]"),
        "scrubbed canaries leave the redaction marker: {}",
        result.stdout
    );

    // The echo itself stays pattern-scrubbed, not Summary-redacted. A matching
    // text leaf is replaced wholesale (the fixture's ordinary line shares the
    // canary-bearing leaf), and tool-argument paths were already key-redacted
    // before this boundary — but identity fields and the canary-free assistant
    // completion text still cross verbatim; a Summary mode would redact both.
    assert!(
        result.stdout.contains("ndjson-echo-canary-read"),
        "the read call's identity fields must still echo verbatim: {}",
        result.stdout
    );
    assert!(
        result.stdout.contains("scan complete"),
        "ordinary assistant text must still echo verbatim: {}",
        result.stdout
    );
}

#[tokio::test]
async fn phase17_real_compaction_and_persist_events_are_redacted_on_ndjson() {
    let _env_guard = common::empty_user_config_dir();

    fn resumed_runner(
        provider: Box<dyn Provider>,
        workspace: &std::path::Path,
        session_dir: &std::path::Path,
        session_id: &str,
        config: OpiConfig,
        tools: ToolSelection,
        compactable: bool,
    ) -> NonInteractiveRunner {
        let session_path = session_dir.join(format!("{session_id}.jsonl"));
        SessionWriter::create(
            &session_path,
            SessionHeader::new_for_test(
                session_id.to_owned(),
                "2026-08-19T00:00:00Z".to_owned(),
                workspace.display().to_string(),
                None,
            ),
        )
        .unwrap();
        if compactable {
            let mut writer = SessionWriter::open(&session_path).unwrap();
            let mut assistant = test_support::base_assistant();
            assistant.content = vec![opi_ai::message::AssistantContent::Text {
                text: "r".repeat(80_000),
                signature: None,
            }];
            for (id, parent, message) in [
                (
                    "old-user",
                    None,
                    opi_ai::message::Message::User(opi_ai::message::UserMessage {
                        content: vec![opi_ai::message::InputContent::Text {
                            text: "o".repeat(80_000),
                        }],
                        timestamp_ms: 0,
                    }),
                ),
                (
                    "kept-assistant",
                    Some("old-user".to_owned()),
                    opi_ai::message::Message::Assistant(assistant),
                ),
            ] {
                writer
                    .append(&opi_agent::session::SessionEntry::Message(
                        opi_agent::session::MessageEntry {
                            id: id.to_owned(),
                            parent_id: parent,
                            timestamp: "2026-08-19T00:00:01Z".to_owned(),
                            message,
                        },
                    ))
                    .unwrap();
            }
        }
        let (_, entries) = opi_agent::session::SessionReader::read_all(&session_path).unwrap();
        let context = opi_agent::session_context::reconstruct_context(
            &entries,
            &opi_agent::session::CrashRecovery::default(),
        );
        NonInteractiveRunner::new_with_resume(
            provider,
            "mock-model".to_owned(),
            config,
            workspace.to_path_buf(),
            false,
            None,
            context.messages,
            Some(ResumeInfo {
                path: session_path,
                session_id: session_id.to_owned(),
                entries,
                original_cwd: workspace.to_path_buf(),
                diagnostics: Vec::new(),
                recorded_model: None,
                recorded_thinking: None,
            }),
            tools,
            opi_coding_agent::project_trust::TrustDecision::Trusted,
        )
        .unwrap()
    }

    let workspace = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let prompt_canary = "prompt/arbitrary/{phase17-ndjson}";
    let tool_canary = "tool/arbitrary/{phase17-ndjson}";
    let path_canary = "path/arbitrary/{phase17-ndjson}";
    let credential_canary = "credential/arbitrary/{phase17-ndjson}";
    let fixture_name = format!("{path_canary}-fixture.txt").replace('/', "_");
    std::fs::write(
        workspace.path().join(&fixture_name),
        format!("{tool_canary} {path_canary}"),
    )
    .unwrap();
    let provider = MockProvider::new_with_errors(
        "mock",
        vec![
            MockResponse::Events(test_support::text_response(&format!(
                "{prompt_canary} {tool_canary} {path_canary} {credential_canary}"
            ))),
            MockResponse::Events(test_support::tool_call_response(
                "ndjson-canary-read",
                "read",
                &serde_json::json!({ "path": fixture_name }).to_string(),
            )),
            MockResponse::Events(test_support::text_response("ndjson-safe-control")),
        ],
    );
    let mut config = OpiConfig::default();
    config.compaction.threshold_tokens = Some(30_000);
    let mut runner = resumed_runner(
        Box::new(provider),
        workspace.path(),
        sessions.path(),
        "ndjson-compaction",
        config,
        ToolSelection::Allowlist(vec!["read".to_owned()]),
        true,
    );
    let result = runner
        .run_json(&format!(
            "{prompt_canary} credential={credential_canary} read the fixture"
        ))
        .await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);
    let lines = parse_ndjson(&result.stdout);
    let compaction = lines
        .iter()
        .filter(|line| {
            matches!(
                line["type"].as_str(),
                Some("CompactionStart" | "CompactionEnd")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(compaction.len(), 2);
    assert_eq!(compaction[0]["reason"], "threshold");
    assert_eq!(compaction[1]["reason"], "threshold");
    assert!(compaction[1]["result"]["tokens_before"].is_number());
    assert_eq!(compaction[1]["result"]["summary"], "[REDACTED]");
    let compaction_json = serde_json::to_string(&compaction).unwrap();
    for canary in [prompt_canary, tool_canary, path_canary, credential_canary] {
        assert!(!compaction_json.contains(canary), "NDJSON leaked {canary}");
    }

    let persist_sessions = tempfile::tempdir().unwrap();
    let persist_path_id = format!("persist-{path_canary}").replace('/', "_");
    let mut persist_runner = resumed_runner(
        Box::new(MockProvider::new(
            "mock",
            vec![
                test_support::text_response("persist-prime-control"),
                test_support::text_response("persist-safe-control"),
            ],
        )),
        workspace.path(),
        persist_sessions.path(),
        &persist_path_id,
        OpiConfig::default(),
        ToolSelection::Default,
        false,
    );
    let source_path = persist_runner
        .session()
        .expect("resumed source session")
        .session_path()
        .to_path_buf();
    let prime = persist_runner.run_json("persist-prime-control").await;
    assert_eq!(prime.exit_code, ExitCode::Success as i32);
    let missing_path = persist_runner
        .session()
        .unwrap()
        .session_path()
        .to_path_buf();
    assert_ne!(missing_path, source_path, "prime must create a bound child");
    std::fs::remove_file(&missing_path).unwrap();
    let persist = persist_runner.run_json(prompt_canary).await;
    let persist_lines = parse_ndjson(&persist.stdout);
    let persist_event = persist_lines
        .iter()
        .find(|line| line["type"] == "Agent" && line["event"]["type"] == "SessionPersistError")
        .expect("the real missing-session failure reaches NDJSON");
    assert_eq!(persist_event["event"]["message"], "[REDACTED]");
    let persist_json = serde_json::to_string(persist_event).unwrap();
    assert!(!persist_json.contains(path_canary));
    assert!(!persist_json.contains(&missing_path.display().to_string()));
}

// ---------------------------------------------------------------------------
// Phase 17 task 17.7: the CLI `--trace` mapping (trace_path) activates the
// Reference Product FileEvidenceSink end-to-end (writes evidence.jsonl +
// manifest.json), not only through the harness builder config.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn phase17_trace_cli_writes_evidence_files() {
    let evidence_dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new("mock", vec![test_support::text_response("done")]);
    let _env_guard = common::empty_user_config_dir();
    let mut runner = NonInteractiveRunner::new_with_resume_and_runtime_packages(
        Box::new(provider),
        "mock-model".into(),
        OpiConfig::default(),
        std::env::current_dir().unwrap(),
        false,
        None,
        Vec::new(),
        None,
        ToolSelection::Default,
        RuntimePackageStartup {
            extension_registry: opi_agent::extension::ExtensionRegistry::new(),
            installed_packages: Vec::new(),
            diagnostics: Vec::new(),
            trust_decision: opi_coding_agent::project_trust::TrustDecision::Trusted,
        },
        Some(evidence_dir.path().to_path_buf()),
        Vec::new(),
    )
    .expect("non-interactive tool policy should be valid");
    // The guard stays held through the run: the redirected config dir (and
    // its tempdir) must remain alive for the session-persist step.
    let result = runner.run_json("hello").await;
    assert_eq!(result.exit_code, ExitCode::Success as i32);

    // `--trace` (trace_path) activates the FileEvidenceSink. The configured
    // path is a capture root; each run owns one immutable child directory.
    let run_dirs: Vec<_> = std::fs::read_dir(evidence_dir.path())
        .expect("read trace capture root")
        .map(|entry| entry.expect("trace child entry").path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(run_dirs.len(), 1, "one immutable trace directory per run");
    let run_dir = &run_dirs[0];
    let records = std::fs::read_to_string(run_dir.join("evidence.jsonl"))
        .expect("--trace must write evidence.jsonl");
    assert!(!records.is_empty(), "evidence.jsonl must be non-empty");
    let manifest = std::fs::read_to_string(run_dir.join("manifest.json"))
        .expect("--trace must write manifest.json");
    assert!(!manifest.is_empty(), "manifest.json must be non-empty");
}
