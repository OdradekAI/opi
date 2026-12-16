"""Replay Pi 1.6.1 provider calls against the tested Rust external_sdk artifact."""

from __future__ import annotations

import argparse
from collections import Counter
from copy import deepcopy
import json
from pathlib import Path
import platform
import re
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, run_json, runtime_environment
from providers.compare_anthropic_auth import AUTH_CASES, compare_anthropic_auth
from providers.compare_anthropic_federation_transport import TRANSPORT_CASES, TRANSPORT_FIXTURE, compare_transport
from providers.compare_anthropic_threads import THREAD_CASES, THREAD_FIXTURE, compare_anthropic_threads
from lifecycle.replay_telemetry import require, verify_baseline


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
DATA = REPO_ROOT / "crates/opi-ai/tests/data"
WIRE = DATA / "pi-1.6.1-provider-wire.json"
PARTIAL = DATA / "pi-1.6.1-partial-json.json"
PARTIAL_TEST = "tool_arguments::pi_1_6_1_helper_and_incremental_preview_have_distinct_boundaries"
BASE_CASES = {"success", "forbidden", "retry", "retry_veto", "retry_delay_cap", "cut", "stream_error", "abort"}
GOOGLE_CASES = BASE_CASES | {"blocked", "continuation", "native_tool"}
WIRE_CASES = json.loads(WIRE.read_text(encoding="utf-8"))
OPENAI_RESPONSES_CASES = WIRE_CASES["openAiResponsesCases"]
AZURE_RESPONSES_CASES = WIRE_CASES["azureResponsesCases"]


def open_code_chat_cases(suite: dict) -> dict:
    cases = {}
    for family, models in suite["models"].items():
        cases[family] = {
            f"opencode_{name}": spec for name, spec in suite["adapterCases"].items()
            if spec.get("only", family) == family
        }
        for provider, model in models.items():
            for name, spec in suite["builtinCases"].items():
                case = f"{provider.replace('-', '_')}_{name}"
                cases[family][case] = dict(spec, modelId=model)
                if spec.get("exactOverlayError") and family != "gemini":
                    cases[family][case]["headerError"] = True
    return cases


