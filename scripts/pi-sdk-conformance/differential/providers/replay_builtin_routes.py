"""Pair the published builtin factories and Rust registry without changing their model URLs."""

from __future__ import annotations

import argparse
import base64
from copy import deepcopy
import json
import platform
import re
import ssl
import struct
import subprocess
import sys
import threading
import zlib
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from catalog.replay_models_dispatch import frame, sse
from lifecycle.replay_telemetry import require, verify_baseline


FIXTURE = FIXTURE_DIR / "builtin-routes.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/providers/observe_builtin_routes.mjs"
RUST_TEST = "paired_builtin_routes::observe_builtin_routes"
TAG = "x-opi-builtin-case"
ANSWER = "fixture answer"
RESPONSES_TEXT = {"openai-responses", "azure-openai-responses"}
LOCAL_HEADERS = {
    "accept", "accept-encoding", "accept-language", "connection", "content-length",
    "anthropic-dangerous-direct-browser-access", "sec-fetch-mode", "user-agent",
    "x-goog-api-client", "x-amz-user-agent", "amz-sdk-invocation-id", "x-amz-date",
}


def synthetic_token():
    claims = json.dumps({"https://api.openai.com/auth": {"chatgpt_account_id": "fixture-account"}}).encode()
    return "eyJhbGciOiJub25lIn0." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".fixture"


def key_value(name):
    return "fixture-" + name.lower().replace("_", "-")


def scenarios(inventory, fixture):
    require(inventory["providers"], sorted(fixture["env"]), "43 published builtin ids")
    result = []
    hosts = set(fixture["extraHosts"])
    for profile in inventory["profiles"]:
        provider = profile["id"]
        names = fixture["env"][provider]
        settings = fixture["endpointEnv"].get(provider, {})
        token = synthetic_token() if provider == "openai-codex" else None
        for index, route in enumerate(profile["routes"], 1):
            host = urlsplit(route["baseUrl"]).hostname
            if host and "{" not in host:
                hosts.add(host)
            case = {
                **route, "provider": provider, "id": f"{provider}-{index}", "token": token,
                "env": settings | {name: key_value(name) for name in names},
                "source": names[0] if names else "OAuth",
                "status": 200, "attempts": 1,
            }
            result.append(case)
            if index == 1:
                result.append({
                    **case, "id": f"{provider}-missing", "token": None, "env": settings,
                    "source": None, "attempts": 0,
                })
            if len(names) == 2:
                result.append({
                    **case, "id": f"{provider}-fallback", "env": settings | {names[1]: key_value(names[1])},
                    "source": names[1],
                })
            if provider == "azure":
                result.append({
                    **case, "id": f"azure-config-{index}",
                    "env": case["env"] | {
                        "AZURE_OPENAI_BASE_URL": " https://override-opi.cognitiveservices.azure.com/openai/ ",
                        "AZURE_OPENAI_API_VERSION": "2024-10-21",
                        "AZURE_OPENAI_DEPLOYMENT_NAME_MAP": f"{case['model']}=fixture-deployment",
                    },
                })
                if index == 1:
                    result.append({
                        **case, "id": "azure-missing-endpoint",
                        "env": {names[0]: key_value(names[0])}, "attempts": 0,
                    })
            if provider == "anthropic":
                result.append({
                    **case, "id": "anthropic-headers",
                    "env": case["env"] | {
                        "ANTHROPIC_AUTH_TOKEN": "fixture-anthropic-bearer",
                        "ANTHROPIC_OAUTH_TOKEN": "sk-ant-oat01-fixture-unused",
                    },
                    "source": "ANTHROPIC_AUTH_TOKEN",
                })
            if provider == "amazon-bedrock" and index == 1:
                result.append({
                    **case, "id": "bedrock-region",
                    "env": case["env"] | {"AWS_REGION": "us-west-2"},
                })
            if provider == "amazon-bedrock" and index == 2:
                result.append({
                    **case, "id": "bedrock-signed", "source": "AWS access keys",
                    "env": {"AWS_ACCESS_KEY_ID": "AKIDOPIROUTE", "AWS_SECRET_ACCESS_KEY": "fixture-signing-key",
                            "AWS_SESSION_TOKEN": "fixture-aws-session"},
                })
            if provider.startswith("cloudflare-") and index == 1:
                result.append({
                    **case, "id": f"{provider}-incomplete",
                    "env": {names[0]: key_value(names[0])},
                    "source": None, "attempts": 0,
                })
            if provider == "cloudflare-ai-gateway" and index == 1:
                result.append({
                    **case, "id": "cloudflare-gateway-missing-id",
                    "env": {key: value for key, value in case["env"].items() if key != "CLOUDFLARE_GATEWAY_ID"},
                    "source": None, "attempts": 0,
                })
            if provider == "openrouter" and route["operation"] == "chat":
                result.append({**case, "id": f"{case['id']}-provider-base", "rust_omit_base": True})
            if provider == "radius":
                result.append({
                    **case, "id": "radius-default-options",
                    "env": case["env"] | {"PI_CACHE_RETENTION": "long"}, "omit_max_tokens": True,
                })
                result.append({
                    **result[-1], "id": "radius-cache-opt-out", "cache_retention": "none",
                })
                result.append({
                    **case, "id": "radius-classifier", "operation": "classifier", "api": "pi-decision",
                    "model": "fixture-radius-decision", "refresh": True,
                })
            if provider == "groq":
                result.append({**case, "id": "groq-rejected", "status": 401})
    return result, sorted(hosts)


