//! Shared diagnostic model and redaction core.
//!
//! This module defines the workspace-wide diagnostic vocabulary: a structured
//! [`Diagnostic`] record with a stable severity, snake_case code, subsystem
//! source, human message, optional structured details, and an optional next
//! action. It also provides redaction helpers that scrub known secrets and
//! sensitive content from diagnostic details before they leave the runtime.
//!
//! Redaction reuses [`crate::streaming_proxy::SecretRedactor`] so that the
//! secret patterns used by the streaming proxy (API keys, bearer tokens, and
//! sensitive field names) stay consistent across the codebase.
//!
//! Human/terminal formatting (color, alignment, tables) is intentionally kept
//! out of this layer; callers near the CLI render diagnostics. The [`Diagnostic`]
//! [`core::fmt::Display`] implementation is a stable single-line form suitable
//! for logs and tests, not a presentation format.

use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::streaming_proxy::SecretRedactor;

/// Diagnostic severity, ordered `Error` > `Warning` > `Info`.
///
/// The declaration order gives the derived [`Ord`] the desired ranking so that
/// diagnostics can be sorted by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Informational observation; never represents a failure.
    Info,
    /// Recoverable or degraded behavior worth surfacing.
    Warning,
    /// A failure that should be acted on.
    Error,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Error => "error",
        })
    }
}

/// How aggressively diagnostic details are redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactionMode {
    /// Default: scrub known secrets and sensitive content (prompts, tool
    /// output, environment blocks, commands, working directories, and absolute
    /// paths) so details are safe for a support report.
    Summary,
    /// Include additional local metadata but still scrub known secrets.
    Verbose,
}

/// The default redaction mode is [`RedactionMode::Summary`] (safe by default).
impl Default for RedactionMode {
    fn default() -> Self {
        RedactionMode::Summary
    }
}

/// A structured diagnostic record shared across runtime, provider, tool,
/// package, adapter, session, config, and RPC surfaces.
///
/// `code` and `source` are `&'static str` because they are stable identifiers
/// by design; a diagnostic is constructed from known literals, not dynamic
/// strings. `message` is human-readable and may be dynamic inside the runtime;
/// use [`Diagnostic::redacted_payload`] before crossing public boundaries.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Diagnostic {
    /// Severity of the observation.
    pub severity: Severity,
    /// Stable snake_case identifier suitable for tests and matching.
    pub code: &'static str,
    /// Owning subsystem, e.g. one of the `SOURCE_*` constants.
    pub source: &'static str,
    /// Short human-readable explanation.
    pub message: String,
    /// Optional structured metadata; emitted redacted via [`Self::redacted_payload`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    /// Optional suggested next step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// Public diagnostic representation after applying the selected redaction mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticPayload {
    /// Severity of the observation.
    pub severity: Severity,
    /// Stable snake_case identifier suitable for tests and matching.
    pub code: String,
    /// Owning subsystem, e.g. one of the `SOURCE_*` constants.
    pub source: String,
    /// Redacted short human-readable explanation.
    pub message: String,
    /// Optional redacted structured metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    /// Optional redacted suggested next step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

impl Diagnostic {
    /// Create a diagnostic with the required stable fields.
    pub fn new(
        severity: Severity,
        code: &'static str,
        source: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code,
            source,
            message: message.into(),
            details: None,
            action: None,
        }
    }

    /// Attach structured details.
    pub fn details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Attach a suggested next action.
    pub fn action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    /// Return a public diagnostic payload with all dynamic fields redacted.
    pub fn redacted_payload(&self, mode: RedactionMode) -> DiagnosticPayload {
        DiagnosticPayload {
            severity: self.severity,
            code: self.code.to_owned(),
            source: self.source.to_owned(),
            message: redact_text(&self.message, mode),
            details: self.details.as_ref().map(|value| redact(value, mode)),
            action: self.action.as_ref().map(|action| redact_text(action, mode)),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.action {
            Some(action) => write!(
                f,
                "[{}] {}::{}: {} (action: {})",
                self.severity, self.source, self.code, self.message, action
            ),
            None => write!(
                f,
                "[{}] {}::{}: {}",
                self.severity, self.source, self.code, self.message
            ),
        }
    }
}

impl fmt::Display for DiagnosticPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.action {
            Some(action) => write!(
                f,
                "[{}] {}::{}: {} (action: {})",
                self.severity, self.source, self.code, self.message, action
            ),
            None => write!(
                f,
                "[{}] {}::{}: {}",
                self.severity, self.source, self.code, self.message
            ),
        }
    }
}

/// Stable subsystem source identifiers, forming the shared diagnostic
/// vocabulary. Application-specific sources live where they are produced but
/// share these constant spellings.
pub const SOURCE_PROVIDER: &str = "provider";
pub const SOURCE_TOOL: &str = "tool";
pub const SOURCE_PACKAGE: &str = "package";
pub const SOURCE_ADAPTER: &str = "adapter";
pub const SOURCE_SESSION: &str = "session";
pub const SOURCE_CONFIG: &str = "config";
pub const SOURCE_RPC: &str = "rpc";
pub const SOURCE_TUI: &str = "tui";
/// Agent-runtime-internal observations: hook failures, cancellation, and the
/// max-turns guard. Distinct from `SOURCE_RPC` (the JSONL protocol) and
/// `SOURCE_TOOL` (built-in/extension tools) so the producing subsystem is
/// reported accurately regardless of whether the loop is driven by RPC,
/// interactive, or non-interactive mode.
pub const SOURCE_AGENT: &str = "agent";