OPENCODE_CHAT_CASES = open_code_chat_cases(WIRE_CASES["openCodeChat"])
CASES = {
    "anthropic": BASE_CASES | {"strict", "abort_nonempty"} | OPENCODE_CHAT_CASES["anthropic"].keys(),
    "chat": BASE_CASES | {"abort_nonempty"} | OPENCODE_CHAT_CASES["chat"].keys(),
    "responses": BASE_CASES | {"abort_nonempty"} | OPENAI_RESPONSES_CASES.keys(),
    "azure": BASE_CASES | {"abort_nonempty", "azure_standard_query", "azure_rewritten_query",
                           "azure_standard_chat_query"} | AZURE_RESPONSES_CASES.keys(),
    "gemini": GOOGLE_CASES | OPENCODE_CHAT_CASES["gemini"].keys(), "vertex": GOOGLE_CASES,
    "bedrock": {"success", "endpoint_prefix", "validation", "retry", "cut", "cut_alternate_id", "cut_oversize_id",
                "stream_error", "error_after_stop", "header_error", "indexed_blocks", "metrics_tail", "wrong_role"},
    "anthropic-auth": AUTH_CASES.keys(),
    "anthropic-federation-transport": TRANSPORT_CASES.keys(),
    "anthropic-threads": THREAD_CASES.keys(),
}
TESTS = {
    "anthropic_http_and_sse", "openai_chat_http_and_sse", "openai_responses_http_and_sse",
    "azure_responses_http_and_sse", "gemini_http_and_sse", "vertex_http_and_sse",
    "bedrock_http_and_smithy_stream",
    "anthropic_auth::anthropic_oauth_and_federation", "anthropic_auth::anthropic_beta_header_options",
    "anthropic_auth::anthropic_beta_header_sources",
    "anthropic_auth::anthropic_messages_payload_selectors",
    "anthropic_auth::anthropic_messages_output_format",
    "anthropic_federation_transport::anthropic_federation_redirects",
    "anthropic_federation_transport::anthropic_federation_tls_and_alpn",
    "anthropic_threads::anthropic_message_threads",
}
DEPENDENCIES = {
    "@anthropic-ai/sdk": "0.129.0", "openai": "7.59.0", "@google/genai": "3.6.1",
    "@aws-sdk/client-bedrock-runtime": "3.1127.0", "@aws-sdk/credential-provider-node": "3.972.82",
    "@smithy/node-http-handler": "4.12.1", "http-proxy-agent": "9.1.0", "https-proxy-agent": "9.1.0",
    "partial-json": "0.1.7",
}
DEPENDENCY_FILES = (
    "openai/core/streaming.mjs", "openai/client.mjs", "openai/azure.mjs",
    "openai/resources/responses/responses.mjs", "openai/internal/headers.mjs",
    "@anthropic-ai/sdk/client.mjs", "@anthropic-ai/sdk/internal/headers.mjs",
    "@anthropic-ai/sdk/internal/shims.mjs",
    "@anthropic-ai/sdk/resources/beta/messages/messages.mjs",
    "@anthropic-ai/sdk/resources/beta/messages/messages.d.mts", "@google/genai/dist/node/index.mjs",
    "@anthropic-ai/sdk/lib/credentials/credential-chain.mjs",
    "@anthropic-ai/sdk/lib/credentials/oidc-federation.mjs",
    "@anthropic-ai/sdk/lib/credentials/token-cache.mjs",
    "@anthropic-ai/sdk/lib/credentials/types.mjs",
    "@smithy/core/dist-cjs/submodules/protocols/index.js",
)


def verify_inputs(snapshot: Path) -> dict:
    specs = json.loads(WIRE.read_text(encoding="utf-8"))["providers"]
    units = [f"api/{spec['api']}" for spec in specs.values()]
    units += ["api/azure-openai-config", "api/openai-responses-shared",
              "api/openai-prompt-cache", "models", "utils/headers", "utils/identity",
              "auth/helpers", "auth/resolve", "auth/types",
              "providers/opencode", "providers/opencode-go", "providers/opencode-headers",
              "providers/anthropic", "env-api-keys",
              "providers/opencode.models", "providers/opencode-go.models",
              "api/anthropic-messages.lazy", "api/openai-completions.lazy", "api/google-generative-ai.lazy",
              "api/google-shared", "utils/provider-retry", "utils/node-http-proxy", "utils/transcript",
              "utils/json-parse", "utils/streaming-json", "session-resources", "utils/hash"]
    baseline = verify_baseline(snapshot, [f"packages/ai/src/{unit}.ts" for unit in units],
                               [("ai", f"{unit}.js") for unit in units])
    require(baseline["node"], "v24.13.0", "provider replay Node")
    install = snapshot.parent
    lock = json.loads((install / "package-lock.json").read_text(encoding="utf-8"))["packages"]
    dependency_proof = {}
    for name, version in DEPENDENCIES.items():
        slot = f"node_modules/{name}"
        manifest = install / slot / "package.json"
        package = json.loads(manifest.read_text(encoding="utf-8"))
        require((package["name"], package["version"]), (name, version), slot)
        require(lock[slot]["version"], version, f"{slot} locked version")
        dependency_proof[name] = {"version": version, "lock_integrity": lock[slot]["integrity"],
                                  "installed_manifest_sha256": file_hash(manifest)}
    dependency_files = {name: file_hash(install / "node_modules" / name) for name in DEPENDENCY_FILES}
    return baseline | {"dependencies": dependency_proof, "dependency_files": dependency_files}


