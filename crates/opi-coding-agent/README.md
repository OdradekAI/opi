# opi-coding-agent

[![Crates.io](https://img.shields.io/crates/v/opi-coding-agent.svg)](https://crates.io/crates/opi-coding-agent)
[![Docs.rs](https://docs.rs/opi-coding-agent/badge.svg)](https://docs.rs/opi-coding-agent)

> The `opi` binary and embeddable coding harness.

[Simplified Chinese](README.zh.md) | [opi workspace](../../README.md)

`opi-coding-agent` produces the `opi` CLI and an embeddable `CodingHarness`:
an interactive ratatui TUI, one-shot text and NDJSON modes, an RPC harness,
eight built-in tools, and session/config/package handling.

## Status

Current crate version: `0.8.4`, inherited from the workspace package version.

This crate connects `opi-ai`, `opi-agent`, `opi-protocol`, and `opi-tui` into a
terminal coding agent. It provides:

- the `opi` CLI binary;
- interactive ratatui TUI mode;
- one-shot text mode and `--json` NDJSON mode;
- `--rpc` JSONL command/event mode;
- model, session, branch, and session-tree pickers;
- image attachments through `--image` and `/image`;
- session list/resume/fork/delete commands;
- eight built-in tools;
- pluggable `command.execute` routing for `bash`, with capability permissions
  and fail-closed external adapters;
- config, context-file loading, session persistence, compaction, retry, usage,
  cost summaries, package/resource discovery, diagnostics, opt-in traces, an
  OS-keychain credential store, and interactive OAuth login/logout.

The workspace package version is `0.8.4`. This checkout may also contain
unreleased changes; see [CHANGELOG.md](../../CHANGELOG.md) for the delta.

opi hardens existing surfaces rather than adding new core workflows: typed
filesystem-tool failures, explicit read/bash truncation, bounded gitignore-aware
navigation, failed tool results visible to provider adapters, redacted
provider auth/config diagnostics, and session cost summaries omitted when any
turn has unknown usage or pricing is unknown.

The crate is usable as a library through `CodingHarness`, but most users should
start with the CLI.

## Install

```sh
cargo install opi-coding-agent
opi --version
```

Pre-built binaries are attached to
[GitHub Releases](https://github.com/OdradekAI/opi/releases).

## Quick Start

```sh
export ANTHROPIC_API_KEY=sk-ant-...

# Interactive TUI
opi

# One prompt, assistant text to stdout
opi "Find TODO comments in this repository."

# NDJSON event stream
opi --json "Summarize this workspace."

# Select a provider/model
opi -m openai:gpt-4o "Explain crates/opi-coding-agent/src/main.rs"

# Attach images to the first prompt
opi --image screenshot.png "Review this screenshot."

# Allow write/edit/bash in non-interactive automation
opi --allow-mutating "Update the README."
```

Put CLI options before the prompt. Use `--` before a prompt that starts with `-`.

Inside the interactive TUI, manage stored OAuth credentials with:

```text
/login anthropic
/login github-copilot
/login openai-codex
/login openrouter
/logout <provider>
```

## CLI Commands and Flags

Run `opi --help` for the exact current surface. Important commands and flags:

| Command / flag | Purpose |
|----------------|---------|
| `[PROMPT]...` | Non-empty positional prompt selects one-shot text mode. |
| `-m, --model <SPEC>` | Model spec such as `anthropic:claude-sonnet-4-5-20250514`. |
| `-c, --config <FILE>` | Explicit TOML config file; it must exist. |
| `-s, --system <FILE>` | Append a user system prompt file to the built-in coding prompt. |
| `--non-interactive` | Force one-shot text mode; prompt text is still required. |
| `--json` | Emit NDJSON session/agent events to stdout. |
| `--json-compact` | Compact `--json`: text and thinking deltas omit cumulative content. |
| `--rpc` | Start bidirectional JSONL command/event mode over stdin/stdout. |
| `--allow-mutating` | Allow `write`, `edit`, and `bash` outside interactive mode. |
| `--execution-strategy <fixed\|rules\|model>` | Select the `command.execute` routing strategy. |
| `--execution-backend <local\|ADAPTER_ID>` | Select the fixed execution backend or override the configured backend. |
| `--trust` / `--no-trust` | One-shot project-trust override for the session; mutually exclusive. |
| `--tools <TOOLS>` | Comma-separated built-in tool allowlist. |
| `--no-tools` | Disable all tools. |
| `--no-builtin-tools` | Disable built-in tools; the Reference Product does not register extension tool contributions. |
| `--image <PATH>` | Attach one image to the initial prompt; repeatable. |
| `--list-models` | List models exposed by configured providers and exit. |
| `--offline` | Disable automatic network refresh of model catalogs. |
| `--refresh-models [--force]` | Refresh public catalogs and the configured OpenRouter account catalog. Add `--force` to bypass the four-hour public catalog interval. |
| `--list-sessions` | List stored sessions and exit. |
| `--resume <ID>` | Resume a stored session. |
| `--fork <ID>` | Fork a stored session into a new session. |
| `--delete-session <ID>` | Delete a stored session and exit. |
| `--export-session <ID\|PATH>` | Export a session as markdown or JSON to a local file. |
| `--format <md\|json>` | Output format for `--export-session`. |
| `--output <FILE>` | Output path for `--export-session`. |
| `--full-tree` | Export the full session tree, not just the active branch. |
| `--exclude-tool-output` | Omit tool output from the export. |
| `--exclude-thinking` | Omit thinking content from the export. |
| `--redact <summary\|verbose\|none>` | Redaction mode for `--export-session`. |
| `--generate-completion <SHELL>` | Generate completion for `bash`, `zsh`, `fish`, `powershell`, or `elvish`. |
| `--trace <PATH>` | Write opt-in evidence (`evidence.jsonl` + `manifest.json`) for interactive, non-interactive text, JSON, and RPC runs. |
| `-v, --verbose` | Enable debug tracing. |
| `doctor [--json] [--scope ...]` | Local, network-free health check. |
| `package <add|remove|list|doctor|enable|disable>` | Manage local/git extension packages and executable-package activation. |

## Providers

`opi --refresh-models` checks the public Pi 1.6.1-compatible catalog for each
configured `anthropic`, `openai`, `github-copilot`, and `openai-codex` provider.
It sends provider IDs and cache validators to `pi.dev`. Catalog checks use
credential presence, so expired login tokens can stay in the keychain until a
model call needs them.

The user config directory holds the atomic `remote-models.json` cache.
Terminal and RPC sessions start from this cache and check the public catalogs
in the background when due. The refresh can run for up to 15 seconds and
ends when the foreground mode exits. Published chat metadata is available
for subsequent model selection in that session and uses the provider's
configured protocol, endpoint, and headers. `--offline` or the presence of
`PI_OFFLINE` turns off automatic catalog network work, including Radius
catalog lookup. `--list-models` and single-prompt runs use the local public
catalog. Prompts can still use their configured model endpoints.
A network failure keeps the last usable catalog. If the service withdraws
a provider catalog, the next list or session uses the bundled models.

OpenRouter checks the public shard and then calls `/models/user` using the
configured OpenRouter API base and key. An existing keychain key takes
precedence over `OPENROUTER_API_KEY` or the configured `api_key_env`. Online
terminal and RPC startup check the account catalog in the background. A
successful terminal login also starts an account check. `--offline` and
`PI_OFFLINE` skip the automatic checks. Each account check requests the
public shard without a cache validator before requesting `/models/user`.

The resulting chat models, account limits, and prices are available offline
for the same key and endpoint. Before the first successful refresh for a key
and endpoint, opi offers the bundled OpenRouter chat catalog. Open the model
picker again in the OpenRouter session to select a published model. Reopen a
session bound to the previous account after changing keys. If a server returns
401, 403 or 404 from `/models/user`, opi saves the public model list for that
key and endpoint. Other request failures and cancellations preserve the
previous snapshot.

| Prefix | Backend | Default credentials/config |
|--------|---------|----------------------------|
| `anthropic:` | `AnthropicProvider` | `ANTHROPIC_API_KEY` |
| `openai:` | `OpenAiResponsesProvider` | `OPENAI_API_KEY` |
| `openai-responses:` | `OpenAiResponsesProvider` | `OPENAI_API_KEY` |
| `openrouter:` | OpenRouter Chat Completions and Messages | [Migrated Pi key](#migrating-a-pi-openrouter-account), `/login openrouter`, or `OPENROUTER_API_KEY` |
| `mistral:` | Mistral profile | `MISTRAL_API_KEY` |
| `google:` | Gemini with the embedded Google chat catalog | `GEMINI_API_KEY` |
| `amazon-bedrock:` | `BedrockProvider` under its canonical id | `AWS_BEARER_TOKEN_BEDROCK`, AWS signing credentials, or a shared AWS profile |
| `azure:` | `AzureCatalogProvider` for Responses and Chat Completions | `AZURE_OPENAI_API_KEY` and a configured endpoint, `AZURE_OPENAI_BASE_URL` or `AZURE_OPENAI_RESOURCE_NAME` |
| `google-vertex:` | Vertex AI with the embedded chat catalog | `GOOGLE_CLOUD_API_KEY` for Express, or ADC / `VERTEX_ACCESS_TOKEN` with project and location |
| `github-copilot:` | Embedded opi catalog mapped across Anthropic Messages, OpenAI Chat Completions and OpenAI Responses | OS keychain via `/login github-copilot` |
| `openai-codex:` | Embedded opi catalog on the dedicated Codex Responses route | [Migrated Pi account](#migrating-a-pi-openai-codex-account) or OS keychain via `/login openai-codex` |
| `radius:` | Gateway catalog on the Pi Messages route | [Migrated Pi account](#migrating-a-pi-radius-profile), OS keychain via `/login radius`, or `RADIUS_API_KEY` |
| configured profile | OpenAI-compatible profile | profile-specific `api_key_env`, `base_url`, and model list |

Provider credential env names, base URLs, and proxies can be
overridden in config.

`openai:` and `openai-responses:` use the same embedded OpenAI chat catalog
and send `POST /v1/responses`. Each reads its own provider configuration.
Set `base_url` to the endpoint's origin or to its `/v1` API prefix. Use a
qualified model ID such as `openai:chat-latest` to select the provider.

Select Azure models by catalog ID, for example `azure:gpt-6.1-terra`.
Set `AZURE_OPENAI_DEPLOYMENT_NAME_MAP=gpt-6.1-terra=terra-prod` when the
resource uses a different deployment name. Separate multiple mappings with
commas. Replace `[providers.azure].deployments` with this mapping and update
default model selections to catalog IDs. `[providers.azure].endpoint` and
`api_version` take precedence over their corresponding environment variables.

The Google runtime and `--list-models` use the same embedded 23-model catalog.
Select a catalog ID such as `google:gemini-pro-latest`. To route requests through
a proxy, set `[providers.google].base_url` to its origin or path prefix. The route
appends `/v1beta/models/{id}:streamGenerateContent?alt=sse`.

Vertex runtime and `--list-models` share the same embedded 13-model catalog.
Remove `[providers.google-vertex].models` and select a current model in
`[defaults].model`, such as `google-vertex:gemini-3.1-pro-preview`. Express
uses `GOOGLE_CLOUD_API_KEY` and the publisher collection. For Bearer
authentication via ADC or `VERTEX_ACCESS_TOKEN`, set both `project` and
`location` under `[providers.google-vertex]`. A `base_url` host or path prefix
routes either mode through a proxy. The CLI adds the project and location path
for Bearer calls.

### Canonical provider ids and legacy reference migration (task 20.34)

The provider prefixes are canonical (`google`, `google-vertex`,
`amazon-bedrock`). Legacy references still load: `[providers.gemini]`,
`[providers.vertex]` and `[providers.bedrock]` config blocks and
`defaults.model` specs with the old prefixes migrate in memory at load —
adoption when the canonical block is unconfigured, a recorded conflict
(canonical wins, legacy ignored) when both are explicit, and the whole pass
is reentrant. No config file is rewritten. Credential-store account keys
follow the same shape: `resolve_account_reference` probes the canonical key
first with a metadata-only legacy fallback, both-present conflicts are
detected before any copy, and `switch_provider_account` is the explicit,
never-overwriting switch. The historical adapter ids (`gemini`, `vertex`,
`bedrock`) remain internal to their adapters and are never registered as
dispatchable aliases.

### Custom mapped providers

`[providers.custom.<id>]` defines one mapped provider with one shared
credential source and auth scheme; provider `api` and `base_url` are defaults,
while model values take precedence.

```toml
[providers.custom.acme]
name = "Acme"
base_url = "https://api.acme.example"
api_key_env = "ACME_API_KEY"
auth_scheme = "bearer"
api = "openai-completions"

[[providers.custom.acme.models]]
id = "chat"
display_name = "Acme Chat"
context_window = 128000
max_output_tokens = 16384
thinking_level_map = { low = true, high = "high", max = false }
```

Custom models may use only `anthropic-messages`, `openai-completions`, or
`openai-responses`; thinking maps encode identity as `true`, unsupported as
`false`, or a wire value as a string. Model `api` and `base_url` override
provider defaults. A model can also declare capabilities, wire-tagged
`compat`, base pricing, and strictly ascending `pricing.tiers`.
Compatibility metadata is wire-tagged, pricing tiers apply only when input
tokens are strictly greater than `input_tokens_above`, and provider-managed
authentication headers are reserved. The subscription-only
`openai-codex-responses` wire cannot be selected by custom TOML.

For requests through the coding agent, the provider and its model can each
define a `headers` table. The selected model's values take precedence over
provider values. Per-call options can override values or remove them with
`null` before the header transform. For example, a header value
`tenant-${ACME_TENANT}` expands the variable for the selected credential
on each call. Both `$NAME` and `${NAME}` work inside values. Use `$$` for a
literal dollar sign and `$!` for a literal exclamation mark. A leading `!` is
literal text.

`api_key_env` names the ambient API-key variable. The normal lookup tries
the stored key before that variable.
Embedded applications can supply `Request::with_auth_env` for one call. Those
values take precedence over the stored credential's scoped values and ambient
values. An empty override falls back to ambient lookup. An unresolved header
variable fails before the provider sends a request. The credential and
resolved header values are reused across retries of that call. Standalone
adapters returned by `build_provider` or `build_provider_with_resolver` use
the validated provider header strings.

For a mapped custom route, use `Request::with_auth_api_key` to supply a key for
one Models chat call, or `ChatAuthOptions::api_key` to inspect the same choice.
An explicit key bypasses the store and resolves required header variables from
the call's environment overrides and ambient values. An explicit empty key
leaves that lookup unconfigured and the call fails before a model request.

Custom `openai-responses` models generate session affinity by default. Set
`prompt_cache_key_mode` under the model's `compat` to `auto`, `enabled`, or
`disabled`. `disabled` suppresses the generated cache key. Set
`send_session_id_header = false` to suppress the generated key and headers for
that mapped model. [Responses affinity formats](../opi-ai/docs/providers.md)

For a custom provider that serves only `openai-responses` models, set explicit
`session-id` or `x-client-request-id` values in its `headers` table. Use
lowercase names to replace the generated values directly. These overrides
apply to the HTTP fields, and cache keys still derive from the session ID.

For a custom provider that serves only `anthropic-messages` models, set
`anthropic-beta` in its `headers` table to select a comma-separated feature
list. SDK model and call options can replace or remove it. Authentication and
transport fields follow the provider's admission rules.

Set `supports_message_threads = true` in an Anthropic Messages model's
`compat` when its gateway supports the thread field. Use `false` to opt out.
[Anthropic message threads](../opi-ai/docs/providers.md#anthropic-message-threads)

### Migrating a Pi Radius profile

Run `opi --list-models` or start opi to adopt a saved `radius` profile.
Opi reads the user-level Pi directory at `~/.pi/agent` or the absolute path
in `PI_CODING_AGENT_DIR`. It brings over the gateway from `models.json`
and the Radius selection from `settings.json`. Opi model selection settings
and command-line flags take precedence.

The offline list restores Pi's saved Radius catalog, including an empty
catalog. If Pi has no saved catalog, opi uses the chat models in the old
OAuth entry. Opi saves its own copy. A long-lived session on Radius refreshes
the directory on startup, with a five-second wait budget. A single-prompt invocation
can use its cached selection. Set `PI_OFFLINE=1` to suppress the startup
refresh. An explicitly submitted prompt still requires access to its model.

For a usable saved OAuth account or literal API key, migration needs a
working OS keychain. Opi checks `auth.json` first and uses `oauth.json` or
the legacy settings API key when `auth.json` is absent. An account already
in the keychain for the same gateway takes precedence. Credentials and model
endpoints stay bound to that gateway's origin. Opi keeps the original Pi
files and resumes using its own settings and cache once they are adopted.
Explicit logout keeps the old account from being imported again.

An adopted account can make its first request without manual import or a
new sign-in. If the gateway revokes the saved account or its refresh token,
sign in on the same gateway with `/login radius`. A locked or unavailable
keychain must be made available for OAuth to persist. Pi-specific aliases
for custom Radius provider IDs are outside this migration path. Once opi
starts rotating credentials, continue using the account in opi to avoid
reusing an old Pi refresh token.

### Migrating a Pi GitHub Copilot account

Run `opi --list-models` or start an opi session to use a saved Pi
`github-copilot` OAuth account. Opi reads `auth.json` in the user-level
`~/.pi/agent` directory or the absolute path in `PI_CODING_AGENT_DIR`.
It checks legacy `oauth.json` only when `auth.json` is absent.

Opi brings the account and its chat and classifier lists into the OS
keychain. The model list works offline, including with an expired access
token. An existing opi account takes precedence. For a migrated account,
opi can use Pi's saved Copilot model or pick an available Copilot model
when no opi setting or command line option supplies the model.

The first online request refreshes a token when needed. A usable GitHub
grant needs no new sign-in. If GitHub revokes that grant, sign in with
`/login github-copilot`. Opi leaves the Pi files in place. After you
explicitly log out in opi, it keeps that account signed out on reopen.

If you use Pi with `COPILOT_GITHUB_TOKEN`, keep it set when starting opi.
With only Copilot configured, opi uses the saved Pi Copilot model when
available or starts on `github-copilot:gpt-6.1-sol`. An explicit opi model
or a configured implicit Anthropic route keeps precedence. The environment
token lives in the process environment and works without OAuth sign-in.
Signing out removes the saved account, so subsequent requests can use a
token still present in the environment.

### Migrating a Pi OpenAI Codex account

Run `opi --list-models` or start an opi session to import the saved
`openai-codex` OAuth account into the system keychain. The source is
`~/.pi/agent/auth.json` or the file within the absolute `PI_CODING_AGENT_DIR`.
If `auth.json` is absent, opi checks legacy `oauth.json`. An existing opi
account takes precedence. On startup without an explicitly configured model,
opi uses the imported model selection when it exists in the local catalog.

Opi refreshes the token on the first request when the remaining lifetime is
five minutes or less. A usable saved grant needs no manual import or sign-in.
If the grant has expired or been revoked, sign in with `/login openai-codex`.
An explicit opi logout prevents reimport on reopen. Opi leaves the original
Pi file in place. After the first successful refresh in opi, continue using
the account in opi so both products do not spend the same refresh token.

The Codex connection and its token exchange use the same selected HTTP(S)
proxy. Keep the process `HTTPS_PROXY` and `NO_PROXY` settings or keep Pi's
user-level `settings.json` with `httpProxy`. Opi uses that saved value when
the HTTPS proxy variable is absent, before falling back to `HTTP_PROXY`.
If the proxy is configured only in the operating system, provide its URL
through `HTTPS_PROXY`. The official Codex endpoints use the default TLS roots
when the proxy tunnels their TLS connections.
[SDK proxy and private CA configuration](../opi-ai/docs/transport.md)

### Migrating a Pi OpenRouter account

Start opi or run `opi --list-models` to import a saved OpenRouter OAuth
credential or literal API key from the user-level `auth.json` into the OS
keychain. Opi also reads legacy `oauth.json` and `settings.json` API keys
when `auth.json` is absent. The source profile is `~/.pi/agent` or the
absolute directory in `PI_CODING_AGENT_DIR`. An existing opi credential takes
precedence. Without an explicit model, opi can use the saved Pi selection
when the model exists in its local OpenRouter catalog.

A valid saved key needs no manual import or sign-in. The first successful
online refresh builds a catalog scoped to that key and endpoint. Pi's old
provider-only catalog lacks the account identity needed for this cache.
Use `/login openrouter` to replace a revoked key. The browser callback
completes after exchanging its code for a permanent key. Closing a pending
exchange leaves the previous credential in place. After a successful login,
closing the session during catalog refresh keeps the saved key. `/logout
openrouter` removes the local key and prevents the old Pi profile from
recreating it. Source files stay intact. For keys supplied by a Pi command or
environment template, configure the equivalent `api_key_env` or sign in.

## Credential Store and OAuth

`opi-ai` owns the IO-free `CredentialStore`, `OAuthProvider`,
`LoginPresenter`, and `AuthResolver` contracts. This crate owns
`KeychainCredentialStore`, `CredentialResolver`, environment lookup, the
cross-process `credential.lock`, and provider HTTP refresh. Persisted API keys
and OAuth envelopes use the OS keychain; API keys can fall back to their env
source when the backend is unavailable. No opi-managed plaintext credential
file is created. `opi doctor` and provider presence checks use secret-free
probes and report redacted present, absent or backend-unavailable status.
OpenAI Codex can show its local catalog before networking or token refresh.

Before opening a credential entry, opi selects the existing OS backend for
its process. It uses Windows Credential Manager on Windows, macOS Keychain
Services on macOS, and Freedesktop Secret Service on Linux. Async credential
calls run on blocking workers. A worker holds the credential lock until its
protected operation returns, even if its caller stops waiting.

On Windows, entries such as the saved OpenRouter key are scoped to the
Windows user and provider. `APPDATA` selects opi's configuration directory,
and `PI_CODING_AGENT_DIR` selects the Pi migration source. Configurations under
the same Windows user share the OpenRouter credential entry.

`github-copilot` starts with the embedded opi-ai catalog and routes across
Anthropic Messages, OpenAI Chat Completions and OpenAI Responses. The CLI list,
terminal picker and RPC model switches filter the merged public catalog with
chat IDs from the current keychain OAuth entry. These reads work offline.
An older login with the chat list omitted or an environment token alone
offers the full catalog. An empty account list offers zero picker entries.
A saved default or an explicit startup model can still reference any model
in the merged catalog. Each request prefers the current saved OAuth
credential and its account endpoint. When the keychain has no credential
or its backend cannot read the presence marker, a non-blank
`COPILOT_GITHUB_TOKEN` is sent as a Bearer to
`https://api.individual.githubcopilot.com`. A failed OAuth refresh ends the
request. If the API rejects the environment token, replace its value before
sending a new request.
`openai-codex` starts with the embedded Codex
catalog and sends requests to `/codex/responses`. New sessions can select
chat models from the saved public catalogs.

Copilot OAuth records its account classifier IDs in the keychain alongside
chat picker IDs. Existing opi entries without classifier metadata expose the
local classifier catalog and acquire the account list on successful refresh.

`/login openai-codex` offers Browser (default) and Device Code. Anthropic and
Codex Browser are PKCE flows with callback/manual-paste fallback. GitHub
Copilot and Codex Device Code call `present_device_code`, poll their provider
endpoint, and never call `await_manual_code`. Persisted credentials use the
native OS keychain. The development ids `copilot` and `codex` have no alias or
credential migration; users of those development entries must log in again
with the canonical id. With no saved credential, `ANTHROPIC_AUTH_TOKEN` sends a
raw Bearer header before the non-refreshable subscription token
`ANTHROPIC_OAUTH_TOKEN` and the configured API key. Offline Anthropic listing and
selection use the bundled SDK model catalog and retain the previous model IDs.

After a pre-output `CredentialNeeded`, the outer TUI retries the same pending
turn exactly once only when an explicit login succeeds for the same provider;
it does not append a duplicate user message. Non-interactive, JSON, and RPC
modes do not prompt or construct a presenter: they report the canonical
provider and `/login <provider>` remediation, then fail. `CredentialRevoked`
is non-retryable and never causes automatic re-login.
`AccountIdMissing { provider_id }` is also non-retryable but is distinct from
revocation: a stored credential lacks the account identity required by the
selected wire. Pre-output interactive handling retains the pending turn for an
explicit `/login <provider>` repair; text mode exits with `AuthFailure`, and
JSON/RPC emit `CredentialNeeded` with an `AccountIdMissing` diagnostic.

The active `session_id` is carried through `CodingHarness` and the agent
loop into reviewed provider cache-affinity mappings. The other new
`Request` scalars (`timeout`, `extra_headers`, `CacheRetention`) remain direct
`opi-ai` request substrate. `cache_write_1h_tokens` and `reasoning_tokens` keep
subset accounting through session cost summaries. `refresh_models` remains
substrate-only with no production trigger in the CLI, TUI, RPC, doctor, model
listing, or startup paths.

## Built-in Tools

Tools live under `src/tool/`.

| Tool | Args | Notes |
|------|------|-------|
| `read` | `path`, optional `offset`, `limit` | 1-based line offset; parallel. |
| `ls` | `path`, optional `max_entries`, `max_depth` | Deterministic directory listing; gitignore-aware; parallel. |
| `glob` | `pattern` | Gitignore-aware file discovery; parallel. |
| `find` | `pattern`, optional `path` | Gitignore-aware file discovery scoped to an optional subdirectory; parallel. |
| `grep` | `pattern` | Gitignore-aware regex search; parallel. |
| `write` | `path`, `content` | Creates parent dirs; sequential; mutating. |
| `edit` | `path`, `old_string`, `new_string` | Replaces the unique exact match and records before/after details; sequential; mutating. |
| `bash` | `command`, optional `timeout_secs` | Runs in workspace root via `cmd /C` on Windows or `sh -c` on Unix; sequential; mutating. |

`glob` is an opi convenience tool; pi-compatible workflows should not depend on it being the only discovery path.

Default active tools:

| Mode | Tools |
|------|-------|
| Interactive | `read`, `write`, `edit`, `bash` |
| Non-interactive / RPC | `read`, `grep`, `find`, `ls`, `glob` |
| Non-interactive / RPC with mutating opt-in | `read`, `write`, `edit`, `bash` |

In non-interactive/RPC mode, explicit allowlists containing `write`, `edit`, or
`bash` require `--allow-mutating` or `defaults.allow_mutating_tools = true`.

## Tool Result Contract

Every built-in tool returns the same runtime shape:

| Field | Meaning |
|---|---|
| `content` | LLM-visible text or image output. |
| `details` | Structured metadata for UI, JSON/RPC, session, and trace boundaries. |
| `is_error` | Set when the operation failed or `bash` exited nonzero. |
| `terminate` | Reserved for tools that deliberately end the run. |
| `truncated` | Set when output is shortened by line, byte, or walk limits. |
| `diagnostics` | Structured cause records lifted into opi diagnostics and traces. |

Failure details are deliberately bounded and redacted at public boundaries.
Provider requests receive the LLM-visible content and failure state, not raw
command/path-sensitive diagnostic context.

## Trusted Product Assembly

Product policy stays in this crate rather than Agent Core. `EffectiveUserPolicy`
is assembled by the Reference Product from its resolved run mode, active tools,
mutating opt-in, `command.execute` permission policy, complete-evidence
requirement, project trust, package activation, and path scope; Agent Core sees
only the resulting opaque policy references and authorization decisions.

The product also owns the concrete validated identities passed through the
core's opaque types. `evidence::{CLI_ASSEMBLY, SDK_ASSEMBLY, RPC_ASSEMBLY}` are
the fixed `AssemblyIdentity` values for those entry paths, while
`tool_authority::{WORKSPACE_READ_CAPABILITY, WORKSPACE_WRITE_CAPABILITY,
COMMAND_EXECUTE_CAPABILITY}` are the built-in `CapabilityIdentity` constants.
Session identity is dynamic, not a global constant: product manifest assembly
maps the active branch tip through `SessionBinding::branch`, or emits
`SessionBinding::NoSession`. Agent Core validates and transports these values;
it does not assign Opi product names or policy.

## Tool Policy

The eight built-in tools split into a read-only set and a mutating set. Mutating
tools run only where the resolved tool-selection policy allows them. For
`bash`, `command.execute` routing and capability permission are a separate
gate: enabling the tool does not authorize an external adapter, and authorizing
an adapter does not enable the tool. Neither gate is an OS sandbox.

### Read-only vs mutating

| Tool | Class |
|------|-------|
| `read`, `grep`, `find`, `ls`, `glob` | read-only |
| `write`, `edit`, `bash` | mutating |

`write` and `edit` are confined to the workspace root; non-interactive `read` is
too, but interactive `read` may follow absolute and outside-workspace paths.
`bash` is not path-confined. Default tool sets per mode, and the
`--allow-mutating` requirement for non-interactive/RPC mutating tools, are
listed under [Built-in Tools](#built-in-tools) above.

### Flag precedence

Tool flags resolve with deterministic precedence:

`--no-tools` > `--tools <list>` > `--no-builtin-tools` > default

`--no-tools` disables every tool; `--tools` keeps only the named built-ins;
`--no-builtin-tools` drops built-ins. Extension tools are excluded from
Reference Product registration, so that selection currently leaves the
product with no registered tools. Otherwise the mode default applies.

### bash execution

| Aspect | Behavior |
|--------|----------|
| Shell | `cmd /C` on Windows, `sh -c` on Unix. |
| Working directory | Workspace root. |
| Execution backend | Built-in `local` by default; `[execution]` or the execution CLI flags can select an eligible external `command.execute` adapter. |
| Timeout | No deadline by default for local execution. Positive `defaults.tool_timeout_ms` supplies a default; a call's `timeout_secs` overrides it. External adapters require one of these explicit finite deadlines. |
| Cancellation | A cancellation token reports `cancelled=true` / `timed_out=false`; a timeout reports `timed_out=true` / `cancelled=false`. |
| Effective contract | Local execution reports `placement=host`, `guarantee=supervised`; external placement, guarantee, policy, and limitations come from the backend's `started` event. Adapter identity alone is not a security guarantee. |
| Path confinement | The local backend does not restrict `bash` to the workspace. An external backend is limited only by its reported effective contract. |
| Environment | Inherited from the parent process, but never copied into details: `details.env = { "inheritance": "inherited", "values_included": false }`. A value is exposed only if the command itself prints it. |
| Exit code | Reported in details; a nonzero exit sets `is_error`. `exit_code` is null when the process is cancelled or times out before exiting. |
| Output | Combined stdout and stderr are capped at 64 KiB. See [Output truncation](#output-truncation). |

### Output truncation

| Tool | Cap | Truncation behavior |
|------|-----|---------------------|
| `read` | 2000 lines by default | Sets `truncated`, appends an `... N lines omitted` marker, and records `details.truncated` / `omitted` / `line_count`. An explicit `limit` is not capped by the default line cap, but the 64 KiB byte cap still applies; `limit: 0` returns no lines and flags `truncated`. |
| `bash` | 64 KiB combined stdout+stderr | When total output exceeds the cap, the preview is the first 64 KiB of merged stdout-then-stderr, `truncated` and `details.truncated` are set, and opi best-effort spills the complete merged output to a temp file reported in `details.full_output`. If the spill file cannot be created, only `truncated` is set. |

### Navigation bounds

`grep`, `find`, `ls`, and `glob` use the same gitignore-aware walker, include
dotfiles, do not follow symlinks, and sort paths deterministically. `grep`,
`find`, and `glob` return at most 200 inline results per call; all four
navigation tools stop walking after 10,000 visited entries. `grep` also skips
files larger than 1 MiB and stops after reading 8 MiB total. Skipped files and
early termination are reported through `details` and diagnostics when available.

### Non-goals

The following are intentionally out of scope for the built-in tools (broader
product boundaries are listed under [Boundaries](#boundaries)):

- a general-purpose permission system outside `command.execute` adapter grants
- persistent background bash or shell sessions
- remote execution
- IDE project index
- language-server integration
- automatic formatting on `write` / `edit`
- package ecosystem expansion
- workflow tools such as todo, plan mode, or sub-agents
- built-in native restriction; native restriction is supplied by standalone adapters such as `opi-sandbox`

Mutating-tool availability remains a tool-selection check. Capability
permission is separate and currently applies only to `command.execute`.

## Command Execution and Project Trust

The default Minimal Runtime executes `bash` through the built-in `local`
backend. `[execution] strategy = "fixed"|"rules"|"model"` with
`backend = "local"|<adapter-id>` can select an installed external
`command.execute` adapter instead.

- `--execution-strategy` and `--execution-backend` override routing only; they
  never grant package trust or capability permission.
- Installed, Trusted, Enabled, Selected, and Permitted are independent gates.
  `opi package enable <NAME>` grants Package Trust after confirmation and
  enables the package. `[execution.permissions]` is user-owned; project config
  cannot grant it. `local` defaults to `allow`, while external adapters default
  to `ask`. Interactive `ask` offers one-invocation or memory-only session
  grants; headless modes fail with `permission_required`.
- Once an external adapter is selected, activation, protocol, timeout, and
  other execution failures fail closed without falling back to `local`.
  Runtime results report the effective execution contract; adapter identity or
  package metadata alone does not establish a restriction guarantee.
- The Opi binary does not link `opi-sandbox`. The removed `[sandbox]`,
  `--sandbox`, and `--sandbox-require` surface is rejected without aliases.
  Native restriction lives in standalone packages such as
  [`opi-sandbox`](../opi-sandbox), which is reusable without Opi.
- Project trust is resolved once at startup, before any project resource or
  project config consumer (including `doctor` and `--list-models`) runs. The
  store is a flat `Map<canonical_path, bool>` at `{user_config_dir}/trust.json`
  (`%APPDATA%\opi\trust.json` on Windows, `~/.config/opi/trust.json` on Unix).
  When a project is untrusted, its `.opi/config.toml`,
  `.opi/{skills,fragments,themes,extensions}`, project-scope `.opi/packages.toml`
  adapter declarations, and project `AGENTS.md`/`CLAUDE.md` do not load; the
  context files remain readable via the `read` tool. Trust gates resource
  *loading*, not tool execution. CLI: `--trust` / `--no-trust`;
  `[defaults] default_project_trust = "ask"|"always"|"never"` (default `ask`,
  global-only). There is no built-in `/trust` command, no live mid-session trust
  mutation, and no project-resource reload.

## Modes

When the interactive, one-shot, or RPC runner finishes a session, it waits for
that session's model resources after the active run settles. The saved JSONL
remains available for resume. Reopening the same session starts with its
configured strict-tool preferences on Bedrock and Anthropic.

### Interactive

With no prompt args, `opi` starts the ratatui TUI. Slash commands include:

| Command | Effect |
|---------|--------|
| `/model` | Open the model picker for the active provider. |
| `/session` | Open the session picker. |
| `/session info` | Show session name, labels, active branch, model, and thinking metadata. |
| `/name <name>` | Set the active session's typed name (`session_info` entry). |
| `/label <label>` | Add a label to the active session (`label` entry). |
| `/unlabel <label>` | Remove a label from the active session. |
| `/branch` | Open the branch picker. |
| `/tree` | Open the session tree picker. |
| `/fork` | Fork the active branch into a new parented session. |
| `/clone` | Clone the active branch into a new parented session. |
| `/image <path>` | Queue an image for the next prompt. |
| `/help` | Show the registered authentication commands and descriptions. |
| `/login <provider>` | Run the approved OAuth flow and persist the credential in the OS keychain. |
| `/logout <provider>` | Delete the provider's stored credential. |
| `exit` / `quit` | Exit. |

After a successful `/session`, `/fork`, or `/clone` replacement, the TUI
awaits `session_shutdown` for the outgoing session, then releases its model
resources before accepting the next prompt. Resuming the same ID also closes
the outgoing session. `/branch` and `/tree` navigate within the active session
and retain its resources. On exit, the TUI waits for credential writes already
admitted by the active runtime's authentication calls to finish or fail.
After replacement, the store can finish earlier writes while the host is
alive. A current write queued behind an earlier one still waits for the
same store lock. The interactive CLI restores the terminal and exits once
the active session has settled. Process exit can interrupt an outgoing write
that is still pending. A forced termination can interrupt a current write or
leave its result unobserved. An external keychain service can finish a write
it already accepted after the CLI exits.

### Non-interactive and JSON

Text mode writes assistant text to stdout and diagnostics to stderr. `--json`
writes a schema header, serialized session/agent events, and a final
`session_summary` as NDJSON. The `session_header.schema_version` is `3`. Tool argument previews stream as the call is generated.
In `session_summary`, `turns` counts accepted user
prompt turns, while `provider_turns` counts provider request/response cycles
(`TurnStart` events), so a tool-using prompt usually has `provider_turns > turns`.
The product's NDJSON and RPC `MessageStart` events mark the start of assistant
streaming. Applications that embed `opi-agent` directly can subscribe to the
additional input, tool result, and abort lifecycle events in-process. The CLI and RPC streams
carry complete tool calls and execution events.
Token totals include each completed assistant response, including responses
from failed prompts. They start with restored committed usage and accumulate
for the runner's lifetime; failed prompts still do not become durable session
turns. Known pricing estimates use those same observed totals, while unknown
usage or pricing keeps cost unknown. Usage from an unfinished response is not
invented. Restarting from a session restores only its committed history.
Typed `CredentialNeeded` failures exit with code `3`, name the provider and
`/login <provider>` remediation, and never start an OAuth flow or block for
input.

JSON output is written and flushed one complete line at a time while the prompt
runs, for both text and image input. Slow consumers apply backpressure through
a dedicated writer with at most one unacknowledged line; no transcript-sized
buffer, queue-overflow failure, or cumulative output cap is introduced. A write
or flush failure cancels the Agent lifecycle and exits with code `1`. Ctrl-C is
observed independently of output waits and exits with code `130`; it does not
wait indefinitely for a blocked OS write. Forced termination preserves the
already-written prefix but can interrupt a line, and cannot create missing
terminal events or a final summary. Embedders can use `run_json_to` /
`run_json_with_content_to` for streaming; `run_json` / `run_json_with_content`
remain explicit in-memory capture APIs. Cancellation during synchronous event
callbacks needs an independently driven token, as in the CLI's multi-thread
runtime; a blocked writer thread exits when its OS write returns or the process
exits.

`--json-compact` omits `assistant_event.partial` from `text_delta` and
`thinking_delta` updates before serialization. The updates keep block positions
and delta payloads. Cumulative content fields in `event.message` are empty,
and stripped thinking blocks omit signatures. Complete assistant messages
and tool results remain available in the stream. Default `--json` writes the
full snapshots from the product event projection.

#### Tool argument previews

Both protocols emit `tool_call_start`, `tool_call_delta`, and `tool_call_end`
under `MessageUpdate.assistant_event`. JSON mode wraps `MessageUpdate` in an
`Agent` line. RPC writes `MessageUpdate` directly. These tool updates use the
same compact shape in both modes, including with `--json-compact`.

Track each `content_index` within its assistant message. The start event
provides `id`, `tool_name`, an optional `namespace`, and an `arguments` string.
For each delta, keep the first `keep_bytes` UTF-8 bytes of the current preview
and append `delta`. The offset always lands on a character boundary. An update
can have an empty `delta` while the public preview stays the same. Arguments
are redacted as in Agent subscriptions, and incomplete arguments may be
withheld until a public preview is available. `tool_call_end.tool_call` carries
the completed public call. Use `MessageEnd` for the final assistant message
and discard unfinished previews when that message or run ends.

On a provider stream failure, stderr retains the human summary followed by one
JSON `DiagnosticPayload` line with `code`, `source`, `severity`, `message` and
safe `details.cause`. This distinguishes transport failures, malformed
events and missing terminal events. Summary redaction applies; raw upstream
error payloads remain redacted. Capture stderr alongside NDJSON when diagnosing
an interrupted response. This does not change retries or imply the partial
response completed.

Exit codes:

| Code | Meaning |
|------|---------|
| `0` | Success |
| `1` | Runtime failure |
| `2` | Config error |
| `3` | Auth failure |
| `4` | Provider failure |
| `5` | Tool failure |
| `130` | Interrupted |

### RPC JSONL

`--rpc` starts a persistent bidirectional JSONL protocol for IDEs, custom UIs,
and other embedders. This is an unstable 0.x protocol; clients must check the
`schema_version` in the `rpc_ready` header. The current SDK/RPC schema version
is `3`. Startup diagnostics are surfaced in the `startup_diagnostics` field of
that ready header.

The ready header reports `event_version: 3` for the same tool argument previews as `--json`.

Commands include `prompt`, `continue`, `steer`, `follow_up`, `abort`,
`set_model`, `set_thinking_level`, `compact`, `session_info`,
`extension_command`, `trace`, and `quit`.

`quit` acknowledges the request before teardown. On `quit` or input EOF,
RPC waits for the active run, `session_shutdown`, model resource release,
and settlement of that runtime's admitted credential writes, in that order.
If the run is still active five seconds into shutdown, RPC requests a task
abort and joins it. The hook and release use the last persisted session ID
adopted by that task, including a child created during preflight. An RPC
output failure runs the same shutdown sequence before returning a runtime failure.

Runtime-state rejection responses may include `error_code` values:
`unsupported_trace_request`, `agent_busy`, `harness_unavailable`,
`compaction_failed`, and `extension_command_not_handled`. Idle capability
validation failures from `set_model` and `set_thinking_level` remain free-text
errors without `error_code`.

## Config, Sessions, and Context Files

Config layers merge user config, project config, and explicit `--config` files.
Model precedence is `--model`, then `OPI_MODEL` when no `--config` was passed,
then explicit config, project `.opi/config.toml`, user config, and built-in
defaults.

Agent runs have no default turn-count ceiling. Set `[defaults] max_iterations`
to an integer to apply a product-owned budget to each prompt or continuation;
omission leaves the run governed by completion, stop hooks, errors and cancellation.
A turn includes one logical provider response and its tool batch; provider retry
attempts do not consume extra turns. Exhaustion before another required turn
returns `max turns exceeded`, while natural completion on the last permitted
turn succeeds. Zero fails before any provider request. The budget resets for
each new run and is independent of output tokens, context size and deadlines.

Set an explicit output limit per provider request in TOML:

```toml
[defaults]
max_output_tokens = 16384
```

This optional value follows config-layer precedence. It must be positive, fit
the selected model's output capability, and exceed any enabled thinking budget.
Invalid combinations fail before a provider request. The explicit limit remains
in effect through retries, tool continuation, and compatible model or thinking
changes, including turning thinking off. Incompatible runtime changes reject
without persisting the change. Omission uses the selected model's
`max_output_tokens` capability as the response limit, including after model
changes and tool continuation. Thinking shares this response budget; enabling
it does not reduce the response limit to the thinking budget plus one. When an
oversized startup thinking budget must be fitted to the model, it leaves 1024
tokens for the answer where the model ceiling permits.

Before dispatch, both default and explicit response ceilings are reduced to
fit the estimated remaining context with 4096 safety tokens. Thinking is fitted
again when necessary. This safety reserve does not impose a 4096-token output
limit or a cumulative limit on a long-running task.

The default thinking level is medium with an 8192-token budget. Startup fits
that default to the selected model's supported levels, preferring the next
higher level and then a lower level; a model exposing only low/high/max starts
at high. Minimal and low use 1024 and 2048; high, xhigh and max use at least
16384 on numeric-budget routes. A configured thinking budget replaces the
medium default and can raise those higher budgets. Effort-based providers use
the model's mapped effort instead; max does not imply a fixed token budget.
Explicit unsupported enabled-level selections still reject before dispatch.

This is a per-response limit, not a cumulative task budget. For paired
benchmarks, explicitly freeze the same supported output, context and reasoning
controls for both clients and verify their actual requests; do not rely on
different client defaults or copy synthetic smoke-test limits into live runs.

Hook-proposed next-turn states must retain the explicit limit and compatible
model/thinking settings. Invalid proposals reject before the state is applied,
including between provider requests during tool continuation.

For embedders, `CodingHarness::set_model` returns `Result<(), String>`; handle
rejection before assuming that the active model changed.

Automatic compaction is enabled by default. Before the first model request and
between continued tool turns, it compares current context occupancy with the
selected model's context window minus 16384 tokens. An explicit
`[compaction] threshold_tokens` overrides that threshold; `enabled = false`
disables automatic compaction. The retained tail is selected by approximately
20000 tokens, preserving tool-call/result groups. If no older prefix can be
removed, compaction is a no-op.

Compaction asks the active model for a structured summary of the older prefix,
including any previous summary. It inherits the prepared thinking settings and
configured retry policy, with an output ceiling of 80% of the reserve (13107
tokens), further bounded by model capacity and remaining context. Image bytes
are omitted from the summary transcript and individual tool results are
limited to 2000 UTF-16 units. It does not use a clipped transcript as a
fallback. A failed, empty, truncated or cancelled summary cannot replace the
conversation. Completed messages, the summary marker and the active Leaf are
committed together before the next request; the same logical run and turn
budget continue. Summary token usage is recorded separately in the marker for
resume accounting. `CodingHarness::compact` and `compact_with_diagnostic` are
asynchronous and must be awaited; manual compaction uses the same transaction.
RPC compaction remains cancellable through `abort` while the summary runs.

User config paths:

- Windows: `%APPDATA%\opi\config.toml`
- Unix: `~/.config/opi/config.toml`

Sessions are append-only JSONL files under `%LOCALAPPDATA%\opi\sessions\` on
Windows and `~/.local/share/opi/sessions/` on Unix, unless `OPI_SESSIONS_DIR`
is set.

Assistant messages retain their response-time `usage.cost` snapshot in JSONL:
catalog components, the total, and `total_from_provider`, including a reported
zero total. Resume preserves those fields. Older messages without `cost` remain
readable with a default breakdown and no provider-total claim. The session cost
summary is a separate estimate recomputed from cumulative token usage and the
session's current model pricing. It is not persisted or calculated by summing
message costs, so a price change can change the summary without rewriting past
messages. Unknown usage or pricing still makes the summary unavailable.

Legacy sessions recorded a bare model name without a provider prefix. On
resume, fork, or branch, a bare model normalizes only when exactly one
dispatchable route serves it; an ambiguous or missing route keeps the
configured model and reports a typed remediation diagnostic instead of
guessing. Session files are never rewritten by load or normalization, and
legacy serialize-only trace files stay opaque and byte-identical next to the
new-schema evidence written by `--trace`, which never overwrites or upgrades
them.

`CodingHarness` loads `AGENTS.md` and `CLAUDE.md` from the workspace ancestors
up to the git root, then from the user config directory. Empty files and files
larger than 128 KiB are ignored. `OPI.md` is intentionally not loaded.

## Resources and Packages

Resource discovery covers extensions, packages, skills, prompt fragments, and
themes from user, project, explicit, and package layers. Higher-precedence
layers override lower-precedence layers; duplicate names within the same layer
are reported as diagnostics.

Package commands:

```sh
opi package add ./vendor/todo
opi package add --local ./vendor/todo
opi package add git:github.com/user/pkg@v1
opi package enable todo
opi package disable todo
opi package list
opi package list --json
opi package doctor
opi package doctor --json
opi package remove todo
```

Packages can start `process-jsonl` extension adapters using the
`opi-extension-jsonl-v1` protocol or contribute executable `command.execute`
adapters using `command-execution-jsonl-v1`. Both are unstable 0.x contracts.
Installing an executable package does not trust, enable, select, or permit it;
those lifecycle gates remain independent. Packages are trusted code with the
launching user's OS permissions, and package permission declarations are
metadata rather than enforced sandbox policy.

An extension adapter can advertise `session_shutdown` in its hook capabilities.
The host sends a `hook` with a `reason` of `quit`, `resume`, or `fork`, the
outgoing `session_id` and `session_file` when present, and the
`target_session_file` on replacement. The host awaits `hook_result` before
releasing model resources. A hook failure produces a redacted warning and
shutdown proceeds.

## Library Use

`CodingHarness` is the embedding entry point. It can be built directly or
through `CodingHarness::builder`, with optional custom hooks, session resume
data, tool selection, runtime package state, resource metadata, and startup
diagnostics.

Common methods include `prompt`, `prompt_with_content`, `queue_images`,
`subscribe`, `cancel`, `cancel_token`, `set_model`, `model_picker_items`, `branch_picker_items`,
`resource_metadata`, `resolve_theme`, and `session`.

For a harness built with the product provider bundle, call
`available_classifiers(Some(provider))` to list classifiers with configured
credentials without network access. The bundled routes include TypeSafe,
OpenRouter, OpenCode Zen, Vercel AI Gateway, OpenAI Decisions and Cloudflare
Workers AI. A configured Radius gateway exposes its restored classifier catalog
on session startup. Copilot includes admitted records from its saved public
shard and filters them using the current account's classifier list. An empty
Copilot list hides every entry. `classifier_model` looks up known records by
provider and ID independently of discovery.

Use `classify(provider, id, context, call)` to run a known classifier
with the current account. The returned result carries the classifier answers,
usage and any provider failure. Use `ClassifierCall::cancel` to cancel the
request and `ClassifierCall::callbacks` to observe its payload and each
response head before the result. These calls leave chat history unchanged.

Use `available_images(Some("openrouter"))` to discover image models with
locally configured credentials. `image_model("openrouter", id)` looks up a
known image model, including bundled records when signed out. The product
reads the current key and endpoint's cached image catalog when available.
OpenRouter's account chat list and personalized chat prices apply to chat.

Call `generate_images("openrouter", id, context, call)` with an
`opi_ai::images::ImagesContext` containing ordered text or reference images.
Use the selected model's `input` and `input_limits` to choose the references.
The awaited result delivers the ordered output, response ID, usage, known
cost and any provider failure outside the chat turn lifecycle. Use
`ImagesCall::cancel` to cancel and `ImagesCall::callbacks` to observe the
payload and the acquired response. The product call uses the adapter's
default attempt budget. SDK clients can pass explicit retry options through
`Models::generate_images_native`.

After the last turn, await `harness.close_session()` or
`runner.close_session()` for a `NonInteractiveRunner`. These methods consume
the owner, await extension shutdown and scoped model resource cleanup, and
wait for credential mutations admitted by that runtime's authentication
calls to finish or record a failure.
Individual `run*` calls can be repeated before closing.

`CodingHarness::cancel` targets an active operation. `cancel_token(&mut self)`
instead arms the next run generation so cancellation observed during awaited
preflight remains attached to that run. `NonInteractiveRunner` exposes this
armed form as `cancel_token(&mut self)`; clone the token before calling `run*`,
which mutably borrows the runner through lifecycle completion.

## Boundaries

- `opi` does not collect telemetry or analytics and does not share sessions
  automatically.
- `opi doctor` makes no paid model calls or network checks by default.
- Mutating-tool policy is not an OS sandbox.
- Core `opi` has no native-restriction backend and does not link `opi-sandbox`.
- Production sub-agent, plan/todo, MCP, and general-purpose permission-gate
  workflows beyond `command.execute` are examples/package patterns, not
  built-in core workflows.
- Further OAuth providers and catalogs remain deferred, along with a broad new first-class
  provider list (compatible providers stay
  config-driven OpenAI-compatible profiles), browser automation outside the approved
  Anthropic and OpenAI Codex OAuth login flows, a provider streaming-adapter
  protocol for packages, paid live provider calls in default tests, and copying
  pi's provider-specific config file format. Per-provider proxy config
  (`proxy.url` / `proxy.no_proxy`, env `HTTPS_PROXY` > `HTTP_PROXY` > `NO_PROXY`)
  and best-effort cost (explicit unknown values over false confidence) are
  implemented. See the `opi-ai` README for the per-family behavior matrix,
  OpenAI-compatible profile flags (`system_role_override`, `max_tokens_field`,
  `tool_result_name_field`, `usage_in_stream`, `strict_tool_schema`,
  `reasoning_effort`, `cache_key`, `send_session_affinity_headers`,
  `require_assistant_after_tool_result`,
  `chat_completions_path`; plus per-profile `extra_headers` for static request
  headers, which is a profile config field, not a `CompatConfig` flag), OpenAI
  Responses native semantics (`store` / `strict_tools` implemented; static
  `reasoning_effort` is legacy compatibility/profile metadata;
  `request.thinking` plus the selected `ModelInfo::thinking_level_map`
  controls Chat/Responses wire output; `previous_response_id` deferred), and
  cache / response-ID / session-affinity behavior. In particular,
  `usage_in_stream` requests
  `stream_options.include_usage`, OpenAI Chat captures response IDs from any
  chunk carrying `id`, `require_assistant_after_tool_result` stays metadata-only
  in the shared adapter, and session cost summaries are omitted when any turn
  has unknown usage or when pricing is unknown.

## License

MIT. See the workspace [LICENSE](../../LICENSE).