/// Stable snake_case diagnostic codes. Declared as named constants so a typo
/// in a code literal is a compile error (when referenced via the constant) and
/// a typo in the constant value is caught by the code-stability tests.
pub mod code {
    pub const CODE_PROVIDER_AUTH_FAILED: &str = "provider_auth_failed";
    pub const CODE_PROVIDER_RATE_LIMITED: &str = "provider_rate_limited";
    pub const CODE_PROVIDER_TIMEOUT: &str = "provider_timeout";
    pub const CODE_PROVIDER_REQUEST_FAILED: &str = "provider_request_failed";
    /// The SDK admitted exactly one rebuilt preferred strict-tool downgrade
    /// variant (task 20.11, V-34/V-36).
    pub const CODE_PROVIDER_STRICT_DOWNGRADE: &str = "provider_strict_downgrade";
    pub const CODE_PROVIDER_STREAM_ERROR: &str = "provider_stream_error";
    pub const CODE_PROVIDER_NETWORK: &str = "provider_network_error";
    pub const CODE_PROVIDER_CONFIG: &str = "provider_config_error";
    pub const CODE_PROVIDER_SIDE: &str = "provider_side_error";
    pub const CODE_PROVIDER_CANCELLED: &str = "provider_cancelled";
    /// No credential is available for the provider; the caller must obtain one
    /// (interactive `/login` or a typed non-interactive diagnostic). Distinct
    /// from `provider_auth_failed` because it routes to the login path, not
    /// retry. Non-retryable.
    pub const CODE_PROVIDER_CREDENTIAL_NEEDED: &str = "provider_credential_needed";
    /// A previously valid credential was rejected by the provider (e.g. 401 on
    /// an OAuth token). Non-retryable; the turn ends and a later explicit
    /// `/login` is required. Never auto-relogs-in mid-stream.
    pub const CODE_PROVIDER_CREDENTIAL_REVOKED: &str = "provider_credential_revoked";
    /// Generic provider failure surfaced through the agent loop when the
    /// structured [`opi_ai::provider::ProviderError`] category is no longer
    /// recoverable (e.g. retries exhausted).
    pub const CODE_PROVIDER_ERROR: &str = "provider_error";
    pub const CODE_TOOL_FAILED: &str = "tool_failed";
    pub const CODE_HOOK_FAILED: &str = "hook_failed";
    pub const CODE_INVALID_CONTINUATION: &str = "invalid_continuation";
    pub const CODE_AGENT_CANCELLED: &str = "agent_cancelled";
    pub const CODE_AGENT_MAX_TURNS_EXCEEDED: &str = "agent_max_turns_exceeded";
    // Runtime emission codes (agent loop).
    pub const CODE_PROVIDER_RETRY_ATTEMPT: &str = "provider_retry_attempt";
    pub const CODE_PROVIDER_RETRY_SUCCEEDED: &str = "provider_retry_succeeded";
    pub const CODE_PROVIDER_RETRY_EXHAUSTED: &str = "provider_retry_exhausted";
    pub const CODE_PROVIDER_RETRY_SUPPRESSED_AFTER_PARTIAL_OUTPUT: &str =
        "provider_retry_suppressed_after_partial_output";
    pub const CODE_PROVIDER_CAPABILITY_INVALID: &str = "provider_capability_invalid";
    pub const CODE_TOOL_UNKNOWN: &str = "tool_unknown";
    pub const CODE_TOOL_VALIDATION_FAILED: &str = "tool_validation_failed";
    pub const CODE_TOOL_EXECUTION_FAILED: &str = "tool_execution_failed";
    // Trusted authorization-boundary codes. A denied, stale, or
    // forged-authorization tool call yields zero executions; the stable code
    // distinguishes an authorizer denial from an unavailable/failed authorizer.
    pub const CODE_TOOL_AUTHORIZATION_DENIED: &str = "tool_authorization_denied";
    pub const CODE_TOOL_AUTHORIZATION_UNAVAILABLE: &str = "tool_authorization_unavailable";
    // Filesystem/tool-error taxonomy codes. Each maps to a distinct
    // `FsToolError` variant, replacing the single `CODE_TOOL_EXECUTION_FAILED`
    // collapse for tool-reported path/filesystem causes.
    pub const CODE_TOOL_PATH_NOT_FOUND: &str = "tool_path_not_found";
    pub const CODE_TOOL_NOT_A_FILE: &str = "tool_not_a_file";
    pub const CODE_TOOL_NOT_A_DIRECTORY: &str = "tool_not_a_directory";
    pub const CODE_TOOL_PERMISSION_DENIED: &str = "tool_permission_denied";
    pub const CODE_TOOL_BINARY_FILE: &str = "tool_binary_file";
    pub const CODE_TOOL_UNSUPPORTED_ENCODING: &str = "tool_unsupported_encoding";
    pub const CODE_TOOL_OUTSIDE_WORKSPACE: &str = "tool_outside_workspace";
    pub const CODE_TOOL_UNRESOLVED_WORKSPACE_ROOT: &str = "tool_unresolved_workspace_root";
    // Session/compaction classification codes.
    pub const CODE_SESSION_COMPACTED: &str = "session_compacted";
    pub const CODE_COMPACTION_NOTHING_TO_COMPACT: &str = "compaction_nothing_to_compact";
    pub const CODE_SESSION_CORRUPT_ENTRIES: &str = "session_corrupt_entries";
    pub const CODE_SESSION_TRUNCATED_LINE: &str = "session_truncated_line";
    pub const CODE_SESSION_UNKNOWN_ENTRIES: &str = "session_unknown_entries";
    /// Context reconstruction encountered an entry whose `parent_id` does not
    /// resolve to any known entry. The orphan entry is included in the
    /// reconstructed chain up to the break; the diagnostic explains where the
    /// chain could not be extended further.
    pub const CODE_SESSION_CONTEXT_MISSING_PARENT: &str = "session_context_missing_parent";
    /// Context reconstruction found a `Leaf` pointer whose target is not a
    /// content entry in the branch graph, so active-tip resolution fell back to
    /// the trunk tip.
    pub const CODE_SESSION_LEAF_TIP_MISSING: &str = "session_leaf_tip_missing";
    /// Resume could not apply a recorded `model_change` because the recorded
    /// provider/model is incompatible with the active CLI/config provider
    /// selection. The CLI/config model is kept; the recorded entry is preserved
    /// in the session file.
    pub const CODE_SESSION_RESUME_MODEL_INCOMPATIBLE: &str = "session_resume_model_incompatible";
    /// Resume could not normalize a recorded legacy bare model because it
    /// matches more than one dispatchable route in the collection. The
    /// CLI/config model is kept (fail-closed); the recorded entry is preserved
    /// unchanged in the session file.
    pub const CODE_SESSION_RESUME_ROUTE_AMBIGUOUS: &str = "session_resume_route_ambiguous";
    /// Resume could not normalize a recorded legacy bare model because no
    /// dispatchable route in the collection serves it. The CLI/config model is
    /// kept (fail-closed); the recorded entry is preserved unchanged in the
    /// session file.
    pub const CODE_SESSION_RESUME_ROUTE_MISSING: &str = "session_resume_route_missing";
    /// Resume could not apply a recorded `thinking_level_change` because the
    /// level is incompatible with the active model's thinking budget/support.
    /// The CLI/config thinking level is kept; the recorded entry is preserved
    /// in the session file.
    pub const CODE_SESSION_RESUME_THINKING_INCOMPATIBLE: &str =
        "session_resume_thinking_incompatible";
    /// A requested session could not be reopened for append.
    pub const CODE_SESSION_RESUME_FAILED: &str = "session_resume_failed";
    /// A completed turn could not be durably appended to its active session.
    pub const CODE_SESSION_PERSIST_FAILED: &str = "session_persist_failed";
    // opi-coding-agent bridges (package/config). Package diagnostics carry a
    // dynamic granular code in `details.package_code`; the shared code is stable.
    pub const CODE_PACKAGE_DIAGNOSTIC: &str = "package_diagnostic";
    pub const CODE_PACKAGE_RESOLUTION_FAILED: &str = "package_resolution_failed";
    pub const CODE_CONFIG_PARSE_FAILED: &str = "config_parse_failed";
    pub const CODE_CONFIG_READ_FAILED: &str = "config_read_failed";
    pub const CODE_ADAPTER_PROTOCOL_UNSUPPORTED: &str = "adapter_protocol_unsupported";
    pub const CODE_ADAPTER_KIND_UNSUPPORTED: &str = "adapter_kind_unsupported";
    pub const CODE_ADAPTER_COMMAND_INVALID: &str = "adapter_command_invalid";
    pub const CODE_ADAPTER_STARTUP_FAILED: &str = "adapter_startup_failed";
    pub const CODE_ADAPTER_REGISTRATION_FAILED: &str = "adapter_registration_failed";
    pub const CODE_ADAPTER_HOST_DIAGNOSTIC: &str = "adapter_host_diagnostic";
    /// Evidence capture setup failed before the run; capture is fail-closed.
    pub const CODE_EVIDENCE_SETUP_FAILED: &str = "evidence_setup_failed";
    /// Evidence record emission failed during an active capture lifecycle.
    pub const CODE_EVIDENCE_EMISSION_FAILED: &str = "evidence_emission_failed";
    /// Explicit evidence capture could not be durably finalized.
    pub const CODE_EVIDENCE_FINALIZATION_FAILED: &str = "evidence_finalization_failed";
}