def bedrock_frame(name, data):
    def header(key, value):
        key, value = key.encode(), value.encode()
        return bytes([len(key)]) + key + b"\x07" + struct.pack(">H", len(value)) + value

    headers = b"".join(header(key, value) for key, value in (
        (":message-type", "event"), (":event-type", name), (":content-type", "application/json"),
    ))
    body = headers + json.dumps(data).encode()
    prelude = struct.pack(">II", 16 + len(body), len(headers))
    payload = prelude + struct.pack(">I", zlib.crc32(prelude)) + body
    return payload + struct.pack(">I", zlib.crc32(payload))


def chat_reply(api, model):
    if api == "bedrock-converse-stream":
        return "application/vnd.amazon.eventstream", b"".join(bedrock_frame(event, data) for event, data in (
            ("messageStart", {"role": "assistant"}),
            ("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": ANSWER}}),
            ("contentBlockStop", {"contentBlockIndex": 0}),
            ("messageStop", {"stopReason": "end_turn"}),
            ("metadata", {"usage": {"inputTokens": 12, "outputTokens": 3, "totalTokens": 15},
                          "metrics": {"latencyMs": 1}}),
        ))
    if api == "anthropic-messages":
        events = [
            {"type": "message_start", "message": {
                "id": "fixture-answer", "model": model, "role": "assistant", "type": "message",
                "content": [], "usage": {"input_tokens": 12, "output_tokens": 0},
            }},
            {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
            {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": ANSWER}},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}},
            {"type": "message_stop"},
        ]
        stream = "".join(frame(event, event["type"]) for event in events)
    elif api in {"google-vertex", "google-generative-ai"}:
        stream = frame({
            "candidates": [{"content": {"role": "model", "parts": [{"text": ANSWER}]},
                            "index": 0, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 3, "totalTokenCount": 15},
        })
    elif api == "pi-messages":
        stream = "".join(map(frame, [
            {"type": "start"}, {"type": "text_start", "contentIndex": 0},
            {"type": "text_delta", "contentIndex": 0, "delta": ANSWER},
            {"type": "text_end", "contentIndex": 0, "content": ANSWER},
            {"type": "done", "reason": "stop", "usage": {
                "input": 12, "output": 3, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 15,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
            }},
        ]))
    else:
        stream = sse(model, api.endswith("responses"))
    return "text/event-stream", stream.encode()


def reply(case):
    if case["status"] != 200:
        payload = {"error": {"message": "synthetic provider rejected the probe", "type": "fixture"}}
    elif case["operation"] == "image":
        payload = {"id": "fixture-image", "choices": [{"message": {"images": [
            {"image_url": "data:image/png;base64,QUJD"},
        ]}}], "usage": {"prompt_tokens": 12, "completion_tokens": 3}}
    elif case["api"] == "openai-decisions":
        payload = {"id": "fixture-decision", "answers": [
            {"type": "predicate", "name": "ready", "probability": 0.75},
        ], "usage": {"input_tokens": 12, "output_tokens": 3}}
    elif case["api"] == "pi-decision":
        payload = {"responseId": "fixture-decision", "answers": {
            "ready": {"type": "bool", "probability": 0.75},
        }, "usage": {"input": 12, "output": 3, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 15}}
    elif case["operation"] == "classifier":
        payload = {"id": "fixture-classifier", "answers": {"ready": {"type": "noul", "noul": 0.75}},
                   "usage": {"input_tokens": 12, "output_tokens": 3}}
        if case["api"] == "cloudflare-workers-ai-system-one":
            payload = {"success": True, "result": payload}
    else:
        return chat_reply(case["api"], case["model"])
    return "application/json", json.dumps(payload).encode()


class QuietHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass


class ProxyHandler(QuietHandler):
    def do_CONNECT(self):
        if self.path not in self.server.authorities:
            self.server.rejections.append(self.path)
            self.send_error(403)
            return
        self.send_response_only(200)
        self.end_headers()
        self.close_connection = True
        with self.server.tls.wrap_socket(self.connection, server_side=True) as secured:
            # Take the destination from CONNECT and retain the HTTP Host separately.
            WireHandler(secured, self.path, self.server)


class WireHandler(QuietHandler):
    def respond(self, status, content_type, response):
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(response)))
        self.send_header("x-amzn-requestid", "fixture-response")
        self.end_headers()
        self.wfile.write(response)

    def do_GET(self):
        if self.client_address != "radius.pi.dev:443" or self.path != "/v1/config":
            self.server.rejections.append(self.client_address + self.path)
            self.send_error(403)
            return
        self.server.discovery.append({
            "authority": self.client_address, "path": self.path, "method": self.command,
            "headers": {key.lower(): value for key, value in self.headers.items()},
        })
        self.respond(200, "application/json", json.dumps({
            "baseUrl": "https://radius.pi.dev/v1", "models": [], "classifiers": [{
                "id": "fixture-radius-decision", "name": "Controlled Radius classifier",
                "input": ["text"], "contextWindow": 4096,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }],
        }).encode())

    def do_POST(self):
        case_id = self.headers.get(TAG)
        content = self.rfile.read(int(self.headers["Content-Length"]))
        if self.headers.get("Content-Encoding") == "zstd":
            content = subprocess.run(
                ["node", "-e", "process.stdout.write(require('node:zlib').zstdDecompressSync(require('node:fs').readFileSync(0)))"],
                input=content, env=runtime_environment(), check=True, capture_output=True, timeout=10,
            ).stdout
        self.server.wire.append({
            "id": case_id, "authority": self.client_address, "method": self.command, "path": self.path,
            "headers": {key.lower(): value for key, value in self.headers.items()},
            "body": json.loads(content),
        })
        case = self.server.cases.get(case_id)
        if case is None:
            self.send_error(400)
            return
        content_type, response = reply(case)
        self.respond(case["status"], content_type, response)


class Peer(ThreadingHTTPServer):
    def __init__(self, cases, hosts, tls):
        self.cases = {case["id"]: case for case in cases}
        self.authorities = {host + ":443" for host in hosts}
        self.tls = tls
        self.wire = []
        self.discovery = []
        self.rejections = []
        super().__init__(("127.0.0.1", 0), ProxyHandler)


def create_certificate(output, hosts):
    cert, ca_key = output / "fixture-ca.pem", output / "fixture-ca-key.pem"
    leaf, leaf_key, csr = (output / name for name in ("fixture-cert.pem", "fixture-key.pem", "fixture.csr"))
    config = output / "openssl.cnf"
    config.write_text(
        "[req]\ndistinguished_name=dn\n[dn]\n"
        "[leaf]\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n"
        "subjectAltName=" + ",".join("DNS:" + host for host in hosts) + "\n", encoding="utf-8",
    )
    def openssl(*args):
        subprocess.run(["openssl", *args], check=True, capture_output=True, timeout=20)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256", "-days", "2",
            "-subj", "/CN=OPI Builtin Routes Fixture CA", "-config", str(config),
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-out", str(cert), "-keyout", str(ca_key))
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=OPI Builtin Routes Fixture",
            "-config", str(config), "-out", str(csr), "-keyout", str(leaf_key))
    openssl("x509", "-req", "-in", str(csr), "-CA", str(cert), "-CAkey", str(ca_key),
            "-set_serial", "1", "-extfile", str(config), "-extensions", "leaf", "-days", "2", "-out", str(leaf))
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(leaf, leaf_key)
    return cert, tls


