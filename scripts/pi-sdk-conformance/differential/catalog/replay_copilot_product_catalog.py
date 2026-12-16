"""Pair the Copilot public shard, product discovery, and actual model requests."""

from __future__ import annotations

import argparse
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import re
import ssl
import subprocess
import sys
import threading
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from catalog.replay_copilot_catalog import TLS_FIXTURES, pem_fixture
from catalog.replay_openrouter_catalog import Reply as ChatReply, sse
from auth.replay_radius_profile import PRODUCT_ARCHIVE, PRODUCT_LOCK, Replay, terminal_reply
from catalog.replay_remote_catalog import (
    ETAG, HERE, NEW, NEW_MS, OLD, OLD_MS, SOURCES as REMOTE_SOURCES, chat, product_library, write,
)
from lifecycle.replay_telemetry import require, verify_baseline


DRIVER = "remote_catalog::tests::copilot::observe_copilot_product_catalog"
AI_MODULES = (
    "providers/github-copilot", "providers/github-copilot.models", "auth/oauth/github-copilot",
    "api/anthropic-messages", "api/openai-completions", "api/openai-responses",
    "api/openai-decisions", "api/typesafe-system-one",
)
SOURCES = (*REMOTE_SOURCES, *(f"packages/ai/src/{entry}.ts" for entry in AI_MODULES),
           "packages/coding-agent/src/core/provider-composer.ts",
           "packages/coding-agent/src/core/model-resolver.ts",
           "packages/coding-agent/src/core/runtime-credentials.ts",
           "packages/coding-agent/src/cli/list-models.ts",
           "packages/coding-agent/src/modes/rpc/rpc-mode.ts")
PROVIDER = "github-copilot"
PUBLIC = "/api/models/providers/" + PROVIDER
BASE = "gpt-6.1-sol"
LUNA = "gpt-6-luna-decisions"
MICROSOFT = "microsoft-decision-1"
SHARED = "fixture-shared"
SYSTEM_ONE = "fixture-system-one"
MESSAGES = "fixture-messages"
RESPONSES = "fixture-responses"
ENTITLEMENT_ONLY = "fixture-no-public-record"
HIDDEN = "gpt-6-luna"
PROMPT = "Check the Copilot catalog"
EVENTS = ["start", "text_start", "text_delta", "text_end", "done"]
ACCOUNTS = {
    "a": {"chat": [BASE, SHARED, MESSAGES, RESPONSES, ENTITLEMENT_ONLY, SYSTEM_ONE],
          "classifiers": [SYSTEM_ONE, BASE]},
    "b": {"chat": [MESSAGES], "classifiers": [SHARED]},
    "empty": {"chat": [], "classifiers": []},
    "legacy": {"chat": [BASE, SHARED]},
    "classifier-only": {"classifiers": [LUNA]},
    "oldest": {},
    "expired": {"chat": [SHARED], "classifiers": [SHARED], "expired": True},
}


def chat_row(id_, api, cap):
    return {**chat(id_, "Copilot catalog " + id_, api), "provider": PROVIDER,
            "maxTokens": cap, "input": ["text"]}


def classifier_row(id_, api):
    return {"id": id_, "type": "classifier", "api": api, "provider": PROVIDER,
            "name": "Copilot classifier " + id_, "input": ["text"], "contextWindow": 8192,
            "baseUrl": "https://catalog-fixture.invalid"}


SHARD = [
    chat_row(BASE, "openai-responses", 1024),
    chat_row(SHARED, "openai-completions", 1536),
    chat_row(MESSAGES, "anthropic-messages", 512),
    chat_row(RESPONSES, "openai-responses", 768),
    classifier_row(SHARED, "openai-decisions"),
    classifier_row(SYSTEM_ONE, "typesafe-system-one"),
]
BASE_CLASSIFIERS = {LUNA, MICROSOFT}
ALL_CLASSIFIERS = BASE_CLASSIFIERS | {SHARED, SYSTEM_ONE}
ADDED = {SHARED, MESSAGES, RESPONSES}


@dataclass(frozen=True)
class Reply:
    path: str
    status: int = 200
    account: str | None = None
    id: str | None = None
    validator: str | None = None
    modified: str | None = None
    marker: str | None = None