/// Shared filesystem/tool-error taxonomy.
///
/// Each variant maps to a distinct [`code::CODE_TOOL_*`](code) identifier so
/// tool-reported path/filesystem causes are no longer collapsed into
/// [`code::CODE_TOOL_EXECUTION_FAILED`]. Tools construct the relevant variant
/// and call [`FsToolError::to_diagnostic`] to attach a
/// [`crate::tool::ToolDiagnostic`] to the failing [`crate::tool::ToolResult`];
/// the agent loop lifts those into [`Diagnostic`] values at its boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum FsToolError {
    /// A path that should exist was not found.
    NotFound {
        user_path: String,
        resolved_path: Option<PathBuf>,
    },
    /// A path expected to be a regular file was a directory or other type.
    NotAFile { path: PathBuf },
    /// A path expected to be a directory was a file or other type.
    NotADirectory { path: PathBuf },
    /// The process lacks permission to access the path.
    PermissionDenied { path: PathBuf },
    /// The path points at binary content. This taxonomy does not perform content
    /// detection itself.
    BinaryFile { path: PathBuf },
    /// One or more filesystem entry names could not be converted to valid UTF-8.
    /// Carries the count of omitted entries so the diagnostic never has to embed
    /// a lossy (U+FFFD) path string.
    UnsupportedEncoding { omitted_count: usize },
    /// A path resolves outside the workspace under a workspace-only policy.
    /// `symlink_traversed` records whether the escape crossed a symlink/junction
    /// so callers report traversal rather than silently collapsing to the
    /// workspace-boundary denial.
    OutsideWorkspace {
        user_path: String,
        symlink_traversed: bool,
    },
    /// The workspace root itself could not be canonicalized/resolved.
    UnresolvedWorkspaceRoot { source: String },
}