def run(command, env, output, name, rows=False):
    completed = subprocess.run(command, cwd=REPO_ROOT, env=env, capture_output=True, timeout=230)
    (output / f"{name}.stdout").write_bytes(completed.stdout)
    (output / f"{name}.stderr").write_bytes(completed.stderr)
    stdout = completed.stdout.decode("utf-8")
    require(completed.returncode, 0, f"{name} subprocess, see {output}")
    if name == "rust" and "1 passed" not in stdout:
        raise ValueError("the Rust integration test did not run")
    observations = {}
    for marker, field in [("BUILTIN_INVENTORY ", "inventory"), ("BUILTIN_ROWS ", "rows")]:
        records = [line.split(marker, 1)[1] for line in stdout.splitlines() if marker in line]
        if field == "inventory" or rows:
            require(len(records), 1, f"{name} {field} record")
            observations[field] = json.loads(records[0])
    return {"command": command, "exitCode": completed.returncode, **observations}


def comparable_body(case, wire, runtime):
    body = deepcopy(wire["body"])
    if case["api"] in RESPONSES_TEXT:
        block, = body["input"]
        require(block["role"], "user", "Responses role")
        text = "builtin route probe"
        expected = [{"type": "input_text", "text": text}] if runtime == "pi" else text
        require(block["content"], expected, "single text wire encoding")
        block["content"] = text
    return body