def artifact(cargo_log: Path) -> dict:
    records = [json.loads(line) for line in cargo_log.read_text(encoding="utf-8-sig").splitlines()
               if line.startswith('{"reason":"compiler-artifact"')]
    sdk = [row for row in records if row["target"]["name"] == "opi_ai" and not row["profile"]["test"]]
    require(len(sdk), 1, "opi-ai build profile")
    executables = {}
    for target in ("external_sdk", "public_utilities"):
        matches = [row for row in records if row["target"]["name"] == target and row.get("executable")]
        require(len(matches), 1, f"{target} test artifact")
        require(matches[0]["features"], sdk[0]["features"], f"{target} feature profile")
        executables[target] = matches[0]["executable"]
    rlibs = [path for path in sdk[0]["filenames"] if path.endswith(".rlib")]
    require(len(rlibs), 1, "opi-ai rlib")
    bindings = {path: file_hash(Path(path)) for path in [*executables.values(), *rlibs]}
    return {
        "cargo_log": str(cargo_log), "cargo_log_sha256": file_hash(cargo_log),
        "executables": executables, "features": sdk[0]["features"],
        "artifacts": bindings, "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True).strip(),
        "rustc": subprocess.check_output(["rustc", "-Vv"], text=True).splitlines(),
        "cargo": subprocess.check_output(["cargo", "--version"], text=True).strip(),
    }


def parse_observations(stdout: str) -> tuple[dict, dict]:
    pairs = {}
    executions = Counter(re.findall(r"^test provider_dependencies::([\w:]+) \.\.\.", stdout, re.M))
    require(dict(executions), dict.fromkeys(TESTS, 1), "named Rust test executions")
    for line in stdout.splitlines():
        if "PROVIDER_WIRE " not in line:
            continue
        row = json.loads(line.split("PROVIDER_WIRE ", 1)[1])
        key = (row["provider"], row["case"])
        if key in pairs:
            raise ValueError(f"duplicate provider result: {key!r}")
        pairs[key] = row
    require(set(pairs), {(provider, case) for provider, cases in CASES.items() for case in cases},
            "scenario coverage")
    return pairs, dict(sorted(executions.items()))


def canonical_request(provider: str, request: dict) -> dict:
    wire = deepcopy(request)
    if provider in {"chat", "responses", "azure"}:
        chat = "messages" in wire["body"]
        members = "messages" if chat else "input"
        part_type = "text" if chat else "input_text"
        for item in wire["body"][members]:
            content = item["content"]
            if item["role"] == "user" and isinstance(content, str):
                item["content"] = [{"type": part_type, "text": content}]
    return wire


