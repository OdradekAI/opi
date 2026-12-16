"""Compare the published Pi Faux provider and opi-ai's public test support."""

from __future__ import annotations

import argparse
import copy
import json
import re
import subprocess
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from streaming.replay_overflow import Checks
from lifecycle.replay_telemetry import verify_baseline


FIXTURE = FIXTURE_DIR / "faux.json"
TYPES = FIXTURE_DIR / "faux-types.mts"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/hosts/observe_faux.mjs"
TEST = "paired_faux::observe_pi_1_6_1_faux"
SOURCES = tuple("packages/ai/" + path for path in (
    "package.json", "src/index.ts", "src/compat.ts", "src/models.ts", "src/types.ts",
    "src/api/lazy.ts", "src/providers/faux.ts", "src/utils/event-stream.ts",
    "src/utils/text.ts", "src/utils/transcript.ts", "src/utils/streaming-json.ts",
    "test/faux-provider.test.ts", "test/providers.test.ts",
))
DIST = tuple(("ai", path + suffix) for path in (
    "index", "compat", "models", "types", "api/lazy", "providers/faux",
    "utils/event-stream", "utils/text", "utils/transcript", "utils/streaming-json",
) for suffix in (".js", ".d.ts"))

PRE_CANCEL = {"cancel-before-dispatch": "OpenAi", "local-cancel": "generated", "submit-pre-cancel": "generated"}
TYPED_ERRORS = {
    **dict.fromkeys(PRE_CANCEL, "Cancelled"),
    **dict.fromkeys(("cancel-text", "cancel-thinking", "cancel-tool", "explicit-abort"), "Cancelled"),
    **dict.fromkeys(("empty-queue", "factory-reject", "invalid-pending", "explicit-error",
                     "failure-ready", "failure-replayed"), "Stream"),
    "callback-reject": "Request", "cancelled-handle": "Config", "unknown-job": "Config",
}
DEFERRED = {"submit", "pending", "submit-failure", "failure-pending", "submit-cancel", "pending-after-local-cancel"}
COMPLEX_ROLES = ["system", "user", "assistant", "toolResult", "system"]


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, ensure_ascii=True) + "\n", encoding="utf-8")


def observe(output, runtime, command, env):
    completed = subprocess.run(command, cwd=REPO_ROOT, env=env, capture_output=True, timeout=45, check=False)
    (output / f"{runtime}.stdout").write_bytes(completed.stdout)
    (output / f"{runtime}.stderr").write_bytes(completed.stderr)
    write_json(output / f"{runtime}-command.json", {"argv": command, "exit": completed.returncode})
    completed.check_returncode()
    if runtime == "rust":
        marker = b"OPI_FAUX_TRACE="
        traces = [line.removeprefix(marker) for line in completed.stdout.splitlines() if line.startswith(marker)]
        if len(traces) != 1 or b"1 passed; 0 failed" not in completed.stdout:
            raise ValueError("the exact Rust observer must run and emit one trace")
        trace = json.loads(traces[0])
    else:
        trace = json.loads(completed.stdout)
    write_json(output / f"{runtime}.json", trace)
    return trace


def comparable_reply(check, original, case, runtime, scope):
    result = copy.deepcopy(original)
    if result is None:
        return result
    if case in PRE_CANCEL:
        check(result["error"], "cancelled" if runtime == "rust" else "This operation was aborted", scope + " setup cancellation")
        check(result["usage"], [0, 0, 0, 0, None if runtime == "rust" else 0], scope + " unreported setup usage")
        if runtime == "rust":
            check(result["api"], PRE_CANCEL[case], scope + " setup API identity")
            result["api"] = "generated"
            result["usage"][-1] = 0
        result["error"] = "pre-cancelled"
    elif case == "callback-reject":
        error = "controlled observer error"
        check(result["error"], "callback phase failed: response callback failed: " + error if runtime == "rust" else error,
              scope + " response callback diagnostic")
        result["error"] = error
    elif case == "cancelled-handle":
        check(bool(re.fullmatch(r"Faux deferred response was cancelled: deferred:[^\s]+", result["error"])),
              True, scope + " cancelled opaque handle")
        result["error"] = "Faux deferred response was cancelled"
    return result


def compare_events(check, pi, rust, case, label):
    check(len(pi), len(rust), label + " event count")
    text = {}
    for i, (left, right) in enumerate(zip(pi, rust)):
        name = f"{label} event {i}"
        check(right[:3], left[:3], name + " kind, block index and delta")
        kind, index, value = right[:3]
        a = comparable_reply(check, left[3], case, "pi", name)
        b = comparable_reply(check, right[3], case, "rust", name)
        if not kind.endswith(("_start", "_delta")):
            check(b, a, name + " full snapshot")
            continue

        # Pi reuses the active mutable content block while the events are
        # buffered. Compare completed blocks and the active block's identity.
        # Validate the immutable Rust text against the emitted delta sequence.
        pi_blocks, rust_blocks = a.pop("content"), b.pop("content")
        check(b, a, name + " snapshot metadata")
        check((len(pi_blocks), len(rust_blocks)), (index + 1, index + 1), name + " visible block count")
        check(rust_blocks[:index], pi_blocks[:index], name + " preceding blocks")
        if len(pi_blocks) <= index or len(rust_blocks) <= index:
            continue
        pi_block, rust_block = pi_blocks[index], rust_blocks[index]
        check(rust_block["type"], pi_block["type"], name + " block kind")
        if rust_block["type"] == "toolCall":
            for key in ("id", "name"):
                check(rust_block[key], pi_block[key], name + " tool " + key)
            if kind == "toolcall_start":
                check(rust_block["arguments"], {}, name + " empty Rust tool snapshot")
            if case == "cancel-tool":
                check(rust_block["arguments"], pi_block["arguments"], name + " paced tool snapshot")
        else:
            field = rust_block["type"]
            if kind.endswith("_start"):
                text[index] = ""
            else:
                text[index] += value
            check(rust_block[field], text[index], name + " event-time Rust snapshot")
            check(pi_block[field].startswith(text[index]), True, name + " Pi active block contains the emitted prefix")