impl FsToolError {
    /// Stable diagnostic code for this cause.
    pub fn code(&self) -> &'static str {
        match self {
            FsToolError::NotFound { .. } => code::CODE_TOOL_PATH_NOT_FOUND,
            FsToolError::NotAFile { .. } => code::CODE_TOOL_NOT_A_FILE,
            FsToolError::NotADirectory { .. } => code::CODE_TOOL_NOT_A_DIRECTORY,
            FsToolError::PermissionDenied { .. } => code::CODE_TOOL_PERMISSION_DENIED,
            FsToolError::BinaryFile { .. } => code::CODE_TOOL_BINARY_FILE,
            FsToolError::UnsupportedEncoding { .. } => code::CODE_TOOL_UNSUPPORTED_ENCODING,
            FsToolError::OutsideWorkspace { .. } => code::CODE_TOOL_OUTSIDE_WORKSPACE,
            FsToolError::UnresolvedWorkspaceRoot { .. } => {
                code::CODE_TOOL_UNRESOLVED_WORKSPACE_ROOT
            }
        }
    }

    /// User-facing, byte-stable cause message. This is also the
    /// [`fmt::Display`] rendering, so `.to_string()` preserves the message tools
    /// emit today (no variant-name prefix leaks into agent-visible text).
    pub fn message(&self) -> String {
        match self {
            FsToolError::NotFound { user_path, .. } => {
                format!("path '{user_path}' does not exist")
            }
            FsToolError::NotAFile { path } => format!("'{}' is not a file", path.display()),
            FsToolError::NotADirectory { path } => {
                format!("'{}' is not a directory", path.display())
            }
            FsToolError::PermissionDenied { path } => {
                format!("permission denied: '{}'", path.display())
            }
            FsToolError::BinaryFile { path } => {
                format!("'{}' appears to be a binary file", path.display())
            }
            FsToolError::UnsupportedEncoding { omitted_count } => {
                if *omitted_count == 1 {
                    "1 entry with a non-UTF-8 name omitted".to_string()
                } else {
                    format!("{omitted_count} entries with non-UTF-8 names omitted")
                }
            }
            FsToolError::OutsideWorkspace { user_path, .. } => {
                format!("path '{user_path}' resolves outside the workspace")
            }
            FsToolError::UnresolvedWorkspaceRoot { source } => {
                format!("cannot resolve workspace root: {source}")
            }
        }
    }

    /// Structured per-cause context payload (becomes `Diagnostic::details` at the
    /// agent-loop lift).
    pub fn context(&self) -> serde_json::Value {
        match self {
            FsToolError::NotFound {
                user_path,
                resolved_path,
            } => {
                let mut obj = serde_json::Map::new();
                obj.insert("user_path".into(), serde_json::json!(user_path));
                if let Some(resolved) = resolved_path {
                    obj.insert(
                        "resolved_path".into(),
                        serde_json::json!(resolved.display().to_string()),
                    );
                }
                serde_json::Value::Object(obj)
            }
            FsToolError::NotAFile { path }
            | FsToolError::NotADirectory { path }
            | FsToolError::PermissionDenied { path }
            | FsToolError::BinaryFile { path } => {
                serde_json::json!({ "path": path.display().to_string() })
            }
            FsToolError::UnsupportedEncoding { omitted_count } => {
                serde_json::json!({ "omitted_count": omitted_count })
            }
            FsToolError::OutsideWorkspace {
                user_path,
                symlink_traversed,
            } => {
                serde_json::json!({ "user_path": user_path, "symlink_traversed": symlink_traversed })
            }
            FsToolError::UnresolvedWorkspaceRoot { source } => {
                serde_json::json!({ "source": source })
            }
        }
    }

    /// Build the tool-owned [`crate::tool::ToolDiagnostic`] carrying this cause.
    pub fn to_diagnostic(&self) -> crate::tool::ToolDiagnostic {
        crate::tool::ToolDiagnostic {
            code: self.code().to_string(),
            message: self.message(),
            context: self.context(),
        }
    }
}

impl fmt::Display for FsToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

const REDACTED: &str = "[REDACTED]";

/// Field names whose full values are redacted in every mode because they
/// carry prompts, tool output, environment blocks, commands, or working
/// directories.
const CONTENT_SENSITIVE_KEYS: &[&str] = &[
    "prompt",
    "prompts",
    "tool_output",
    "tool_result",
    "env",
    "environment",
    "command",
    "args",
    "cwd",
    "body",
    "request_body",
    "response_body",
    "provider_error",
    "headers",
    "stdout",
    "stderr",
    "tool_error",
    "hook_error",
    "trace_error",
    "package_error",
    "package_message",
    "adapter_error",
    // Filesystem/tool taxonomy context: per-cause path fields are scrubbed in
    // Summary mode so the agent-loop diagnostic lift is safe regardless of
    // the absolute-path regex heuristic.
    "path",
    "resolved_path",
    "user_path",
];

/// Heuristic absolute-path detector used in summary mode. Matches Windows drive
/// paths (`C:\`, `D:/`), UNC paths (`\\server`), and common POSIX absolute
/// roots (`/Users/`, `/home/`, `/var/`, ...). The Windows alternative requires a
/// non-alphanumeric boundary before the drive letter so that URLs such as
/// `https://` are not mistaken for drive paths.
static ABSOLUTE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[^A-Za-z0-9])[A-Za-z]:[\\/]|\\\\|/(?:Users|home|root|tmp|var|etc|opt|mnt|private|proc|sys|dev|srv|lib|run|app|data|usr|bin|sbin)/",
    )
    .expect("absolute path redaction regex must compile")
});

static DEFAULT_SECRET_REDACTOR: LazyLock<SecretRedactor> = LazyLock::new(SecretRedactor::default);