def compare_row(row: dict, *, repeat_spec: dict | None = None) -> tuple[list[str], list[str]]:
    provider, case, pi, rust = (row[key] for key in ("provider", "case", "pi", "rust"))
    if provider == "anthropic-auth":
        return compare_anthropic_auth(case, pi, rust)
    if provider == "anthropic-federation-transport":
        return compare_transport(case, pi, rust)
    if provider == "anthropic-threads":
        return compare_anthropic_threads(case, pi, rust)
    unexpected, retained = [], []

    def compare(label, left, right):
        if left != right:
            unexpected.append(label)

    spec = OPENAI_RESPONSES_CASES.get(case, {}) if provider == "responses" else {}
    if repeat_spec is not None:
        spec = repeat_spec
    protected_transform = spec.get("protectedTransform", False)
    protected_resolver = spec.get("protectedResolver")
    if not protected_transform and not protected_resolver:
        compare("request.count", len(pi["requests"]), len(rust["requests"]))
    opencode = OPENCODE_CHAT_CASES.get(provider, {}).get(case)
    if opencode:
        for side, observed in (("Pi", pi), ("Rust", rust)):
            compare_open_code_chat(compare, provider, side, opencode, observed)
    if "repeat" in spec:
        for label, value in (("Pi", pi), ("Rust", rust)):
            compare(f"{label}.repeat.capture", isinstance(value.get("repeat"), dict), True)
        if isinstance(pi.get("repeat"), dict) and isinstance(rust.get("repeat"), dict):
            extra, observed = compare_row(
                dict(row, pi=pi["repeat"], rust=rust["repeat"]), repeat_spec=spec["repeat"],
            )
            unexpected.extend(f"repeat.{issue}" for issue in extra)
            retained.extend(f"repeat.{issue}" for issue in observed)
    if provider == "responses" and case in OPENAI_RESPONSES_CASES:
        for side, observed in (("Pi", pi), ("Rust", rust)):
            if "headerHooks" in spec and not spec.get("headerError"):
                call = observed["call"]
                result = call["result"]
                expected_hooks = spec["headerHooks"]
                if protected_resolver and side == "Rust":
                    compare("Rust.resolver.hooks", call["hooks"], [["resolver"]])
                    compare("Rust.resolver.events", call["events"], [["error"]])
                    compare("Rust.resolver.terminal", (result["stop"], result["text"], result["id"]),
                            ("error", "", None))
                    compare("Rust.resolver.typed-failure", result.get("resolver_rejected"), True)
                    error = result["error"] or ""
                    compare("Rust.resolver.failure-reason",
                            f"resolver header '{protected_resolver}' is reserved" in error, True)
                    compare("Rust.resolver.redacted", "private-fixture-resolver" in error, False)
                    compare("Rust.request.count", len(observed["requests"]), 0)
                    continue
                local_error = spec.get("transformError") or (protected_transform and side == "Rust")
                if local_error:
                    compare(f"{side}.transform.hooks", call["hooks"], expected_hooks)
                    compare(f"{side}.transform.events", call["events"], [["error"]])
                    compare(f"{side}.transform.terminal", (result["stop"], result["text"], result["id"]),
                            ("error", "", None))
                    compare(f"{side}.transform.error", bool(result["error"]), True)
                    compare(f"{side}.request.count", len(observed["requests"]), 0)
                    if side == "Rust":
                        compare("Rust.transform.typed-failure", result.get("callback_rejected"), True)
                        error = result["error"] or ""
                        reason = ("header transform output touches the protected header 'authorization'"
                                  if protected_transform else "header transform callback failed")
                        compare("Rust.transform.failure-reason", reason in error, True)
                        compare("Rust.transform.redacted", "private-fixture-hook" in error, False)
                    continue
                prefix = [*expected_hooks, ["payload"], ["response", 200, "accepted"]]
                compare(f"{side}.transform.hooks", call["hooks"][:len(prefix)], prefix)
                compare(f"{side}.transform.once", all(h[0] == "raw" for h in call["hooks"][len(prefix):]), True)
                compare(f"{side}.transform.terminal", (result["stop"], result["text"], result["error"]),
                        ("stop", "Hello", None))
                token = "local-provider-key" if spec["entry"] == "direct" else "resolved-provider-key"
                for sent in observed["requests"]:
                    headers = [] if protected_transform else [["authorization", f"Bearer {token}"]]
                    if protected_resolver:
                        headers = [[protected_resolver, spec["resolverHeaders"][protected_resolver]]]
                    compare(f"{side}.request.auth", sent["auth"], headers)
                    compare(f"{side}.request.option-headers", sent.get("options_headers"), spec["observeHeaders"])
            if spec.get("headerError"):
                call = observed["call"]
                result = call["result"]
                compare(f"{side}.request.count", len(observed["requests"]), 0)
                compare(f"{side}.header-error.callbacks", call["hooks"], [*spec.get("headerHooks", []), ["payload"]])
                compare(f"{side}.header-error.events", call["events"], [["error"]])
                compare(f"{side}.header-error.result", (result["stop"], result["text"], result["id"]),
                        ("error", "", None))
                compare(f"{side}.header-error.present", bool(result["error"]), True)
                if side == "Rust":
                    compare("Rust.header-error.nonretryable-request", result.get("request_rejected"), True)
                    error = result["error"] or ""
                    compare("Rust.header-error.summary", spec.get("headerErrorName", "affinity header") in error, True)
                    compare("Rust.header-error.redacted", "private-fixture" in error, False)
                continue
            compare(f"{side}.request.count", len(observed["requests"]), 1)
            for sent in observed["requests"]:
                path = "/unresolved/v1/responses" if spec.get("resolverBase") and side == "Rust" else "/fixture-responses/v1/responses"
                compare(f"{side}.request.target",
                        (sent["method"], sent["path"], sent["query"], sent["host_matches_peer"]),
                        ("POST", path, None, True))
                body = {k: v for k, v in sent["body"].items() if k.startswith("prompt_cache_")}
                compare(f"{side}.request.cache-fields", body, spec["cacheFields"])
                compare(f"{side}.request.affinity-headers", sent.get("affinity_headers"), spec["affinityHeaders"])
                if "opencodeSessionHeader" in spec:
                    compare(f"{side}.request.opencode-session", sent.get("opencode_session", object()),
                            spec["opencodeSessionHeader"])
    if protected_transform:
        # Exact per-side outcomes above distinguish protection from a coincidental
        # network/transport failure. No other trace mismatch gets this exemption.
        return unexpected, ["request.managed-auth-transform"]
    if protected_resolver:
        return unexpected, ["request.managed-auth-resolver"]
    for index, (left, right) in enumerate(zip(pi["requests"], rust["requests"])):
        if (spec.get("resolverBase") and left["path"] == "/fixture-responses/v1/responses"
                and right["path"] == "/unresolved/v1/responses"):
            left = dict(left, path=right["path"])
            retained.append(f"request.{index}.configured-model-endpoint")
        if provider == "azure" and case in AZURE_RESPONSES_CASES:
            spec = AZURE_RESPONSES_CASES[case]
            compare("Pi.request.path", left["path"], spec.get("path", "/openai/v1/responses"))
            compare("Pi.request.query", left["query"], spec.get("query", "fixture=proxy&api-version=v1"))
            compare("Pi.request.authority", left["host_matches_peer"], True)
            key = spec.get("promptCacheKey")
            for side, sent, key in (("Pi", left, spec.get("piPromptCacheKey", key)), ("Rust", right, key)):
                fields = {} if key is None else {"prompt_cache_key": key}
                body = {k: v for k, v in sent["body"].items() if k.startswith("prompt_cache_")}
                compare(f"{side}.request.cache-fields", body, fields)
                compare(f"{side}.request.affinity-headers", sent.get("affinity_headers"), {})
            if ("piPromptCacheKey" in spec and left["body"].get("prompt_cache_key") == spec["piPromptCacheKey"]
                    and "prompt_cache_key" not in right["body"]):
                left = deepcopy(left)
                del left["body"]["prompt_cache_key"]
                retained.append(f"request.{index}.explicit-cache-opt-out")
        if left != right and canonical_request(provider, left) == canonical_request(provider, right):
            retained.append(f"request.{index}.singleton-text")
        else:
            compare(f"request.{index}", left, right)
    for side, value in (("Pi", pi), ("Rust", rust)):
        if case.startswith("retry") and len(value["requests"]) == 2:
            compare(f"{side}.frozen-body", value["requests"][0]["body"], value["requests"][1]["body"])
        if case == "strict":
            decisions = [[tool.get("strict") for tool in q["body"]["tools"]] for q in value["requests"]]
            compare(f"{side}.strict", decisions, [[True, True], [None, True]])

    left, right = pi["call"], rust["call"]
    compare("callbacks", left["hooks"], right["hooks"])
    compare("events", left["events"], right["events"])
    left, right = left["result"], right["result"]
    for field in ("stop", "raw_stop", "text", "id", "thinking", "bucket_total"):
        compare(f"result.{field}", left[field], right[field])
    compare("result.usage-buckets", left["usage"][:2], right["usage"][:2])
    if (provider == "anthropic" or left["usage"][2] == 0) and right["usage"][2] is None:
        # Rust reserves this slot for an independently reported wire total.
        compare("result.computed-total", left["usage"][2], right["bucket_total"])
        retained.append("result.optional-wire-total")
    else:
        compare("result.wire-total", left["usage"][2], right["usage"][2])
    compare("result.failure", bool(left["error"]), bool(right["error"]))
    if left["error"] != right["error"] and left["error"] and right["error"]:
        for private_text in ("fixture-only", "controlled request denied", "controlled stream failure"):
            if private_text in right["error"]:
                unexpected.append("result.error exposes upstream data")
        retained.append("result.error-format")
    if case == "strict":
        compare("result.pi-strict-fallback", left["diagnostics"], [
            {"type": "anthropic_strict_tools_fallback", "details": {"reason": "strict_tool_limits_exceeded"}},
        ])
        compare("result.rust-strict-fallback", right["diagnostics"], [
            {"kind": "anthropic_strict_tools_fallback", "reason": "strict_tool_limits_exceeded"},
        ])
        retained.append("result.typed-fallback-diagnostic")
    elif provider == "bedrock" and case in {
        "validation", "cut", "cut_alternate_id", "cut_oversize_id",
        "stream_error", "error_after_stop", "header_error", "wrong_role",
    }:
        pi_ids = [d["details"]["requestId"] for d in left["diagnostics"]
                  if d["type"] == "bedrock_response_failure" and "requestId" in d["details"]]
        rust_ids = [d["detail"] for d in right["diagnostics"]
                    if (d["kind"], d["reason"]) == ("bedrock_response_failure", "request_id")]
        compare("result.request-id", pi_ids, rust_ids)
        details = {"requestId": pi_ids[0]} if pi_ids else {}
        if case == "validation":
            details.update(status=400, errorCode="ValidationException")
        codes = {"stream_error": "ModelStreamErrorException", "error_after_stop": "ModelStreamErrorException",
                 "header_error": "FixtureTransportException"}
        if case in codes:
            details["errorCode"] = codes[case]
        compare("result.pi-stream-fault", left["diagnostics"],
                [{"type": "bedrock_response_failure", "details": details}] if details else [])
        kinds = []
        if case in codes:
            reason = "transport_error" if case == "header_error" else codes[case]
            kinds.append(("bedrock_stream_error", reason))
        if rust_ids:
            kinds.append(("bedrock_response_failure", "request_id"))
        compare("result.rust-stream-fault", [(d["kind"], d["reason"]) for d in right["diagnostics"]], kinds)
        if left["diagnostics"] != right["diagnostics"]:
            retained.append("result.smithy-diagnostic-shape")
    else:
        compare("result.diagnostics", left["diagnostics"], right["diagnostics"])
    return unexpected, retained