def shard(status=200, *, modified=NEW, validator=None, marker=None):
    return Reply(PUBLIC, status, validator=validator, modified=modified if status == 200 and not marker else None,
                 marker=marker)


def send(id_, route, account="a"):
    return Reply(f"/account-{account}/{route}", account=account, id=id_)


def step(name, account="a", op="offline", **options):
    return {"name": name, "account": account, "op": op, **options}


def expected(listed, classifiers, *, modified=None, changed=False, error=False, cancelled=False):
    return (listed, classifiers, modified, changed, error, cancelled)


CASES = {
    "merged-dispatch": (
        [step("cold", select=[BASE, SHARED, ENTITLEMENT_ONLY]),
         step("publish", op="force", select=[SHARED, HIDDEN, MESSAGES, RESPONSES, ENTITLEMENT_ONLY],
              send=[SHARED, MESSAGES, RESPONSES], classify=[SYSTEM_ONE]),
         step("fresh-normal", op="normal"), step("conditional", op="force"), step("cold-reopen")],
        [shard(), send(SHARED, "chat/completions"), send(MESSAGES, "v1/messages"),
         send(RESPONSES, "responses"), send(SYSTEM_ONE, "v1/systemone"),
         shard(304, validator=ETAG)],
        [expected({BASE}, set()), expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS, changed=True),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS, changed=True),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS)],
    ),
    "account-rotation": (
        [step("account-a", op="force"), step("switch-to-b", "b", reuse_picker=True,
              select=[SHARED, MESSAGES], send=[MESSAGES], classify=[SHARED]),
         step("reopen-b-explicit", "b", select=[SHARED], send=[SHARED]),
         step("switch-back", reuse_picker=True, select=[SHARED]),
         step("logout", None, reuse_picker=True, select=[BASE, SHARED])],
        [shard(), send(MESSAGES, "v1/messages", "b"), send(SHARED, "v1/decisions", "b"),
         send(SHARED, "chat/completions", "b")],
        [expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS, changed=True),
         expected({MESSAGES}, {SHARED}, modified=NEW_MS), expected({MESSAGES}, {SHARED}, modified=NEW_MS),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS), expected(set(), set(), modified=NEW_MS)],
    ),
    "old-and-empty-lists": (
        [step("older-no-classifiers", "legacy", "force", select=[SHARED, MESSAGES]),
         step("only-classifiers", "classifier-only", select=[MESSAGES]),
         step("no-lists", "oldest"), step("explicitly-empty", "empty", select=[BASE, SHARED])],
        [shard()],
        [expected({BASE, SHARED}, ALL_CLASSIFIERS, modified=NEW_MS, changed=True),
         expected(None, {LUNA}, modified=NEW_MS), expected(None, ALL_CLASSIFIERS, modified=NEW_MS),
         expected(set(), set(), modified=NEW_MS)],
    ),
    "expired-account-public-only": (
        [step("before", "expired", select=[SHARED]), step("public-refresh", "expired", "force"),
         step("offline-expired", "expired", select=[SHARED])],
        [shard()],
        [expected(set(), set()), expected({SHARED}, {SHARED}, modified=NEW_MS, changed=True),
         expected({SHARED}, {SHARED}, modified=NEW_MS)],
    ),
    "failure-cancel-and-reopen": (
        [step("publish", op="force"), step("retry-failed", op="force"), step("cancel-body", op="cancel"),
         step("reopen", select=[SHARED], send=[SHARED]), step("gone", op="force"), step("gone-reopen")],
        [shard(), *[shard(503, validator=ETAG)] * 3, shard(validator=ETAG, marker="cancel-body"),
         send(SHARED, "chat/completions"), shard(404, validator=ETAG)],
        [expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS, changed=True),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS, changed=True, error=True),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS, cancelled=True),
         expected({BASE} | ADDED, {SYSTEM_ONE}, modified=NEW_MS),
         expected({BASE}, set(), modified=0, changed=True), expected({BASE}, set(), modified=0)],
    ),
    "older-shard": (
        [step("older-publish", "oldest", "force"), step("older-reopen", select=[BASE, SHARED])],
        [shard(modified=OLD)],
        [expected(None, BASE_CLASSIFIERS, modified=OLD_MS, changed=True),
         expected({BASE}, set(), modified=OLD_MS)],
    ),
    "unconfigured": (
        [step("cold", None, select=[BASE]), step("force", None, "force", select=[BASE])],
        [],
        [expected(set(), set()), expected(set(), set())],
    ),
}