def compare(fixture, pi, rust):
    check = Checks()
    exports = ["createFauxCore", "fauxAssistantMessage", "fauxProvider", "fauxText", "fauxThinking", "fauxToolCall"]
    check(pi["public"]["exports"], exports, "Pi providers/faux exports")
    check(pi["public"]["root"], True, "Pi named exports also at root")
    check(pi["public"]["legacy"], ["legacy", "rejected"], "Pi compat registration and removal")
    check(pi["public"]["deferredParallelFactories"], 2, "Pi concurrent ready fetch may execute twice")
    for field in ("apiGenerated", "toolGenerated"):
        check(pi["public"][field], True, "Pi " + field)
        check(rust["public"][field], True, "Rust " + field)
    check(pi["fetches"], 0, "no Pi calls through global fetch")
    group_ids = [group["id"] for group in fixture["groups"]]
    for side, data in (("pi", pi), ("rust", rust)):
        check([group["id"] for group in data["groups"]], group_ids, side + " executed groups")
    for expected, left, right in zip(fixture["groups"], pi["groups"], rust["groups"]):
        name = expected["id"]
        check(right["catalog"], left["catalog"], name + " registered model metadata")
        for field in ("absent", "gone"):
            check([left[field], right[field]], [True, True], name + " " + field)
        action_ids = [action["id"] for action in expected["actions"] if "id" in action]
        for side, data in (("pi", left), ("rust", right)):
            check([action["id"] for action in data["actions"]], action_ids, f"{name} {side} executed cases")
        for a, b in zip(left["actions"], right["actions"]):
            case = a["id"]
            label = f"{name}/{case}"
            for field in ("phases", "remaining", "state", "sameHandle"):
                check(b[field], a[field], label + " " + field)
            check(a["cause"], None, label + " Pi in-band delivery")
            check(b["cause"], TYPED_ERRORS.get(case), label + " Rust typed delivery")
            check(comparable_reply(check, b["result"], case, "rust", label),
                  comparable_reply(check, a["result"], case, "pi", label), label + " final outcomes")
            compare_events(check, a["events"], b["events"], case, label)
            stop = ("deferred" if case in DEFERRED else "length" if case == "second" else
                    "toolUse" if case == "thinking-empty-text-tools" else
                    "aborted" if b["cause"] == "Cancelled" else "error" if case in TYPED_ERRORS else "stop")
            if case == "remote-cancel":
                check(b["result"], None, label + " cancellation acknowledgment")
                check(b["events"], [], label + " cancellation carries no assistant events")
            else:
                check(b["result"]["stop"], stop, label + " terminal reason")
                check(b["events"][-1][3], b["result"], label + " Rust result agrees with iteration")
                check(a["events"][-1][3], a["result"], label + " Pi result agrees with iteration")
            if case == "thinking-empty-text-tools":
                tool_args = [event[3]["content"][2]["arguments"] for event in b["events"]
                             if event[:2] == ["toolcall_delta", 2]]
                check(tool_args, [{}, {}, {"text": "hel"}, {"text": "hello"}], label + " incremental argument preview")
            if case == "ready":
                check(b["phases"], [["response", 200, 0],
                    ["factory", "faux-1", False, "deferred", None, 7, None, None, COMPLEX_ROLES, 1]],
                    label + " first factory sees original submission input")
            if case in {"pending", "pending-after-local-cancel"}:
                check(b["sameHandle"], True, label + " original opaque handle")
    return check


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=1)
    args = parser.parse_args(argv)
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    try:
        snapshot = args.snapshot.resolve()
        release = verify_baseline(snapshot, SOURCES, DIST)
        binary = args.rust_executable.resolve(strict=True)
        if not binary.is_file():
            raise ValueError("Rust executable must be a file")
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        env = runtime_environment()
        args.output.mkdir(parents=True, exist_ok=False)
        write_json(args.output / "inputs.json", {
            "pi": release, "fixture": file_hash(FIXTURE), "types": file_hash(TYPES),
            "runner": file_hash(Path(__file__)), "observer": file_hash(OBSERVER),
            "rust": {"path": str(binary), "sha256": file_hash(binary)},
        })
        for index in range(1, args.rounds + 1):
            output = args.output / f"round-{index}"
            output.mkdir()
            pi = observe(output, "pi", ["node", "--experimental-import-meta-resolve", str(OBSERVER),
                                        str(snapshot), str(FIXTURE)], env)
            rust = observe(output, "rust", [str(binary), TEST, "--ignored", "--exact", "--nocapture"],
                           {**env, "OPI_FAUX_SCENARIOS": str(FIXTURE)})
            check = compare(fixture, pi, rust)
            report = {"cases": sum(len(group["actions"]) for group in pi["groups"]),
                      "assertions": check.count, "mismatches": check.differences}
            write_json(output / "comparison.json", report)
            print(json.dumps({**report, "mismatches": len(check.differences), "round": index}))
            if check.differences:
                return 1
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"{parser.prog}: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