def compare_open_code_chat(compare, family: str, side: str, spec: dict, run: dict) -> None:
    call, requests = run["call"], run["requests"]
    resolved = spec["entry"] in {"models-simple", "prepared", "typed"}
    prefix = [["resolver"]] if resolved else []
    if "transformExpected" in spec:
        prefix += [["headers", spec["transformExpected"]], ["headers_return"]]
    prefix.append(["payload"])
    result = call["result"]
    if spec.get("headerError"):
        compare(f"{side}.header-error.sends", requests, [])
        compare(f"{side}.header-error.hooks", call["hooks"], prefix)
        compare(f"{side}.header-error.events", call["events"], [["error"]])
        compare(f"{side}.header-error.result", (result["stop"], result["text"], result["id"]),
                ("error", "", None))
        compare(f"{side}.header-error.present", bool(result["error"]), True)
        if side == "Rust":
            compare("Rust.header-error.typed", result.get("request_rejected"), True)
            error = result["error"] or ""
            compare("Rust.header-error.name", spec.get("headerErrorName", "x-opencode-session") in error.lower(), True)
            compare("Rust.header-error.redacted", "private-fixture" in error, False)
        return
    if family != "gemini":
        prefix.append(["response", 200, "accepted"])
    compare(f"{side}.hooks.prefix", call["hooks"][:len(prefix)], prefix)
    compare(f"{side}.hooks.tail", all(row[0] == "raw" for row in call["hooks"][len(prefix):]), True)
    compare(f"{side}.request.count", len(requests), 1)
    compare(f"{side}.result.text", (result["stop"], result["text"], result["error"]), ("stop", "Hello", None))
    token = "resolved-provider-key" if resolved else "local-provider-key"
    for sent in requests:
        path, query, auth = {
            "anthropic": ("/v1/messages", "beta=true", [["x-api-key", token], ["anthropic-version", "2023-06-01"]]),
            "chat": ("/v1/chat/completions", None, [["authorization", f"Bearer {token}"]]),
            "gemini": (f"/v1beta/models/{spec.get('modelId', 'gemini-2.5-flash')}:streamGenerateContent", "alt=sse",
                       [["x-goog-api-key", token]]),
        }[family]
        compare(f"{side}.request.target",
                (sent["method"], sent["path"], sent["query"], sent["host_matches_peer"]), ("POST", path, query, True))
        compare(f"{side}.request.auth", sent["auth"], auth)
        compare(f"{side}.request.opencode-session", sent.get("opencode_session", object()), spec["opencodeSessionHeader"])
        compare(f"{side}.request.option-headers", sent.get("options_headers"), spec.get("observeHeaders"))