def response_events(id_):
    text = {"type": "output_text", "text": "ready", "annotations": []}
    item = {"id": "fixture-item", "type": "message", "role": "assistant", "status": "completed",
            "content": [text]}
    response = {"id": "fixture-response", "object": "response", "status": "completed",
                "created_at": 1, "model": id_, "output": [item],
                "usage": {"input_tokens": 2, "output_tokens": 1, "total_tokens": 3}}
    events = [
        {"type": "response.created", "response": {**response, "status": "in_progress", "output": []}},
        {"type": "response.output_item.added", "output_index": 0,
         "item": {**item, "status": "in_progress", "content": []}},
        {"type": "response.content_part.added", "item_id": item["id"], "output_index": 0,
         "content_index": 0, "part": {**text, "text": ""}},
        {"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0,
         "content_index": 0, "delta": "ready"},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": response},
    ]
    return "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()


def body_for(reply):
    if reply.path == PUBLIC:
        return "application/json", json.dumps(SHARD).encode() if reply.status == 200 else b""
    if reply.path.endswith("/decisions"):
        data = {"id": "decisions-id", "answers": [{"type": "predicate", "name": "approved", "probability": .8}]}
        return "application/json", json.dumps(data).encode()
    if reply.path.endswith("/systemone"):
        data = {"id": "systemone-id", "answers": {"approved": {"type": "noul", "noul": .8}}}
        return "application/json", json.dumps(data).encode()
    if reply.path.endswith("/responses"):
        return "text/event-stream", response_events(reply.id)
    return "text/event-stream", sse(ChatReply(reply.path, 200, model=reply.id))


