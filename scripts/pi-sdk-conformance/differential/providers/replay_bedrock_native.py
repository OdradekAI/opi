"""Pair Bedrock native requests and Smithy admission using local HTTPS."""
import json
from pathlib import Path
import platform
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from agent.replay_agent_strict_cleanup import TLS, TOOLS, arguments, write
from sdk.replay_schema_corpus import build_probe
from lifecycle.replay_telemetry import require, verify_baseline


PI = TOOLS / "providers/observe_bedrock_native.mjs"
RUST = PI.with_suffix(".rs")
SEED = 0x5333_0000_2026_0001
CLAUDE = "anthropic.claude-sonnet-4-6"
STRICT = "global.openai.gpt-6.1-terra"


def jitter_draws():
    # Same full-jitter input on each side. UUIDs and signature clocks are untouched.
    mask = (1 << 64) - 1
    state = SEED
    for _ in range(102):
        state = (state + 0x9E3779B97F4A7C15) & mask
        bits = (state ^ (state >> 30)) * 0xBF58476D1CE4E5B9 & mask
        bits = (bits ^ (bits >> 27)) * 0x94D049BB133111EB & mask
        yield ((bits ^ (bits >> 31)) >> 11) / (1 << 53)


def fixture(*, include_retry_headers=True, include_retry_transports=True, include_h2_standard_repeat=True):
    cases = []

    def native(name, replies=("ok",), **options):
        cases.append(dict(id=name, replies=list(replies), model=CLAUDE, maxAttempts=3, **options))

    native("metadata-absent")
    native("metadata-empty", metadata={})
    boundary = {str(i).rjust(64, "k"): "x" * 256 for i in range(50)}
    native("metadata-at-limit", metadata=boundary, toolChoice=True)
    native("metadata-pairs-51", ("validation",), metadata=boundary | {"overflow": "x"})
    native("metadata-key-65", ("validation",), metadata={"k" * 65: "x"})
    native("metadata-value-257", ("validation",), metadata={"k": "x" * 257})
    native("metadata-prefix", ("validation",), metadata={"aws:tag": "x"})
    native("metadata-empty-strings", metadata={"": "", "key": ""})
    native("metadata-unicode-space", metadata={" 例🙂 ": " 值\t "})
    guard = {
        "guardrailIdentifier": "fixture-guardrail", "guardrailVersion": "1",
        "trace": "enabled_full", "streamProcessingMode": "async", "ignored": "fixture",
    }
    native("guardrail-enabled", patch={"guardrailConfig": guard})
    native("guardrail-null", patch={"guardrailConfig": None})
    native("guardrail-empty", patch={"guardrailConfig": {}})
    native("guardrail-incomplete", ("validation",), patch={"guardrailConfig": {"guardrailIdentifier": "fixture-guardrail"}})
    replace = {"guardrailConfig": guard | {"trace": None}}
    native("guardrail-intervened", reason="guardrail_intervened", patch=replace)
    native("guardrail-filtered", reason="content_filtered", patch=replace)
    native("guardrail-tail-observer-error", reason="guardrail_intervened", patch=replace, failTail=True)

    def controlled(name, replies, attempts, **options):
        cases.append(dict(id=name, replies=replies, model=STRICT, maxAttempts=attempts, controlled=True, **options))

    controlled("attempt-cap", ["transient"] * 2, 2)
    controlled("quota-transient", ["transient"] * 36, 102)
    controlled("quota-throttle", ["throttle"] * 101, 102)
    controlled("quota-mixed-exact", ["transient"] * 35 + ["throttle"] * 3, 102)
    controlled("quota-strict-shared", ["transient"] * 35 + ["strict", "transient"], 102, strict=True)
    controlled("quota-next-call", ["transient", "ok"], 102, strict=True)
    controlled("adaptive-quota-mixed", ["throttle"] + ["transient"] * 35 + ["throttle"] * 2,
               102, adaptive=True)
    controlled("adaptive-retry-cancel", ["throttle"], 2, cancel="retry")
    controlled("adaptive-refill-recheck", ["throttle"], 2, cancel="recheck")
    controlled("adaptive-rebuild-cancel-before", ["throttle", "strict"], 2, strict=True, cancel="before")
    controlled("adaptive-rebuild-cancel-after", ["throttle", "strict", "hold"], 2, strict=True, cancel="after")
    controlled("adaptive-after-cleanup", ["ok"], 2, strict=True, cleanup="adaptive-rebuild-cancel-after")
    if include_retry_headers:
        standard = ["retry-after", "1.2"]
        aws = ["x-amz-retry-after", "850"]
        controlled("retry-standard-first", ["transient", "ok"], 2, retryHeaders=[standard, aws],
                   hintMs=1200)
        controlled("retry-aws-first", ["transient", "ok"], 2, retryHeaders=[aws, standard],
                   hintMs=850)
        controlled("retry-invalid-standard-first", ["transient", "ok"], 2,
                   retryHeaders=[["retry-after", "invalid"], aws])
        controlled("retry-invalid-aws-first", ["transient", "ok"], 2,
                   retryHeaders=[["x-amz-retry-after", "invalid"], standard])
        native("retry-header-backoff-cancel", ("transient",), cancel="backoff",
               retryHeaders=[aws, standard], hintMs=850)
    if include_retry_headers and include_retry_transports:
        for protocol in ("h1", "h2"):
            transport = {"http2": True} if protocol == "h2" else {}
            for name, headers, hint in (
                ("standard-first", [standard, aws], 1200),
                ("aws-first", [aws, standard], 850),
                ("aws-repeat", [aws, ["x-amz-retry-after", "2400"]], None),
                ("aws-repeat-then-standard", [aws, standard, ["x-amz-retry-after", "2400"]], None),
                ("standard-before-aws-repeat", [standard, aws, ["x-amz-retry-after", "2400"]], 1200),
                ("aws-invalid-first", [["x-amz-retry-after", "invalid"], standard], None),
                ("standard-invalid-first", [["retry-after", "invalid"], aws], None),
            ):
                controlled(f"retry-{protocol}-{name}", ["transient", "ok"], 2,
                           retryHeaders=headers, **({"hintMs": hint} if hint is not None else {}), **transport)
        controlled("retry-h1-standard-repeat", ["transient", "ok"], 2,
                   retryHeaders=[standard, aws, ["Retry-After", "2.4"]], hintMs=1200)
        controlled("retry-h1-standard-invalid-repeat", ["transient", "ok"], 2,
                   retryHeaders=[["retry-after", "invalid"], aws, standard])
        native("retry-h2-header-backoff-cancel", ("transient",), cancel="backoff",
               retryHeaders=[aws, standard], hintMs=850, http2=True)
        if include_h2_standard_repeat:
            repeat = ["retry-after", "2.4"]
            for name, headers, hint in (
                ("standard-repeat", [standard, repeat], 1200),
                ("standard-repeat-first", [standard, repeat, aws], 1200),
                ("standard-invalid-repeat", [["retry-after", "invalid"], repeat, aws], None),
                ("aws-before-standard-repeat", [aws, standard, repeat], 850),
            ):
                controlled(f"retry-h2-{name}", ["transient", "ok"], 2,
                           http2=True, repeatedStandard=True, retryHeaders=headers,
                           **({"hintMs": hint} if hint is not None else {}))
            native("retry-h2-standard-repeat-cancel", ("transient",), cancel="backoff",
                   retryHeaders=[standard, repeat, aws], hintMs=1200, http2=True, repeatedStandard=True)
    return {
        "cases": cases, "seed": SEED, "draws": list(jitter_draws()), "maxTokens": 37,
        "schema": {"type": "object", "properties": {"query": {"type": "string"}}},
        "tail": {"usage": {"inputTokens": 21, "outputTokens": 5, "totalTokens": 26},
                 "metrics": {"latencyMs": 13},
                 "trace": {"guardrail": {"actionReason": "fixture", "modelOutput": ["sample"]}}},
    }