def write_json(path: Path, value: dict) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=True) + "\n", encoding="utf-8")


def compare_partial_json(snapshot: Path, executable: str, output: Path) -> list[dict]:
    cases = json.loads(PARTIAL.read_text(encoding="utf-8"))
    checkpoints = sum(map(len, cases.values()))
    command = [executable, PARTIAL_TEST, "--exact", "--nocapture"]
    runs = []
    for index in range(1, 4):
        sample = run_json(["node", "--experimental-import-meta-resolve", str(TOOLS / "streaming/observe_partial_json.mjs"),
                           str(snapshot), str(PARTIAL)], REPO_ROOT)
        require(sample["trace"]["checkpoints"], checkpoints, "Pi partial JSON checkpoints")
        trace = output / f"partial-{index}.json"
        write_json(trace, sample["trace"])
        if runs:
            require(file_hash(trace), runs[0]["pi"]["trace_sha256"], "repeatable partial JSON observations")
        rust = subprocess.run(command, cwd=REPO_ROOT, env=runtime_environment(), timeout=30, check=True,
                              capture_output=True, text=True, encoding="utf-8")
        require(rust.stdout.count(f"test {PARTIAL_TEST} ... "), 1, "named Rust partial JSON test executions")
        require(rust.stdout.count(f"PARTIAL_JSON {len(cases)} cases, {checkpoints} checkpoints"), 1,
                "Rust partial JSON checkpoints")
        require("test result: ok. 1 passed; 0 failed; 0 ignored" in rust.stdout, True, "Rust partial JSON result")
        stdout = output / f"partial-{index}.stdout"
        stdout.write_text(rust.stdout, encoding="utf-8")
        runs.append({
            "cases": len(cases), "checkpoints": checkpoints,
            "pi": {"command": sample["command"], "trace_sha256": file_hash(trace),
                   "stdout_sha256": sample["stdout_sha256"]},
            "rust": {"command": command, "test_executions": {PARTIAL_TEST: 1}, "stdout_sha256": file_hash(stdout)},
        })
    return runs


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--cargo-log", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path, help="new output directory")
    args = parser.parse_args()
    snapshot = args.snapshot.resolve(strict=True)
    output = args.output.resolve()
    output.mkdir()
    baseline = verify_inputs(snapshot)
    candidate = artifact(args.cargo_log.resolve(strict=True))
    inputs = {str(path.relative_to(REPO_ROOT)): file_hash(path)
              for path in (WIRE, PARTIAL, THREAD_FIXTURE, TRANSPORT_FIXTURE, DATA / "pi-1.6.1-anthropic-auth-wire.json",
                           DATA.parent / "external_sdk/provider_dependencies.rs",
                           DATA.parent / "external_sdk/provider_dependencies/anthropic_auth.rs",
                           DATA.parent / "external_sdk/provider_dependencies/anthropic_federation_transport.rs",
                           DATA.parent / "external_sdk/provider_dependencies/anthropic_threads.rs",
                           DATA.parent / "external_sdk/provider_dependencies/opencode.rs",
                           DATA.parent / "support/tls_fixtures.rs",
                           Path(__file__).with_name("compare_anthropic_auth.py"), TOOLS / "providers/observe_anthropic_auth.mjs",
                           Path(__file__).with_name("compare_anthropic_federation_transport.py"),
                           TOOLS / "providers/observe_anthropic_federation_transport.mjs",
                           Path(__file__).with_name("compare_anthropic_threads.py"), TOOLS / "providers/observe_anthropic_threads.mjs",
                           Path(__file__).resolve(), TOOLS / "providers/observe_provider_wire.mjs",
                           TOOLS / "streaming/observe_partial_json.mjs")}
    command = [candidate["executables"]["external_sdk"], "provider_dependencies::", "--nocapture", "--test-threads=1"]
    environment = runtime_environment() | {"OPI_PI_PROVIDER_SNAPSHOT": str(snapshot)}
    runs, backends = [], []
    for index in range(1, 4):
        stdout, stderr = output / f"wire-{index}.stdout", output / f"wire-{index}.stderr"
        with stdout.open("wb") as capture, stderr.open("wb") as diagnostics:
            run = subprocess.run(command, cwd=REPO_ROOT, env=environment, timeout=240,
                                 stdout=capture, stderr=diagnostics)
        pairs, names = parse_observations(stdout.read_text(encoding="utf-8"))
        runs.append({"command": command, "exit": run.returncode, "test_executions": names,
                     "stdout_sha256": file_hash(stdout), "stderr_sha256": file_hash(stderr)})
        backends.append(pairs)
    pairs = backends[0]
    for index, repeat in enumerate(backends[1:], start=2):
        changed = sorted(key for key, row in repeat.items() if pairs[key] != row)
        if changed:
            raise ValueError(f"wire replay {index} changed these observations: {changed!r}")
    results = []
    for pair in pairs.values():
        unexpected, retained = compare_row(pair)
        results.append({"provider": pair["provider"], "case": pair["case"],
                        "unexpected": unexpected, "retained": retained})
    partial = compare_partial_json(snapshot, candidate["executables"]["public_utilities"], output)
    for filename, digest in candidate["artifacts"].items():
        require(file_hash(Path(filename)), digest, filename)
    require(file_hash(Path(candidate["cargo_log"])), candidate["cargo_log_sha256"], "settled Cargo log")
    require(file_hash(REPO_ROOT / "Cargo.lock"), candidate["cargo_lock_sha256"], "candidate Cargo.lock")
    for filename, digest in inputs.items():
        require(file_hash(REPO_ROOT / filename), digest, filename)
    passed = all(r["exit"] == 0 for r in runs) and not any(r["unexpected"] for r in results)
    write_json(output / "report.json", {
        "platform": platform.platform(), "baseline": baseline, "candidate": candidate,
        "inputs": inputs,
        "runs": runs, "partial_runs": partial, "cases": results, "passed": passed,
    })
    print(json.dumps({"cases": len(results), "repeats": len(runs), "passed": passed,
                      "unexpected": [row for row in results if row["unexpected"]]}, ensure_ascii=True))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