/// Redact a structured JSON value for the given mode.
///
/// Both modes scrub known secrets via [`SecretRedactor`] (API keys, bearer
/// tokens, and sensitive field names) and structural content-sensitive fields
/// such as commands, working directories, prompts, and tool output.
/// [`RedactionMode::Summary`] additionally redacts any string value that looks
/// like an absolute path.
pub fn redact(value: &serde_json::Value, mode: RedactionMode) -> serde_json::Value {
    let mut value = value.clone();
    redact_in_place(&mut value, mode);
    value
}

/// Redact a value for public event/session boundaries.
///
/// This is stricter than provider conversion and matches summary diagnostics:
/// tool arguments, paths, commands, env metadata, stdout/stderr-like fields, and
/// recognizable secret values are scrubbed before JSON/RPC/session exposure.
pub fn redact_public_value(value: &serde_json::Value) -> serde_json::Value {
    redact(value, RedactionMode::Summary)
}

/// Scrub an owned public value without copying its parsed strings and containers.
pub(crate) fn redact_public_value_in_place(value: &mut serde_json::Value) {
    redact_in_place(value, RedactionMode::Summary);
}

pub(crate) fn should_redact_public_field(key: &str, text: &str) -> bool {
    is_sensitive_key(key) || should_redact_text(text, RedactionMode::Summary)
}

/// The built-in value and path patterns cannot span an ASCII space or
/// newline. Keep the separator itself for drive paths with a leading boundary.
pub(crate) fn redact_growing_string(key: &str, text: &str, unchanged: usize) -> Option<String> {
    let sensitive = if unchanged == 0 {
        should_redact_public_field(key, text)
    } else {
        let start = text[..unchanged].rfind([' ', '\n']).unwrap_or(0);
        should_redact_text(&text[start..], RedactionMode::Summary)
    };
    sensitive.then(|| REDACTED.to_owned())
}

/// Redact a single string using the same policy as structured details.
pub fn redact_text(text: &str, mode: RedactionMode) -> String {
    if should_redact_text(text, mode) {
        REDACTED
    } else {
        text
    }
    .to_owned()
}

fn redact_in_place(value: &mut serde_json::Value, mode: RedactionMode) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *value = serde_json::Value::String(REDACTED.to_owned());
                } else {
                    redact_in_place(value, mode);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_in_place(item, mode);
            }
        }
        serde_json::Value::String(text) if should_redact_text(text, mode) => {
            *value = serde_json::Value::String(REDACTED.to_owned());
        }
        _ => {}
    }
}

fn should_redact_text(text: &str, mode: RedactionMode) -> bool {
    // Each path pattern needs a slash, a drive separator, or a UNC prefix.
    DEFAULT_SECRET_REDACTOR.matches_value_pattern(text)
        || (matches!(mode, RedactionMode::Summary)
            && (text.contains('/') || text.contains(":\\") || text.contains(r"\\"))
            && ABSOLUTE_PATH_RE.is_match(text))
}

fn is_sensitive_key(key: &str) -> bool {
    CONTENT_SENSITIVE_KEYS
        .iter()
        .any(|sensitive| sensitive.eq_ignore_ascii_case(key))
        || DEFAULT_SECRET_REDACTOR.is_sensitive_field(key)
}

/// Resolve a tool-owned diagnostic code string (carried on a
/// [`crate::tool::ToolDiagnostic`]) to its stable `&'static str` identifier,
/// defaulting to [`code::CODE_TOOL_EXECUTION_FAILED`] for unrecognized codes.
///
/// Each tool-owned `ToolDiagnostic` is lifted into a [`Diagnostic`] at the
/// agent-loop boundary. `Diagnostic::code` is `&'static
/// str` by design (a stable identifier constructed from known literals); this
/// bridge lets the lift preserve the per-cause code without relaxing that
/// invariant to an owned string.
///
/// [`code::CODE_TOOL_UNKNOWN`] and [`code::CODE_TOOL_VALIDATION_FAILED`] are
/// intentionally excluded: those codes are emitted directly by the agent loop
/// (unknown-tool and schema-validation paths), never via a `ToolDiagnostic`.
pub fn resolve_tool_code(raw: &str) -> &'static str {
    match raw {
        code::CODE_TOOL_PATH_NOT_FOUND => code::CODE_TOOL_PATH_NOT_FOUND,
        code::CODE_TOOL_NOT_A_FILE => code::CODE_TOOL_NOT_A_FILE,
        code::CODE_TOOL_NOT_A_DIRECTORY => code::CODE_TOOL_NOT_A_DIRECTORY,
        code::CODE_TOOL_PERMISSION_DENIED => code::CODE_TOOL_PERMISSION_DENIED,
        code::CODE_TOOL_BINARY_FILE => code::CODE_TOOL_BINARY_FILE,
        code::CODE_TOOL_UNSUPPORTED_ENCODING => code::CODE_TOOL_UNSUPPORTED_ENCODING,
        code::CODE_TOOL_OUTSIDE_WORKSPACE => code::CODE_TOOL_OUTSIDE_WORKSPACE,
        code::CODE_TOOL_UNRESOLVED_WORKSPACE_ROOT => code::CODE_TOOL_UNRESOLVED_WORKSPACE_ROOT,
        code::CODE_TOOL_EXECUTION_FAILED => code::CODE_TOOL_EXECUTION_FAILED,
        // Unrecognized (incl. forward-compat or provider/extension-defined) codes
        // collapse to the generic tool-execution-failed identifier.
        _ => code::CODE_TOOL_EXECUTION_FAILED,
    }
}

// ---------------------------------------------------------------------------
// Classification bridges: map provider and agent-loop errors into Diagnostics.
// ---------------------------------------------------------------------------