def projection(case, wire, runtime):
    headers = {key: value for key, value in wire["headers"].items()
               if key not in LOCAL_HEADERS and not key.startswith("x-stainless-")}
    require(headers["host"], wire["authority"].removesuffix(":443"), "HTTP Host against CONNECT authority")
    if case["api"] == "openai-codex-responses":
        require(headers.pop("originator", None), "pi" if runtime == "pi" else "opi", "Codex client identity")
        require(headers.pop("content-encoding", None), "zstd" if runtime == "pi" else None,
                "Codex body encoding")
    if case["id"] == "bedrock-signed":
        match = re.fullmatch(
            r"AWS4-HMAC-SHA256 Credential=AKIDOPIROUTE/\d{8}/eu-central-1/bedrock/aws4_request,\s*"
            r"SignedHeaders=([a-z0-9;-]+),\s*Signature=[0-9a-f]{64}", headers["authorization"],
        )
        if match is None or not {"host", "x-amz-date", "x-amz-security-token"} <= set(match[1].split(";")):
            raise ValueError("invalid Bedrock signing scope or signed session headers")
        require(headers["x-amz-security-token"], "fixture-aws-session", "signed AWS session token")
        headers["authorization"] = "AWS4-HMAC-SHA256 AKIDOPIROUTE/eu-central-1/bedrock"
    return {
        "authority": wire["authority"], "method": wire["method"], "path": wire["path"],
        "headers": headers, "body": comparable_body(case, wire, runtime),
    }


def check_credential(case, wire):
    if case["id"] == "bedrock-signed":
        return  # Validated with its signature scope and session token in projection().
    api, provider, source = case["api"], case["provider"], case["source"]
    key = case["token"] or case["env"][source]
    header, value = "authorization", "Bearer " + key
    if provider == "cloudflare-ai-gateway":
        header = "cf-aig-authorization"
    elif api == "azure-openai-responses":
        header, value = "api-key", key
    elif api in {"google-vertex", "google-generative-ai"}:
        header, value = "x-goog-api-key", key
    elif api == "anthropic-messages" and provider != "github-copilot" and source != "ANTHROPIC_AUTH_TOKEN":
        header, value = "x-api-key", key
    protected = {"authorization", "api-key", "x-api-key", "x-goog-api-key", "cf-aig-authorization"}
    require({k: v for k, v in wire["headers"].items() if k in protected}, {header: value},
            "exact credential placement")