@contextmanager
def server(directory, replies, tls=None):
    pending, requests, released, errors = deque(replies), [], [], []
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_GET(self):
            self.respond(None)

        def do_POST(self):
            self.respond(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))

        def respond(self, body):
            self.close_connection = True
            with lock:
                expected = pending[0] if pending else None
                if expected is None or expected.path != urlsplit(self.path).path:
                    errors.append(f"Unexpected {self.command} {self.path}")
                    self.send_error(400)
                    return
                reply = pending.popleft()
                requests.append({"method": self.command, "path": self.path, "status": reply.status, "body": body,
                                 "headers": {key.lower(): value for key, value in self.headers.items()}})
            self.send_response(reply.status)
            if reply.marker:
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", "4096")
                self.end_headers()
                self.wfile.write(b"{")
                self.wfile.flush()
                (directory / (reply.marker + ".ready")).touch()
                self.connection.settimeout(8)
                try:
                    if self.connection.recv(1):
                        errors.append("Unexpected data after held response")
                except ConnectionResetError:
                    pass
                except TimeoutError:
                    errors.append("Held response connection stayed open")
                released.append(reply.marker)
                return
            media, payload = body_for(reply)
            self.send_header("Content-Type", media)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            if reply.modified:
                self.send_header("Last-Modified", reply.modified)
                self.send_header("ETag", ETAG)
            self.end_headers()
            self.wfile.write(payload)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as service:
        if tls:
            service.socket = tls.wrap_socket(service.socket, server_side=True)
        thread = threading.Thread(target=service.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"{'https' if tls else 'http'}://127.0.0.1:{service.server_port}", requests, released
            require(errors, [], "fixture health")
            require(len(pending), 0, "unconsumed HTTP replies")
        finally:
            service.shutdown()
            thread.join()


def observe(runtime, command, directory, steps, replies, tls, ca):
    directory.mkdir(parents=True)
    env = runtime_environment() | {"RUST_MIN_STACK": "8388608", "PI_TELEMETRY": "0",
                                   "OPI_SESSIONS_DIR": str(directory / "sessions")}
    if runtime == "pi":
        env["NODE_EXTRA_CA_CERTS"] = str(ca)
        env["PI_CODING_AGENT_DIR"] = str(directory)
    else:
        env["OPI_COPILOT_PRODUCT_REPLAY"] = str(directory)
    with server(directory, replies, tls) as (origin, requests, released):
        write(directory / "input.json", {"origin": origin, "accounts": ACCOUNTS, "steps": steps})
        process = subprocess.run(command, cwd=directory, env=env, capture_output=True, timeout=45)
        (directory / "stdout.log").write_bytes(process.stdout)
        (directory / "stderr.log").write_bytes(process.stderr)
        write(directory / "wire.json", requests)
        require(process.returncode, 0, f"{runtime} observer, see {directory}")
        return {"origin": origin, "requests": requests, "released": released,
                "result": json.loads((directory / "result.json").read_text(encoding="utf-8"))}


def texts(value):
    if isinstance(value, str):
        return [value]
    return [part["text"] for part in value if part.get("type") in ("text", "input_text", "output_text")]


def chat_history(body):
    messages = body.get("messages", body.get("input"))
    return [(message["role"], "".join(texts(message["content"])))
            for message in messages if message.get("role") in ("user", "assistant")]


def wire_observations(runtime, observed, replies, prompt=PROMPT):
    require(len(observed["requests"]), len(replies), "request count")
    markers = [reply.marker for reply in replies if reply.marker]
    require(observed["released"], markers, "released connections")
    results = []
    for request, reply in zip(observed["requests"], replies, strict=True):
        url = urlsplit(request["path"])
        headers, body = request["headers"], request["body"]
        require(url.path, reply.path, "HTTP request endpoint")
        require(request["status"], reply.status, "HTTP fixture response")
        if url.path == PUBLIC:
            require(request["method"], "GET", "public catalog method")
            require(body, None, "public catalog body")
            require(headers.get("authorization"), None, "public catalog has no account credential")
            require(headers.get("cookie"), None, "public catalog has no account cookie")
            require(headers.get("if-none-match"), reply.validator, "public catalog validator")
            query = parse_qs(url.query)
            require(query["types"], ["chat,image,classifier"], "catalog operation types")
            if runtime == "rust":
                require(query["pi-version"], ["1.6.1"], "requested Pi catalog version")
            else:
                require("1.6.1" in headers["user-agent"], True, "Pi catalog client version")
            results.append(("GET", reply.status))
            continue
        require(request["method"], "POST", "model request method")
        token = f"tid=catalog-{reply.account};proxy-ep={urlsplit(observed['origin']).netloc}/account-{reply.account};"
        require(headers.get("authorization"), f"Bearer {token}", "selected Copilot account")
        require(headers.get("x-api-key"), None, "Copilot bearer authentication")
        require(body.get("model"), reply.id, "dispatched model")
        if url.path.endswith(("/chat/completions", "/messages", "/responses")):
            users = [text for role, text in chat_history(body) if role == "user"]
            require(users[-1:], [prompt], "model input")
            cap_field = {"completions": "max_completion_tokens", "messages": "max_tokens",
                         "responses": "max_output_tokens"}[url.path.rsplit("/", 1)[1]]
            require(body.get(cap_field), next(row["maxTokens"] for row in SHARD if row["id"] == reply.id),
                    "catalog output cap")
            query = parse_qs(url.query)
            require(query, {"beta": ["true"]} if runtime == "pi" and url.path.endswith("/messages") else {},
                    "chat query parameters")
            require(headers.get("x-initiator"), "user", "Copilot request initiator")
            require(headers.get("openai-intent"), "conversation-edits", "Copilot request intent")
            if runtime == "rust":
                require(headers.get("user-agent"), "GitHubCopilotChat/0.35.0", "Rust Copilot client identity")
            else:
                require(headers.get("user-agent", "").startswith("pi/1.6.1 "), True, "Pi client identity")
        elif url.path.endswith("/decisions"):
            require(json.loads(body["input"]), {"fixture": "copilot-catalog"}, "Decisions state")
            require([(item["name"], item["type"]) for item in body["questions"]],
                    [("approved", "predicate")], "Decisions question")
        else:
            require(body["state"], {"fixture": "copilot-catalog"}, "System One state")
            require(body["questions"]["approved"]["criteria"], {"true": "Contains a fixture", "false": "Missing"},
                    "System One question")
        results.append(("POST", reply.path, reply.id))
    return results


def canonical(step):
    normalized = dict(step)
    normalized["chats"] = [{**chat, "cost": round(chat["cost"], 12)} for chat in step["chats"]]
    return normalized


def compare_case(steps, replies, expectations, pair):
    for runtime, result in pair.items():
        wire_observations(runtime, result, replies)
        require(len(result["result"]), len(steps), "checkpoint count")
    for pi, rust, step, expectation in zip(pair["pi"]["result"], pair["rust"]["result"], steps,
                                           expectations, strict=True):
        listed, classifiers, modified, changed, error, cancelled = expectation
        left, right = canonical(pi), canonical(rust)
        for key, value in left.items():
            require(right[key], value, f"{step['name']} paired {key}")
        require(pi["name"], step["name"], "checkpoint order")
        full = set(pi["all"])
        require(len(full), 33 + (len(ADDED) if modified == NEW_MS else 0), "complete chat count")
        require(ADDED.intersection(full), ADDED if modified == NEW_MS else set(), "merged chat records")
        require(ENTITLEMENT_ONLY in full, False, "entitlement cannot create a model record")
        require(set(pi["listed"]), full if listed is None else listed, "account chat rows")
        require(set(pi["classifiers"]), classifiers, "account classifier rows")
        require(pi["picker"], sorted(pi["listed"]), "offline picker matches available chat rows")
        require(pi["selected"], [[id_, id_ in pi["listed"]] for id_ in step.get("select", [])], "model switches")
        require((pi["stored"] or {}).get("lastModified"), modified, "public cache timestamp")
        require([pi["changed"], pi["error"], pi["cancelled"]], [changed, error, cancelled], "cache transitions")
        for output, id_ in zip(pi["chats"], step.get("send", []), strict=True):
            require(output["id"], id_, "reply model")
            require(output["events"], EVENTS, "ordered stream events")
            require(output["text"], "ready", "delivered model text")
            require(output["tokens"], [2, 1], "reported usage")
            require(round(output["cost"], 12), .000004, "catalog cost")
        for output, id_ in zip(pi["classified"], step.get("classify", []), strict=True):
            api, response = ("openai-decisions", None) if id_ == SHARED else (
                "typesafe-system-one", "systemone-id")
            require(output, {"id": id_, "api": api, "responseId": response, "heads": [200], "probability": .8},
                    "classifier delivery")


class CopilotCliReplay(Replay):
    def __init__(self, args, launcher, guard, ca):
        super().__init__(args, launcher, guard)
        self.ca = ca

    def driver(self, runtime, root, action, offline):
        command, env = super().driver(runtime, root, action, offline)
        if runtime == "pi":
            env["NODE_EXTRA_CA_CERTS"] = str(self.ca)
            if action == "list":
                command[-1] = PROVIDER
        return command, env

    def listing(self, runtime, root):
        command, env = self.driver(runtime, root, "list", True)
        run = subprocess.run(command, cwd=root / "workspace", env=env, capture_output=True,
                             encoding="utf-8", timeout=25)
        (root / "list.out").write_text(run.stdout, encoding="utf-8")
        (root / "list.err").write_text(run.stderr, encoding="utf-8")
        require(run.returncode, 0, "list process exit")
        if runtime == "pi":
            return re.findall(r"^github-copilot\s+(\S+)", run.stdout, re.MULTILINE)
        require("OPI_RADIUS_REPLAY_EXIT=0" in run.stdout, True, "list product exit")
        rows = (json.loads(line) for line in run.stdout.splitlines() if line.startswith("{"))
        return [row["model"] for row in rows if row["provider"] == PROVIDER]


def seed_cli_profile(root, origin):
    for directory in ("opi", "pi", "sessions", "synthetic-keychain", "workspace"):
        (root / directory).mkdir()
    (root / "system.txt").write_text("Copilot catalog fixture", encoding="utf-8")
    # The saved default is a catalog model outside account B's picker list.
    write(root / "pi/settings.json", {"defaultProvider": PROVIDER, "defaultModel": SHARED,
                                     "defaultThinkingLevel": "off"})
    (root / "opi/config.toml").write_text(
        '[defaults]\nmodel = "github-copilot:fixture-shared"\ncredential_backend = "keychain"\n',
        encoding="utf-8",
    )
    cache = {PROVIDER: {"lastModified": NEW_MS, "checkedAt": NEW_MS, "etag": ETAG, "models": SHARD}}
    write(root / "pi/models-store.json", cache)
    write(root / "opi/remote-models.json", {"providers": cache})
    access = f"tid=catalog-b;proxy-ep={urlsplit(origin).netloc}/account-b;"
    common = {"access": access, "refresh": "synthetic-unused-catalog-grant"}
    write(root / "pi/auth.json", {PROVIDER: {**common, "type": "oauth", "expires": 4_102_444_800_000,
          "availableModelIds": [MESSAGES], "availableClassifierModelIds": [SHARED]}})
    key = sha256(PROVIDER.encode()).hexdigest()
    (root / "synthetic-keychain" / f"opi.presence-{key}").write_text("oauth_token", encoding="utf-8")
    write(root / "synthetic-keychain" / f"opi-{key}", {**common, "version": 1, "kind": "oauth",
          "expires_at": 4_102_444_800, "base_url": f"{origin}/account-b",
          "available_model_ids": [MESSAGES], "available_classifier_model_ids": [SHARED]})


def cli_observe(runtime, replay, directory, tls):
    directory.mkdir(parents=True)
    replies = [send(SHARED, "chat/completions", "b"), send(MESSAGES, "v1/messages", "b")]
    with server(directory, replies, tls) as (origin, requests, released):
        seed_cli_profile(directory, origin)
        listed = replay.listing(runtime, directory)
        require(listed, [MESSAGES], "actual offline CLI model list")
        with replay.rpc(runtime, directory, "first-online", True) as rpc:
            startup = rpc.state(runtime)
            require(startup, f"{PROVIDER}:{SHARED}", "saved explicit startup model")
            results = []
            for index, model in enumerate((SHARED, MESSAGES)):
                command = {"provider": PROVIDER, "modelId": model} if runtime == "pi" else {
                    "model": f"{PROVIDER}:{model}"}
                rpc.send("set_model", f"select-{index}", **command)
                accepted = rpc.response(f"select-{index}", False)["success"]
                require(accepted, index == 1, "RPC selector uses the account list")
                rpc.send("prompt", f"turn-{index}", message=PROMPT)
                end_kind = "agent_end" if runtime == "pi" else "AgentEnd"
                event = rpc.wait(lambda row: row.get("type") == end_kind, "Copilot Agent result")
                terminal = terminal_reply(event, runtime)
                roles = ["user", "assistant"]
                require(terminal["roles"], roles * (index + 1) if runtime == "rust" else roles,
                        "RPC history projection")
                require(terminal["text"], "ready", "RPC model text")
                require(terminal["stop"], "stop", "RPC model terminal")
                require(terminal["usage"], [2, 1, None if runtime == "rust" and model == MESSAGES else 3],
                        "RPC reported token counts")
                settled = "agent_settled" if runtime == "pi" else "run_summary"
                rpc.wait(lambda row: row.get("type") == settled, "settled turn")
                require(rpc.state(runtime), f"{PROVIDER}:{model}", "session model after prompt")
                results.append({"model": model, "accepted": accepted, "result": terminal})
        observation = {"origin": origin, "requests": requests, "released": released}
        wire_observations(runtime, observation, replies)
        require([chat_history(row["body"]) for row in requests],
                [[("user", PROMPT)], [("user", PROMPT), ("assistant", "ready"), ("user", PROMPT)]],
                "conversation sent before and after switching models")
        write(directory / "wire.json", requests)
        return {**observation, "listed": listed, "startup": startup, "exit": rpc.exit_code, "turns": results}


def cli_pair(args, product, directory, tls, ca):
    guard = directory / "loopback-fetch.mjs"
    guard.write_text('const fetchLocal = globalThis.fetch;\n'
                     'globalThis.fetch = (input, init) => {\n'
                     '  if (new URL(input?.url ?? input).hostname !== "127.0.0.1") {\n'
                     '    throw new Error("external fixture fetch blocked");\n'
                     '  }\n'
                     '  return fetchLocal(input, { ...init, redirect: "error" });\n'
                     '};\n', encoding="utf-8")
    replay = CopilotCliReplay(args, product / "dist/bundle/cli.js", guard, ca)
    pair = {runtime: cli_observe(runtime, replay, directory / "cli-rpc" / runtime, transport)
            for runtime, transport in (("pi", tls), ("rust", None))}
    def settled_turns(runtime):
        return [{**turn, "result": {**turn["result"], "usage": turn["result"]["usage"][:2],
                                    "roles": turn["result"]["roles"][-2:]}}
                for turn in pair[runtime]["turns"]]

    require(settled_turns("rust"), settled_turns("pi"), "paired RPC selections and histories")
    return pair


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--pi-archive", type=Path, required=True)
    parser.add_argument("--pi-install", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--rust-cli-driver", type=Path, dest="rust_driver")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--case", choices=CASES, action="append")
    args = parser.parse_args()
    try:
        snapshot = args.snapshot.resolve()
        modules = tuple(f"{entry}.js" for entry in AI_MODULES)
        baseline = verify_baseline(snapshot, SOURCES, tuple(("ai", entry) for entry in modules))
        product, count = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), snapshot)
        published_ai = snapshot.parent / "node_modules/@earendil-works/pi-ai/dist"
        product_ai = args.pi_install.resolve() / "node_modules/@earendil-works/pi-ai/dist"
        for entry in modules:
            require(file_hash(product_ai / entry), file_hash(published_ai / entry), f"frozen AI {entry}")
        executable = args.rust_executable.resolve(strict=True)
        digest = file_hash(executable)
        directory = args.output.resolve()
        directory.mkdir()
        ca, cert, key = (directory / f"{name}.pem" for name in ("ca", "cert", "key"))
        material = TLS_FIXTURES.read_text(encoding="utf-8")
        for path, const in ((ca, "CERT_CA"), (cert, "CERT_SERVER_RSA"), (key, "KEY_SERVER_RSA")):
            path.write_text(pem_fixture(material, const), encoding="ascii", newline="\n")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        outcomes = {}
        for name in dict.fromkeys(args.case or CASES):
            steps, replies, expectations = CASES[name]
            pi_dir, rust_dir = (directory / name / runtime for runtime in ("pi", "rust"))
            pair = {
                "pi": observe("pi", ["node", str(HERE / "tools/catalog/observe_copilot_product_catalog.mjs"),
                                     str(product), str(pi_dir)], pi_dir, steps, replies, tls, ca),
                "rust": observe("rust", [str(executable), DRIVER, "--exact", "--ignored", "--nocapture"],
                                rust_dir, steps, replies, None, ca),
            }
            compare_case(steps, replies, expectations, pair)
            outcomes[name] = pair
            print(f"{name} passed ({len(steps)} checkpoints, {len(replies)} HTTP requests per runtime)", flush=True)
        cli = None
        if args.rust_driver:
            args.rust_driver = args.rust_driver.resolve(strict=True)
            cli_digest = file_hash(args.rust_driver)
            cli = {"driverSha256": cli_digest, "runtimes": cli_pair(args, product, directory, tls, ca)}
            require(file_hash(args.rust_driver), cli_digest, "Rust CLI driver after replay")
            print("CLI and RPC passed (offline list, two selections and two turns per runtime)", flush=True)
        require(file_hash(executable), digest, "Rust artifact after replay")
        write(directory / "report.json", {"baseline": baseline, "host": platform.platform(),
              "verifiedProductFiles": count, "product": {"install": str(args.pi_install.resolve()),
              "npmSha512": PRODUCT_ARCHIVE, "lockSha256": PRODUCT_LOCK},
              "rustExecutable": str(executable), "rustSha256": digest, "cases": outcomes, "cli": cli})
    except (KeyError, ValueError, OSError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