/// Remediation hint attached to authentication failures.
const ACTION_CHECK_CREDENTIALS: &str = "check the API key or provider credentials";
/// Remediation hint attached to rate-limited responses.
const ACTION_SLOW_DOWN: &str = "reduce request frequency or wait for the retry-after delay";

/// Classify a [`opi_ai::provider::ProviderError`] into a [`Diagnostic`].
///
/// The provider taxonomy itself lives in `opi-ai` (`ProviderError::category`);
/// this bridge only fixes the diagnostic `severity`, `code`, and `source` for
/// each category. Runtime behavior is unchanged — the error is still returned
/// as-is; this only describes how it would be surfaced diagnostically.
impl From<&opi_ai::provider::ProviderError> for Diagnostic {
    fn from(error: &opi_ai::provider::ProviderError) -> Self {
        use opi_ai::provider::ProviderError;
        match error {
            ProviderError::StreamFailure(failure) => Self::from(failure.cause()),
            ProviderError::RateLimited { retry_after_ms } => Diagnostic::new(
                Severity::Warning,
                code::CODE_PROVIDER_RATE_LIMITED,
                SOURCE_PROVIDER,
                "rate limited by provider",
            )
            .details_option(retry_after_ms.map(|ms| serde_json::json!({ "retry_after_ms": ms })))
            .action(ACTION_SLOW_DOWN),
            ProviderError::Timeout => Diagnostic::new(
                Severity::Warning,
                code::CODE_PROVIDER_TIMEOUT,
                SOURCE_PROVIDER,
                "provider request timed out",
            ),
            ProviderError::RequestFailed(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "provider request failed",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::CallbackPhase(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "provider callback phase failed",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::StrictToolLimits { detail } => Diagnostic::new(
                Severity::Warning,
                code::CODE_PROVIDER_STRICT_DOWNGRADE,
                SOURCE_PROVIDER,
                "provider strict tool limits exceeded",
            )
            .details(
                serde_json::json!({ "reason": "strict_tool_limits_exceeded", "detail": detail }),
            ),
            ProviderError::UnknownModel {
                provider_id,
                model_id,
            } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "unknown provider model",
            )
            .details(serde_json::json!({
                "provider_id": provider_id,
                "model_id": model_id,
            })),
            ProviderError::StreamError(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_STREAM_ERROR,
                SOURCE_PROVIDER,
                "provider stream failed",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::AuthFailed(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_AUTH_FAILED,
                SOURCE_PROVIDER,
                "provider authentication failed",
            )
            .details(serde_json::json!({ "provider_error": message }))
            .action(ACTION_CHECK_CREDENTIALS),
            ProviderError::CredentialNeeded { provider_id } => Diagnostic::new(
                Severity::Warning,
                code::CODE_PROVIDER_CREDENTIAL_NEEDED,
                SOURCE_PROVIDER,
                "credential needed for provider",
            )
            .details(serde_json::json!({ "provider_id": provider_id }))
            .action("run `/login <provider>` to authenticate"),
            ProviderError::CredentialRevoked { provider_id } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CREDENTIAL_REVOKED,
                SOURCE_PROVIDER,
                "credential revoked by provider",
            )
            .details(serde_json::json!({ "provider_id": provider_id }))
            .action("re-login required via `/login <provider>`"),
            ProviderError::AccountIdMissing { provider_id } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_AUTH_FAILED,
                SOURCE_PROVIDER,
                "provider credential is missing its account id",
            )
            .details(serde_json::json!({ "provider_id": provider_id }))
            .action("re-login required via `/login <provider>`"),
            ProviderError::Network(message) => Diagnostic::new(
                Severity::Warning,
                code::CODE_PROVIDER_NETWORK,
                SOURCE_PROVIDER,
                "provider network or transport error",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::Config(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CONFIG,
                SOURCE_PROVIDER,
                "invalid provider configuration",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::MissingWireRoute {
                provider_id,
                wire_api,
            } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CONFIG,
                SOURCE_PROVIDER,
                "provider model wire route is missing",
            )
            .details(serde_json::json!({
                "provider_id": provider_id,
                "wire_api": wire_api.to_string(),
            })),
            ProviderError::WireCompatMismatch {
                model_id,
                wire_api,
                compat_wire,
            } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CONFIG,
                SOURCE_PROVIDER,
                "provider model wire compatibility mismatch",
            )
            .details(serde_json::json!({
                "model_id": model_id,
                "wire_api": wire_api.to_string(),
                "compat_wire": compat_wire.to_string(),
            })),
            ProviderError::ProviderSide(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_SIDE,
                SOURCE_PROVIDER,
                "provider returned an error response",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::ServiceFault {
                status,
                error_name,
                retry_after_ms,
                ..
            } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_SIDE,
                SOURCE_PROVIDER,
                "provider returned a service error response",
            )
            .details(serde_json::json!({
                "status": status,
                "error_name": error_name,
                "retry_after_ms": retry_after_ms,
            })),
            ProviderError::UnsupportedCapability(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CAPABILITY_INVALID,
                SOURCE_PROVIDER,
                "provider does not support this capability",
            )
            .details(serde_json::json!({ "provider_error": message })),
            ProviderError::Cancelled => Diagnostic::new(
                Severity::Info,
                code::CODE_PROVIDER_CANCELLED,
                SOURCE_PROVIDER,
                "provider request cancelled",
            ),
            ProviderError::LoginCancelled { provider_id } => Diagnostic::new(
                Severity::Info,
                code::CODE_PROVIDER_CANCELLED,
                SOURCE_PROVIDER,
                "provider login cancelled",
            )
            .details(serde_json::json!({ "provider_id": provider_id })),
        }
    }
}