def check_inventory(pi, rust):
    require(rust["providers"], pi["providers"], "registry provider ids")
    rust_profiles = {row["id"]: row for row in rust["profiles"]}
    require(sorted(rust_profiles), pi["providers"], "builtin profile ids")

    def groups(rows):
        return {(row["operation"], row["api"], row["baseUrl"]): row["count"] for row in rows}

    for profile in pi["profiles"]:
        other = rust_profiles[profile["id"]]
        for field in ("name", "baseUrl", "oauth"):
            require(other[field], profile[field], f"{profile['id']} {field}")
        require(groups(other["routes"]), groups(profile["routes"]), f"{profile['id']} operation/base cohorts")
    require(rust["skippedChat"], [["typesafe", "classifier-only provider"]], "classifier-only registration")
    require(sorted(rust["registeredChat"]), sorted(set(pi["providers"]) - {"typesafe"}), "chat factories")


def compare(cases, pi, rust):
    violations = []
    try:
        check_inventory(pi["inventory"], rust["inventory"])
    except ValueError as error:
        violations.append(str(error))
    for name, runtime in (("pi", pi), ("rust", rust)):
        require([row["id"] for row in runtime["rows"]], [case["id"] for case in cases], f"{name} rows")
        require(runtime["rejections"], [], f"{name} requested unexpected authorities")
        require(
            [(hit["method"], hit["authority"], hit["path"], hit["headers"].get("authorization"))
             for hit in runtime["discovery"]],
            [("GET", "radius.pi.dev:443", "/v1/config", "Bearer fixture-radius-api-key")],
            f"{name} live Radius classifier discovery",
        )
    traces = {
        name: ({row["id"]: row for row in runtime["rows"]}, Counter(hit["id"] for hit in runtime["wire"]),
               {hit["id"]: hit for hit in runtime["wire"]})
        for name, runtime in (("pi", pi), ("rust", rust))
    }
    for case in cases:
        case_id = case["id"]
        pairs = []
        for name, (rows, counts, requests) in traces.items():
            row = rows[case_id]
            try:
                expected_ok = case["attempts"] > 0 and case["status"] == 200
                require(row["auth"]["configured"], case["source"] is not None, "auth configuration")
                source = row["auth"].get("source")
                if case_id == "bedrock-signed" and name == "rust":
                    require(source, "AWS access keys: Environment", "typed AWS credential source")
                    source = "AWS access keys"
                require(source, case["source"], "credential source")
                require(row["api"], case["api"], "published wire")
                require(row["baseUrl"], case["baseUrl"], "published base URL")
                require(counts[case_id], case["attempts"], "request count")
                require(row["result"]["ok"], expected_ok, f"terminal result {row['result']}")
                require(row["result"]["provider"], case["provider"], "result provider")
                require(row["result"]["model"], case["model"], "result model")
                gemini_success = case["status"] == 200 and case["api"] in {"google-generative-ai", "google-vertex"}
                phases = []
                if case["attempts"]:
                    phases = ["payload"] if gemini_success else ["payload", "response"]
                require([event[0] for event in row["trace"]], phases, "callback order")
                if case["attempts"]:
                    if not gemini_success:
                        require(row["trace"][1][1], case["status"], "response callback status")
                    check_credential(case, requests[case_id])
                    pairs.append(projection(case, requests[case_id], name))
                if expected_ok:
                    if case["operation"] == "chat":
                        require(row["result"]["text"], ANSWER, "chat text")
                    else:
                        require(row["result"]["size"], 1, "output count")
            except ValueError as error:
                violations.append(f"{name} {case_id}: {error}")
        if len(pairs) == 2 and pairs[0] != pairs[1]:
            for key in pairs[0]:
                if pairs[0][key] != pairs[1][key]:
                    violations.append(f"pair {case_id} {key}: Pi={pairs[0][key]!r} Rust={pairs[1][key]!r}")
    for name, (_, counts, _) in traces.items():
        unknown = set(counts) - {case["id"] for case in cases}
        if unknown:
            violations.append(f"{name} untagged calls: {unknown}")
    return violations


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    fixture = json.loads(FIXTURE.read_bytes())
    units = (
        "index", "models", "models.generated", "auth/helpers", "auth/resolve",
        "providers/all", "providers/radius-config", "providers/cloudflare-auth", "providers/cloudflare-stream",
        "api/anthropic-messages", "api/azure-openai-config", "api/azure-openai-responses",
        "api/bedrock-converse-stream", "api/cloudflare-workers-ai-system-one",
        "api/google-generative-ai", "api/google-vertex",
        "api/mistral-conversations", "api/openai-completions", "api/openai-codex-responses",
        "api/openai-decisions", "api/openai-responses", "api/openrouter-images",
        "api/pi-decision", "api/pi-messages", "api/typesafe-system-one",
        *(f"providers/{provider}{suffix}" for provider in fixture["env"] for suffix in ("", ".models")),
    )
    try:
        snapshot = args.snapshot.resolve(strict=True)
        executable = args.rust_executable.resolve(strict=True)
        baseline = verify_baseline(snapshot, [f"packages/ai/src/{unit}.ts" for unit in units],
                                   [("ai", f"{unit}.js") for unit in units])
    except (FileNotFoundError, ValueError, AssertionError) as error:
        parser.error(str(error))
    if args.output.exists():
        parser.error("--output must name a new directory")
    output = args.output.resolve()
    output.mkdir(parents=True)
    env = runtime_environment()
    install = snapshot.parent / "node_modules/@earendil-works/pi-ai"
    node = ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(install)]
    inventory = run(node, env, output, "factories")["inventory"]
    cases, hosts = scenarios(inventory, fixture)
    manifest = output / "cases.json"
    manifest.write_text(json.dumps({"cases": cases, "hosts": hosts}, indent=2) + "\n", encoding="utf-8")
    rust_cases = output / "rust-cases.json"
    rust_cases.write_text(json.dumps(cases), encoding="utf-8")
    cert, tls = create_certificate(output, hosts)
    runs = {}
    with Peer(cases, hosts, tls) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        proxy = f"http://127.0.0.1:{server.server_port}"
        try:
            for name, command, config in (
                ("pi", node + [str(manifest)], {
                    "NODE_USE_ENV_PROXY": "1", "HTTPS_PROXY": proxy, "HTTP_PROXY": proxy,
                    "NODE_EXTRA_CA_CERTS": str(cert), "AWS_EC2_METADATA_DISABLED": "true",
                    "AWS_CONFIG_FILE": str(output / "no-aws-config"),
                    "AWS_SHARED_CREDENTIALS_FILE": str(output / "no-aws-credentials"),
                }),
                ("rust", [str(executable), "--ignored", "--exact", RUST_TEST, "--nocapture", "--test-threads=1"], {
                    "OPI_BUILTIN_PROXY": proxy, "OPI_BUILTIN_CA": str(cert), "OPI_BUILTIN_CASES": str(rust_cases),
                }),
            ):
                server.wire.clear()
                server.discovery.clear()
                server.rejections.clear()
                runs[name] = {
                    **run(command, env | config, output, name, rows=True),
                    "wire": list(server.wire), "discovery": list(server.discovery),
                    "rejections": list(server.rejections),
                }
        finally:
            server.shutdown()
            worker.join()
    for name, runtime in runs.items():
        (output / f"{name}-wire.json").write_text(json.dumps(runtime["wire"], indent=2) + "\n", encoding="utf-8")
    violations = compare(cases, runs["pi"], runs["rust"])
    report = {
        "platform": platform.system(), "pi": baseline,
        "rust": {"executable": str(executable), "sha256": file_hash(executable),
                 "lock_sha256": file_hash(REPO_ROOT / "Cargo.lock")},
        "fixture_sha256": file_hash(FIXTURE), "observer_sha256": file_hash(OBSERVER),
        "comparator_sha256": file_hash(Path(__file__)), "runs": runs, "violations": violations,
    }
    (output / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for violation in violations:
        print(violation, file=sys.stderr)
    print(f"{platform.system()}: {len(cases)} cases, {len(runs['pi']['wire'])} Pi and "
          f"{len(runs['rust']['wire'])} Rust requests, {len(violations)} differences requiring action")
    return int(bool(violations))


if __name__ == "__main__":
    sys.exit(main())
