"""Compare public Pi 1.6.1 and Rust Models calls on a shared HTTP peer."""

from __future__ import annotations

import argparse
import json
import platform
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline


FIXTURE = FIXTURE_DIR / "models-dispatch.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/catalog/observe_models_dispatch.mjs"
RUST_TEST = "paired_models_dispatch::observe_models_dispatch"
AI_UNITS = (
    "index", "models", "auth/resolve", "auth/helpers", "utils/transcript", "utils/estimate",
    "api/lazy", "api/simple-options", "api/openai-completions", "api/openai-completions.lazy",
    "api/openai-responses", "api/openai-responses.lazy", "providers/openai",
)
HEADERS = ("authorization", "x-layer", "x-drop", "x-model", "x-resolver", "x-transformed")


def encoded(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def frame(data, event=None):
    prefix = f"event: {event}\n" if event else ""
    return f"{prefix}data: {encoded(data)}\n\n"


def sse(model, responses):
    output = "fixture answer"
    if not responses:
        def chunk(delta, finish=None, **extra):
            return frame({
                "id": "dispatch-chat", "object": "chat.completion.chunk",
                "created": 1, "model": model,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}], **extra,
            })

        return "".join([
            chunk({"role": "assistant", "content": output}),
            chunk({}, "stop", usage={"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}),
            "data: [DONE]\n\n",
        ])
    response = {"id": "dispatch-response", "model": model, "status": "in_progress", "output": []}
    message = {"id": "msg_fixture", "role": "assistant", "type": "message", "content": []}
    text = {"type": "output_text", "text": output, "annotations": []}
    completed = {**message, "status": "completed", "content": [text]}
    events = [
        ("response.created", {"response": response}),
        ("response.output_item.added", {"output_index": 0, "item": {**message, "status": "in_progress"}}),
        ("response.content_part.added", {"output_index": 0, "content_index": 0, "part": {**text, "text": ""}}),
        ("response.output_text.delta", {"output_index": 0, "content_index": 0, "delta": output}),
        ("response.output_text.done", {"output_index": 0, "content_index": 0, "text": output}),
        ("response.output_item.done", {"output_index": 0, "item": completed}),
        ("response.completed", {"response": {
            **response, "status": "completed", "output": [completed],
            "usage": {"input_tokens": 12, "output_tokens": 3, "total_tokens": 15},
        }}),
    ]
    return "".join(frame({"type": event, **data}, event) for event, data in events)


class Peer(ThreadingHTTPServer):
    def __init__(self, cases):
        self.replies = {case["id"]: case.get("reply", 200) for case in cases}
        self.wire = []
        super().__init__(("127.0.0.1", 0), Handler)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        case_id = self.headers.get("x-dispatch-case")
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.wire.append({
            "id": case_id, "path": self.path, "method": "POST",
            "headers": dict(self.headers.items()), "body": body,
        })
        status = self.server.replies.get(case_id, 404)
        if not (self.path.endswith("/chat/completions") or self.path.endswith("/responses")):
            status = 404
        if status == 200:
            data = sse(body.get("model"), self.path.endswith("/responses")).encode()
            content_type = "text/event-stream"
        else:
            data = encoded({"error": {"message": "fixture-upstream-private-detail", "type": "fixture_error"}}).encode()
            content_type = "application/json"
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(command, env, out, runtime):
    completed = subprocess.run(
        command, cwd=REPO_ROOT, env=env, capture_output=True, timeout=180, check=False,
    )
    stdout, stderr = (out / f"{runtime}.{suffix}" for suffix in ("stdout", "stderr"))
    stdout.write_bytes(completed.stdout)
    stderr.write_bytes(completed.stderr)
    require(completed.returncode, 0, f"{runtime} exit, see {stderr}")
    metadata = {
        "command": command, "exit": completed.returncode,
        "stdout_sha256": file_hash(stdout), "stderr_sha256": file_hash(stderr),
    }
    if runtime == "pi":
        return json.loads(completed.stdout), metadata
    lines = completed.stdout.decode("utf-8").splitlines()
    require(sum(line.startswith("test result: ok. 1 passed; 0 failed; 0 ignored;") for line in lines),
            1, "Rust probe ran exactly once")
    return [json.loads(line.split("MODELS_DISPATCH ", 1)[1])
            for line in lines if "MODELS_DISPATCH {" in line], metadata


def request_projection(request):
    headers = {name.lower(): value for name, value in request["headers"].items()}
    return {
        "path": request["path"], "method": request["method"], "body": request["body"],
        "headers": {name: headers[name] for name in HEADERS if name in headers},
    }


def comparable_request(request):
    projection = request_projection(request)
    if projection["path"].endswith("/responses"):
        # The Responses wire accepts either the text shorthand or one text
        # part. check_row asserts the original form before comparing content.
        body = projection["body"]
        body = {**body, "input": [
            {**item, "content": [{"type": "input_text", "text": item["content"]}]}
            if item["role"] == "user" and isinstance(item["content"], str) else item
            for item in body["input"]
        ]}
        projection["body"] = body
    return projection


def expected_status(spec, runtime):
    failure = spec.get("failure")
    if failure in ("preCancelled", "authCancelled"):
        return None, "aborted"
    if failure and (failure != "protected" or runtime == "rust"):
        return None, "error"
    status = spec.get("reply", 200)
    return status, "stop" if status == 200 else "error"


def check_row(runtime, spec, row, requests):
    ident = spec["id"]
    if row.get("timeout"):
        raise ValueError("timed out waiting for authentic facade progress")
    status, stop = expected_status(spec, runtime)
    trace = []
    failure = spec.get("failure")
    if spec["provider"] == "openai":
        if spec["auth"] != "explicit":
            trace.append("store")
        if spec["auth"] in ("ambient", "missing"):
            trace.append("ambient")
    elif failure not in ("unknown", "preCancelled") and not (runtime == "rust" and failure == "wire"):
        trace.append("auth")
    if failure not in ("credential", "unknown", "preCancelled", "authCancelled") and not (
        runtime == "rust" and failure == "wire"
    ):
        trace.append("headers")
    if status is not None or failure == "payload":
        trace.append("payload")
    if status is not None:
        trace.append(f"response:{status}")
    trace.append("settled")
    require(row["trace"], trace, "auth/callback/settlement stages")
    result = row["result"]
    responses = spec.get("wire") == "responses"
    require(result["provider"], spec["provider"], "terminal provider")
    require(result["wire"], "openai-responses" if responses else "openai-completions", "terminal wire")
    require(result["stop"], stop, "terminal stop")
    require(result["outcome"], ("ok" if stop == "stop" else "typedError") if runtime == "rust" else "message",
            "public result channel")
    require(result["model"], spec.get("model", "gpt-4.1-mini" if responses and spec["provider"] == "dispatch-a"
                                      else "gpt-4o-mini"), "terminal model")
    require(result["text"], "fixture answer" if stop == "stop" else "", "terminal text")
    require(result["responseId"], ("dispatch-response" if responses else "dispatch-chat") if stop == "stop" else None,
            "terminal response id")
    require(result["usage"], [12, 3, 0, 0] if stop == "stop" else [0, 0, 0, 0], "terminal usage")
    if runtime == "rust":
        require(result["apiKind"], "OpenAi", "chat API family")
        require(result["usageReported"], stop == "stop", "reported usage")
        if stop != "stop":
            require(bool(result["cause"]), True, "typed failure cause")
    require(result["error"] is not None, stop != "stop", "terminal diagnostic")
    expected_events = []
    if spec["entry"].startswith("stream"):
        expected_events = ["start", "text_start", "text_delta", "text_end", "done"] if stop == "stop" else ["error"]
    require(row["events"], expected_events, "terminal event and preceding events")
    require(row["eager"], spec.get("eager", False), "payload reached before polling")
    catalog_member = spec["provider"] == "openai" or (
        runtime == "pi" and spec["id"] not in ("unknown-provider", "caller-record", "unregistered-wire")
    )
    require(row["catalogMember"], catalog_member, "explicit record and catalog membership")
    if runtime == "pi":
        require(row["exactApi"], True, "exact API predicate")
    require(len(requests), int(status is not None), "actual POST count")
    if status != 200:
        if status is not None:
            require("fixture-upstream-private-detail" in result["error"], runtime == "pi", "diagnostic disclosure")
        if status is None:
            return
    request = request_projection(requests[0])
    headers, body = request["headers"], request["body"]
    require(request["path"], f"/{spec['provider']}/v1/" + ("responses" if responses else "chat/completions"),
            "actual request endpoint")
    auth = ("synthetic-override" if failure == "protected" else "synthetic-" + spec.get("auth", spec["provider"]))
    require(headers["authorization"], f"Bearer {auth}", "actual dispatched key")
    require(headers["x-layer"], "call", "call header overrides resolver/model headers")
    require(headers["x-transformed"], "call", "header transform sees final layer")
    require(headers["x-model"], "declared", "model header survives the merge")
    require(headers.get("x-resolver"), None if spec["provider"] == "openai" else spec["provider"],
            "resolver header survives the merge")
    require("x-drop" in headers, False, "header tombstone applied")
    require(body["user"], "fixture-transformed-payload", "actual transformed body")
    require(body["model"], result["model"], "actual model")
    if responses:
        user_texts = [item["content"] for item in body["input"] if item["role"] == "user"]
        expected_texts = ["Dispatch this", "Use the current tools"] if spec.get("tools") == "delta" else ["Dispatch this"]
        if runtime == "pi":
            expected_texts = [[{"type": "input_text", "text": text}] for text in expected_texts]
        require(user_texts, expected_texts, "original Responses text encoding")
    if spec.get("temperature") is not None:
        require(body["temperature"], spec["temperature"], "temperature")
    if "expectLimit" in spec or spec.get("maxTokens") is not None or ident == "output-native-omitted":
        field = "max_output_tokens" if responses else "max_completion_tokens"
        require(body.get(field), spec.get("expectLimit", spec.get("maxTokens")), "actual output limit")
    if spec.get("tools") == "delta":
        tools = [entry if responses else entry["function"] for entry in body["tools"]]
        require([tool["name"] for tool in tools], ["lookup", "summarize"], "ordered current declarations")
        require(tools[0]["parameters"]["required"], ["sku"], "replacement declaration schema")
        require(tools[0]["description"], "Current lookup", "replacement tool description")
    if spec.get("tools") == "history":
        if spec.get("requireToolsWithHistory"):
            require(body["tools"], [], "required empty tool array")
        else:
            require("tools" in body, False, "absent empty tool declaration")
        require([message["role"] for message in body["messages"]], ["user", "assistant", "tool"], "tool history roles")
    if ident == "compat-no-history":
        require("tools" in body, False, "flag is inactive without tool history")
    if spec.get("choice") == "named":
        expected = ({"type": "function", "name": "lookup"} if responses else
                    {"type": "function", "function": {"name": "lookup"}})
        require(body["tool_choice"], expected, "native named tool choice")
    if spec.get("choice") == "none":
        require(body["tool_choice"], "none", "neutral tool choice")
    if spec.get("tier"):
        require(body["service_tier"], spec["tier"], "native service tier")


def compare(cases, runs):
    violations = []
    for runtime, observed in runs.items():
        require([row["id"] for row in observed["rows"]], [spec["id"] for spec in cases], f"{runtime} case identities")
        received = {spec["id"]: [] for spec in cases}
        for hit in observed["wire"]:
            if hit["id"] not in received:
                violations.append(f"{runtime} unexpected request: {hit['id']!r} {hit['path']}")
            else:
                received[hit["id"]].append(hit)
        for spec, row in zip(cases, observed["rows"], strict=True):
            try:
                check_row(runtime, spec, row, received[spec["id"]])
            except (ValueError, KeyError, TypeError) as error:
                violations.append(f"{runtime} {spec['id']}: {error}")
    pi = {hit["id"]: comparable_request(hit) for hit in runs["pi"]["wire"]}
    rust = {hit["id"]: comparable_request(hit) for hit in runs["rust"]["wire"]}
    for name in sorted(pi.keys() & rust.keys()):
        try:
            require(rust[name], pi[name], "actual request mismatch")
        except ValueError as error:
            violations.append(f"pair {name}: {error}")
    return violations


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        snapshot = args.snapshot.resolve(strict=True)
        material = verify_baseline(
            snapshot, [f"packages/ai/src/{unit}.ts" for unit in AI_UNITS]
            + ["packages/ai/test/clamp-max-tokens.test.ts", "packages/ai/test/openai-completions-empty-tools.test.ts",
               "packages/ai/test/models-runtime.test.ts"], [("ai", f"{unit}.js") for unit in AI_UNITS],
        )
        executable = args.rust_executable.resolve(strict=True)
    except (FileNotFoundError, ValueError, AssertionError) as error:
        parser.error(str(error))
    if args.output.exists():
        parser.error("--output must be a new directory")
    args.output.mkdir(parents=True)
    cases = json.loads(FIXTURE.read_bytes())["cases"]
    env = runtime_environment()
    runs = {}
    with Peer(cases) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            endpoint = f"http://127.0.0.1:{server.server_port}"
            installed = snapshot.parent / "node_modules/@earendil-works/pi-ai/dist"
            commands = {
                "pi": ["node", str(OBSERVER), str(installed), str(FIXTURE), endpoint],
                "rust": [str(executable), "--ignored", "--exact", RUST_TEST, "--nocapture", "--test-threads=1"],
            }
            for runtime, command in commands.items():
                server.wire.clear()
                rows, execution = run(command, env | {
                    "OPI_MODELS_DISPATCH_ORIGIN": endpoint, "OPI_MODELS_DISPATCH_CASES": str(FIXTURE),
                }, args.output, runtime)
                runs[runtime] = {"rows": rows, "wire": list(server.wire), **execution}
        finally:
            server.shutdown()
            thread.join()
    violations = compare(cases, runs)
    report = {
        "platform": platform.system(), "pi": material,
        "rust": {"executable": str(executable), "sha256": file_hash(executable),
                 "lock_sha256": file_hash(REPO_ROOT / "Cargo.lock")},
        "fixture_sha256": file_hash(FIXTURE), "observer_sha256": file_hash(OBSERVER),
        "comparator_sha256": file_hash(Path(__file__)), "runs": runs, "violations": violations,
    }
    (args.output / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for violation in violations:
        print(violation, file=sys.stderr)
    print(f"{platform.system()}: {len(cases)} cases, {len(runs['pi']['wire'])} Pi and "
          f"{len(runs['rust']['wire'])} Rust requests, {len(violations)} differences requiring action")
    return int(bool(violations))


if __name__ == "__main__":
    sys.exit(main())