/// Classify an [`crate::loop_types::AgentError`] into a [`Diagnostic`].
///
/// `AgentError::Provider`/`AuthFailed` map onto the provider vocabulary; tool
/// and hook failures carry their own sources; cancellation is informational
/// (harness/user-initiated, not a failure); the max-turns guard is a warning.
impl From<&crate::loop_types::AgentError> for Diagnostic {
    fn from(error: &crate::loop_types::AgentError) -> Self {
        use crate::loop_types::AgentError;
        match error {
            AgentError::Provider(failure) => Diagnostic::from(failure.provider_error()),
            AgentError::AuthFailed(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_AUTH_FAILED,
                SOURCE_PROVIDER,
                "provider authentication failed",
            )
            .details(serde_json::json!({ "provider_error": message }))
            .action(ACTION_CHECK_CREDENTIALS),
            AgentError::CredentialNeeded { provider_id } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CREDENTIAL_NEEDED,
                SOURCE_PROVIDER,
                format!("credential needed for '{provider_id}' — run /login {provider_id}"),
            )
            .details(serde_json::json!({ "credential_needed_for": provider_id }))
            .action(format!("run /login {provider_id}")),
            AgentError::CredentialRevoked { provider_id } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CREDENTIAL_REVOKED,
                SOURCE_PROVIDER,
                format!("credential revoked for '{provider_id}' — login required"),
            )
            .details(serde_json::json!({ "credential_revoked_for": provider_id }))
            .action(format!("run /login {provider_id} to re-authenticate")),
            AgentError::AccountIdMissing { provider_id } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_AUTH_FAILED,
                SOURCE_PROVIDER,
                format!(
                    "credential for '{provider_id}' is missing its account id — run /login {provider_id}"
                ),
            )
            .details(serde_json::json!({ "provider_id": provider_id }))
            .action(format!("run /login {provider_id} to re-authenticate")),
            AgentError::Hook(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_HOOK_FAILED,
                SOURCE_AGENT,
                "hook failed",
            )
            .details(serde_json::json!({ "hook_error": message })),
            AgentError::InvalidContinuation(reason) => Diagnostic::new(
                Severity::Error,
                code::CODE_INVALID_CONTINUATION,
                SOURCE_AGENT,
                reason.to_string(),
            ),
            AgentError::Cancelled => Diagnostic::new(
                Severity::Info,
                code::CODE_AGENT_CANCELLED,
                SOURCE_AGENT,
                "agent run cancelled",
            ),
            AgentError::Tool(error) => Diagnostic::new(
                Severity::Error,
                code::CODE_TOOL_FAILED,
                SOURCE_TOOL,
                match error {
                    crate::tool::ToolError::ExecutionFailed(_) => "tool execution failed",
                    crate::tool::ToolError::Cancelled => "tool execution was cancelled",
                    crate::tool::ToolError::PartialSideEffect(_) => {
                        "tool execution ended with a partial side effect"
                    }
                    crate::tool::ToolError::CleanupUnknown(_) => {
                        "tool execution cleanup could not be confirmed"
                    }
                },
            ),
            AgentError::MaxTurnsExceeded(max_turns) => Diagnostic::new(
                Severity::Warning,
                code::CODE_AGENT_MAX_TURNS_EXCEEDED,
                SOURCE_AGENT,
                format!("max turns exceeded ({max_turns})"),
            )
            .details(serde_json::json!({ "max_turns": max_turns }))
            .action("increase the caller-configured turn budget or narrow the task"),
            AgentError::EvidenceSetup(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_EVIDENCE_SETUP_FAILED,
                SOURCE_AGENT,
                "evidence setup failed",
            )
            .details(serde_json::json!({ "evidence_error": message }))
            .action("check the evidence capture destination is writable"),
            AgentError::EvidenceFinalization(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_EVIDENCE_FINALIZATION_FAILED,
                SOURCE_AGENT,
                "evidence finalization failed",
            )
            .details(serde_json::json!({ "evidence_error": message }))
            .action("check evidence capture completeness and destination durability"),
            AgentError::SessionResume(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_SESSION_RESUME_FAILED,
                SOURCE_SESSION,
                "session resume failed",
            )
            .details(serde_json::json!({ "session_error": message }))
            .action("verify the requested session still exists and is writable"),
            AgentError::SessionPersist(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_SESSION_PERSIST_FAILED,
                SOURCE_SESSION,
                "session persistence failed",
            )
            .details(serde_json::json!({ "session_error": message }))
            .action("verify the active session is writable and retry the turn"),
            AgentError::InvalidModelSpec { spec } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CONFIG,
                SOURCE_PROVIDER,
                "invalid provider:model selection",
            )
            .details(serde_json::json!({ "model_spec": spec })),
            AgentError::UnknownProvider { provider } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CONFIG,
                SOURCE_PROVIDER,
                format!("unknown provider '{provider}'"),
            ),
            AgentError::UnknownModel { provider, model } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CONFIG,
                SOURCE_PROVIDER,
                format!("unknown model '{model}' for provider '{provider}'"),
            ),
            AgentError::RouteNotDispatchable { provider } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_CAPABILITY_INVALID,
                SOURCE_PROVIDER,
                format!("provider route not dispatchable for '{provider}'"),
            )
            .details(serde_json::json!({ "provider": provider }))
            .action("check provider configuration and credentials"),
            AgentError::RequestRouteMismatch {
                request_model,
                route_provider,
                route_model,
            } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "provider request model does not match the resolved route",
            )
            .details(serde_json::json!({
                "request_model": request_model,
                "route_provider": route_provider,
                "route_model": route_model,
            })),
            AgentError::CredentialTerminated { provider } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_AUTH_FAILED,
                SOURCE_PROVIDER,
                "credential failure terminated the prepared provider call",
            )
            .details(serde_json::json!({ "provider": provider }))
            .action("obtain a current credential before starting another call"),
            AgentError::AttemptAlreadyActive => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "a prepared provider attempt is already active",
            ),
            AgentError::RetryNotReady { retry_ready_in_ms } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "an admitted provider retry was started before its wait elapsed",
            )
            .details(serde_json::json!({ "retry_ready_in_ms": retry_ready_in_ms })),
            AgentError::CallSealed { seal } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_REQUEST_FAILED,
                SOURCE_PROVIDER,
                "the prepared provider call no longer admits attempts",
            )
            .details(serde_json::json!({ "seal": seal.as_str() })),
            AgentError::ProviderProtocol { detail } => Diagnostic::new(
                Severity::Error,
                code::CODE_PROVIDER_STREAM_ERROR,
                SOURCE_PROVIDER,
                "provider stream violated the terminal-event contract",
            )
            .details(serde_json::json!({ "detail": detail })),
            AgentError::InvalidNextTurnCandidate(reason) => Diagnostic::new(
                Severity::Error,
                code::CODE_HOOK_FAILED,
                SOURCE_AGENT,
                "invalid next-turn candidate state",
            )
            .details(serde_json::json!({ "candidate_error": reason.to_string() })),
            AgentError::InvalidArmedRun => Diagnostic::new(
                Severity::Error,
                code::CODE_HOOK_FAILED,
                SOURCE_AGENT,
                "armed run does not match this Agent's latest generation",
            ),
            AgentError::InvalidToolRegistration(message) => Diagnostic::new(
                Severity::Error,
                code::CODE_TOOL_FAILED,
                SOURCE_TOOL,
                "invalid trusted tool registration",
            )
            .details(serde_json::json!({ "registration_error": message })),
        }
    }
}