def replay(args):
    output = args.output.resolve()
    output.mkdir()
    snapshot = args.snapshot.resolve(strict=True)
    manifest = fixture()
    path = output / "cases.json"
    write(path, manifest)
    modules = ("index", "models", "session-resources", "api/bedrock-converse-stream", "providers/amazon-bedrock")
    baseline = verify_baseline(snapshot, [f"packages/ai/src/{name}.ts" for name in modules],
                              [("ai", name + ".js") for name in modules])
    for name, entry, version in (
        ("@smithy/core", "dist-cjs/submodules/retry/index.js", "3.41.1"),
        ("@smithy/node-http-handler", "dist-cjs/index.js", "4.12.1"),
        ("@aws-sdk/client-bedrock-runtime", "dist-cjs/index.js", "3.1127.0"),
    ):
        package = snapshot.parent / "node_modules" / name
        metadata = json.loads((package / "package.json").read_bytes())
        require(metadata["version"], version, name)
        baseline["dist"][f"{name}/{entry}"] = file_hash(package / entry)
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True, stem="observe-bedrock-native",
                            externs=frozenset({"opi_ai", "serde_json", "tokio", "tokio_util", "futures_util"}))
    peer_source = PI.with_name("bedrock_repeated_retry_peer.rs")
    peer = build_probe(args.cargo_log, output, source=peer_source, release=True, stem="bedrock-repeated-retry-peer",
                       externs=frozenset({"http_body_util", "hyper", "hyper_util", "rustls", "serde_json",
                                          "sha2", "tokio", "tokio_rustls"}), cargo_native_links=True)
    command = ["node", "--experimental-import-meta-resolve", str(PI), str(snapshot), candidate["exe"],
               str(path), str(TLS), peer["exe"]]
    proofs = []
    for index in range(1, args.rounds + 1):
        target = output / f"round-{index}.json"
        with target.open("xb") as stdout, target.with_suffix(".stderr").open("xb") as stderr:
            run = subprocess.run(command, cwd=REPO_ROOT, env=runtime_environment() | {
                "NODE_EXTRA_CA_CERTS": str(TLS / "ca.pem"),
            }, stdout=stdout, stderr=stderr, timeout=90)
        require(run.returncode, 0, f"loopback trace (see {target.with_suffix('.stderr')})")
        proofs.append({"trace": target.name, "sha256": file_hash(target)})
        print(f"round {index}: {len(manifest['cases'])} Bedrock cases", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged release consumer")
    require(file_hash(Path(peer["exe"])), peer["sha256"], "unchanged HTTP/2 fixture peer")
    sources = [PI, RUST, peer_source, PI.parents[1] / "wire_q05_frames.mjs", Path(__file__).resolve(), path,
               Path(__file__).with_name("compare_bedrock_native.py"),
               *[REPO_ROOT / "crates/opi-ai/src" / name for name in
                 ("api/bedrock.rs", "retry.rs", "retry/smithy.rs", "models/prepared_call.rs", "callbacks.rs")],
               *[TLS / name for name in ("ca.pem", "server.pem", "server.key")], REPO_ROOT / "Cargo.lock"]
    write(output / "report.json", {"baseline": baseline, "candidate": candidate, "peer": peer, "command": command,
          "platform": platform.platform(), "rounds": proofs,
          "sources": {str(source): file_hash(source) for source in sources}})
    return output


if __name__ == "__main__":
    args = arguments(__doc__)
    output = replay(args)
    if not args.observe_only:
        from providers.compare_bedrock_native import grade
        grade(output)