impl Diagnostic {
    /// Like [`Diagnostic::details`] but takes an `Option`, leaving details
    /// unset when `None`. Used by classification bridges that only attach
    /// details for some variants.
    fn details_option(self, details: Option<serde_json::Value>) -> Self {
        match details {
            Some(value) => self.details(value),
            None => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_constant_is_stable() {
        assert_eq!(REDACTED, "[REDACTED]");
    }

    #[test]
    fn content_sensitive_keys_match_case_insensitively() {
        assert!(is_sensitive_key("prompt"));
        assert!(is_sensitive_key("TOOL_OUTPUT"));
        assert!(is_sensitive_key("Env"));
        assert!(is_sensitive_key("API_KEY"));
        assert!(!is_sensitive_key("endpoint"));
    }

    #[test]
    fn fs_tool_error_codes_are_stable_literals() {
        assert_eq!(code::CODE_TOOL_PATH_NOT_FOUND, "tool_path_not_found");
        assert_eq!(code::CODE_TOOL_NOT_A_FILE, "tool_not_a_file");
        assert_eq!(code::CODE_TOOL_NOT_A_DIRECTORY, "tool_not_a_directory");
        assert_eq!(code::CODE_TOOL_PERMISSION_DENIED, "tool_permission_denied");
        assert_eq!(code::CODE_TOOL_BINARY_FILE, "tool_binary_file");
        assert_eq!(
            code::CODE_TOOL_UNSUPPORTED_ENCODING,
            "tool_unsupported_encoding"
        );
        assert_eq!(code::CODE_TOOL_OUTSIDE_WORKSPACE, "tool_outside_workspace");
        assert_eq!(
            code::CODE_TOOL_UNRESOLVED_WORKSPACE_ROOT,
            "tool_unresolved_workspace_root"
        );
    }

    #[test]
    fn fs_tool_error_taxonomy_maps_each_variant_to_its_code() {
        use std::path::PathBuf;
        let cases: Vec<(FsToolError, &str)> = vec![
            (
                FsToolError::NotFound {
                    user_path: "a/b.txt".into(),
                    resolved_path: None,
                },
                code::CODE_TOOL_PATH_NOT_FOUND,
            ),
            (
                FsToolError::NotAFile {
                    path: PathBuf::from("a"),
                },
                code::CODE_TOOL_NOT_A_FILE,
            ),
            (
                FsToolError::NotADirectory {
                    path: PathBuf::from("a"),
                },
                code::CODE_TOOL_NOT_A_DIRECTORY,
            ),
            (
                FsToolError::PermissionDenied {
                    path: PathBuf::from("a"),
                },
                code::CODE_TOOL_PERMISSION_DENIED,
            ),
            (
                FsToolError::BinaryFile {
                    path: PathBuf::from("a"),
                },
                code::CODE_TOOL_BINARY_FILE,
            ),
            (
                FsToolError::UnsupportedEncoding { omitted_count: 2 },
                code::CODE_TOOL_UNSUPPORTED_ENCODING,
            ),
            (
                FsToolError::OutsideWorkspace {
                    user_path: "../escape".into(),
                    symlink_traversed: false,
                },
                code::CODE_TOOL_OUTSIDE_WORKSPACE,
            ),
            (
                FsToolError::UnresolvedWorkspaceRoot {
                    source: "io error".into(),
                },
                code::CODE_TOOL_UNRESOLVED_WORKSPACE_ROOT,
            ),
        ];
        for (err, expected_code) in cases {
            assert_eq!(err.code(), expected_code, "variant code mismatch");
            assert!(
                !err.message().is_empty(),
                "variant message must be non-empty"
            );
            let diag = err.to_diagnostic();
            assert_eq!(diag.code, expected_code);
            assert_eq!(diag.message, err.message());
        }
    }
}
