"""Run release-layout and relocated Pi and Rust CLIs against a loopback model peer."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import re
import subprocess
from urllib.parse import unquote
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from providers.replay_cloudflare_gateway import running
from hosts.replay_host_first_use import BEDROCK_EVENTS, anthropic_events, write
from lifecycle.replay_telemetry import require


ANTHROPIC = "claude-haiku-4-5-20251001"
BEDROCK = "anthropic.claude-haiku-4-5-20251001-v1:0"
LEGACY = "claude-haiku-4-5-20250514"
PROMPT = "Respond from the standalone CLI fixture."
SYSTEM = "Use the standalone CLI fixture response."
API_KEY = "fixture-cli-anthropic-api-key"
RAW_BEARER = "fixture-cli-anthropic-raw-bearer"
OAUTH = "sk-ant-oat01-fixture-cli-anthropic"
AWS_BEARER = "fixture-cli-bedrock-bearer"
AWS_ACCESS_KEY = "AKIAFIXTURESTANDALONE"
AWS_SECRET_KEY = "fixture-cli-aws-secret"
AUTH_ENV = {
    "key": {"ANTHROPIC_API_KEY": API_KEY},
    "raw": {"ANTHROPIC_AUTH_TOKEN": RAW_BEARER, "ANTHROPIC_API_KEY": API_KEY,
            "ANTHROPIC_OAUTH_TOKEN": OAUTH},
    "oauth": {"ANTHROPIC_OAUTH_TOKEN": OAUTH, "ANTHROPIC_API_KEY": API_KEY},
    "bedrock": {"AWS_BEARER_TOKEN_BEDROCK": AWS_BEARER},
    "sigv4": {"AWS_ACCESS_KEY_ID": AWS_ACCESS_KEY, "AWS_SECRET_ACCESS_KEY": AWS_SECRET_KEY},
}
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


@dataclass(frozen=True)
class Case:
    id: str
    command: str = "prompt"
    provider: str = "anthropic"
    auth: str = "key"
    layout: str = "release"
    mode: str = "json"
    reply: str = "ok"

    @property
    def model(self):
        if self.id == "unknown-model":
            return "fixture-unknown-model"
        if self.id == "legacy-raw-anthropic":
            return LEGACY
        return BEDROCK if self.provider == "amazon-bedrock" else ANTHROPIC


CASES = (
    Case("version", command="version", auth="none"),
    Case("bare-version", command="version", auth="none", layout="binary-only"),
    Case("help", command="help", auth="none"),
    Case("bare-help", command="help", auth="none", layout="binary-only"),
    Case("list-no-auth", command="list", auth="none"),
    Case("list-ambient", command="list", auth="mixed"),
    Case("list-raw-anthropic", command="list", auth="raw-only", layout="binary-only"),
    Case("list-sigv4", command="list", auth="sigv4"),
    Case("anthropic-key", mode="text"),
    Case("bare-anthropic-key", layout="binary-only"),
    Case("anthropic-raw-bearer", auth="raw", layout="binary-only"),
    Case("legacy-raw-anthropic", auth="raw-only"),
    Case("anthropic-oauth-env", auth="oauth"),
    Case("bare-anthropic-stored", auth="stored", layout="binary-only"),
    Case("bare-bedrock-bearer", provider="amazon-bedrock", auth="bedrock", layout="binary-only"),
    Case("bedrock-sigv4", provider="amazon-bedrock", auth="sigv4"),
    Case("missing-auth", auth="none"),
    Case("unknown-model"),
    Case("denied-text", mode="text", reply="denied"),
    Case("after-denied-text", mode="text"),
    Case("denied-json", reply="denied"),
    Case("stream-error", reply="stream-error"),
    Case("dotenv", auth="dotenv", mode="text"),
)
CASES_BY_ID = {case.id: case for case in CASES}


def safe_header(name, value):
    if name == "authorization":
        return (value in {f"Bearer {token}" for token in (RAW_BEARER, OAUTH, AWS_BEARER)}
                or re.fullmatch(r"AWS4-HMAC-SHA256\s+Credential=" + AWS_ACCESS_KEY + r"/[^\r\n]+", value) is not None)
    if name == "x-api-key":
        return value == API_KEY
    return name not in {"proxy-authorization", "cookie", "x-amz-security-token"}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_CONNECT(self):
        self.server.errors.append("unexpected CONNECT")
        self.send_error(403)

    def do_GET(self):
        self.server.errors.append("unexpected GET")
        self.send_error(403)

    def do_POST(self):
        server = self.server
        case = server.case
        headers = {key.lower(): value for key, value in self.headers.items()}
        if not all(safe_header(name, value) for name, value in headers.items()):
            server.errors.append("refused unexpected protected header value")
            self.send_error(403)
            return
        bedrock = case.provider == "amazon-bedrock"
        expect_path = f"/model/{BEDROCK}/converse-stream" if bedrock else "/v1/messages?beta=true"
        if case.command != "prompt" or unquote(self.path) != expect_path:
            server.errors.append("unexpected model request path")
            self.send_error(404)
            return
        raw = self.rfile.read(int(headers["content-length"]))
        body = json.loads(raw)
        status, mime, payload = 200, "text/event-stream", anthropic_events(case.model)
        if bedrock:
            mime, payload = "application/vnd.amazon.eventstream", BEDROCK_EVENTS
        if case.reply == "denied":
            status, mime = 401, "application/json"
            payload = b'{"type":"error","error":{"type":"authentication_error","message":"fixture CLI denied"}}'
        elif case.reply == "stream-error":
            payload = payload.split(b"event: content_block_stop", 1)[0] + (
                b'event: error\ndata: {"type":"error","error":{"type":"invalid_request_error",'
                b'"message":"fixture CLI stream rejected"}}\n\n'
            )
        server.wire.append({
            "method": "POST", "path": self.path, "headers": headers, "body": body, "bodyUtf8": raw.decode("utf-8"),
            "status": status, "responseType": mime, "responseHex": payload.hex(),
        })
        self.send_response(status)
        self.send_header("content-type", mime)
        self.send_header("content-length", str(len(payload)))
        self.send_header("x-request-id", "fixture-cli-request")
        self.send_header("x-amzn-requestid", "fixture-cli-bedrock-request")
        self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(payload)


def require_no_windows_anthropic_account():
    if os.name != "nt":
        return
    cmdkey = Path(os.environ["SystemRoot"]) / "System32/cmdkey.exe"
    result = subprocess.run([cmdkey, "/list"], check=True, capture_output=True, timeout=10)
    # windows-native-keyring-store puts the user first, with '.' as delimiter.
    require(re.search(rb"\banthropic\.opi(?:\.presence)?\s", result.stdout + b" ", re.I) is None,
            True, "fixture must not use a saved Windows Anthropic credential")


def workspace(root, origin, port, case, runtime):
    root.mkdir(parents=True)
    for name in ("profile", "cwd", "empty-path", "tmp", "sessions", "home"):
        (root / name).mkdir()
    wd = root / "cwd"
    (wd / "bunfig.toml").write_text('preload = ["./unexpected-preload.mjs"]\n', encoding="utf-8")
    (wd / "unexpected-preload.mjs").write_text('throw Error("unexpected fixture preload");\n', encoding="utf-8")
    dotenv = f"ANTHROPIC_API_KEY={API_KEY}\n" if case.auth == "dotenv" else ""
    (wd / ".env").write_text(dotenv, encoding="utf-8")
    profile = root / "profile"
    write(profile / "models.json", {"providers": {
        "anthropic": {"baseUrl": origin}, "amazon-bedrock": {"baseUrl": origin},
    }})
    write(profile / "settings.json", {"defaultThinkingLevel": "off",
                                     "retry": {"enabled": False}, "enableInstallTelemetry": False})
    if case.auth == "stored" and runtime == "pi":
        write(profile / "auth.json", {"anthropic": {"type": "oauth", "access": OAUTH,
                                                   "refresh": "fixture-unused-refresh", "expires": 4102444800000}})
    config = root / "config.toml"
    config.write_text(
        f'[thinking]\nenabled = false\n[providers.anthropic]\nbase_url = "{origin}"\n'
        f'[providers.amazon-bedrock]\nbase_url = "{origin}"\nregion = "us-east-1"\n',
        encoding="utf-8",
    )
    system = root / "system.txt"
    system.write_text(SYSTEM, encoding="utf-8")
    env = runtime_environment() | {
        "PATH": str(root / "empty-path"), "HOME": str(root / "home"), "USERPROFILE": str(root / "home"),
        "APPDATA": str(root / "home"), "LOCALAPPDATA": str(root / "home"), "XDG_CONFIG_HOME": str(root / "home"),
        "XDG_DATA_HOME": str(root / "home"), "XDG_CACHE_HOME": str(root / "home"),
        "TEMP": str(root / "tmp"), "TMP": str(root / "tmp"), "TMPDIR": str(root / "tmp"),
        "TERM": "dumb", "NO_COLOR": "1", "PI_TELEMETRY": "0", "PI_OFFLINE": "1",
        "PI_CODING_AGENT_DIR": str(profile),
        "OPI_SESSIONS_DIR": str(root / "sessions"),
        "HTTP_PROXY": f"http://127.0.0.1:{port}", "HTTPS_PROXY": f"http://127.0.0.1:{port}",
        "NO_PROXY": "127.0.0.1", "AWS_EC2_METADATA_DISABLED": "true", "AWS_REGION": "us-east-1",
        "AWS_BEDROCK_FORCE_HTTP1": "1", "AWS_MAX_ATTEMPTS": "1",
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={root / 'no-bus'}",
    }
    if case.auth == "mixed":
        env.update(AUTH_ENV["key"] | AUTH_ENV["bedrock"])
    elif case.auth == "raw-only":
        env["ANTHROPIC_AUTH_TOKEN"] = RAW_BEARER
    elif case.auth == "stored" and runtime == "rust":
        # Same managed token and model call, via Rust's non-refreshable env input.
        env.update(AUTH_ENV["oauth"])
    else:
        env.update(AUTH_ENV.get(case.auth, {}))
    return wd, config, system, env


def argv(executable, case, runtime, config, system):
    command = [str(executable)]
    if case.command in {"version", "help"}:
        command.append(f"--{case.command}")
    elif runtime == "pi":
        command.extend(["--offline", "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-session"])
        if case.command == "list":
            command.append("--list-models")
        else:
            command.extend(["--no-tools", "--provider", case.provider, "--model", case.model,
                            "--thinking", "off", "--system-prompt", SYSTEM])
            command.extend(["--mode", "json"] if case.mode == "json" else ["--print"])
            command.append(PROMPT)
    else:
        command.extend(["--offline", "--no-trust", "--no-tools", "--config", str(config)])
        if case.command == "list":
            command.append("--list-models")
        else:
            command.extend(["--model", f"{case.provider}:{case.model}", "--system", str(system)])
            command.append("--json" if case.mode == "json" else "--non-interactive")
            command.append(PROMPT)
    return command


def run_cases(bins, cases, root, runtime):
    with running(ThreadingHTTPServer(("127.0.0.1", 0), Handler)) as peer:
        wd, config, system, env = workspace(root, f"http://127.0.0.1:{peer.server_port}", peer.server_port, cases[0], runtime)
        for case in cases:
            peer.case = case
            peer.wire = []
            peer.errors = []
            command = argv(bins[case.layout], case, runtime, config, system)
            result = subprocess.run(command, env=env, cwd=wd, stdin=subprocess.DEVNULL, capture_output=True, timeout=35)
            require(peer.errors, [], f"{runtime}/{case.id}: unauthorized or unmatched network activity")
            yield {"case": case.id, "argv": command, "exit": result.returncode,
                   "stdout": result.stdout.decode("utf-8"), "stderr": result.stderr.decode("utf-8"), "wire": peer.wire}


def capture(args):
    root = args.output.resolve()
    root.mkdir(parents=True)
    runtime = "rust" if args.rust else "pi"
    selected = [CASES_BY_ID[name] for name in args.case] if args.case else CASES
    require(len(set(selected)), len(selected), "unique case selection")
    if args.rust:
        require_no_windows_anthropic_account()
        exe = args.rust.resolve()
        artifacts = [json.loads(line) for line in args.cargo_log.read_text(encoding="utf-8-sig").splitlines()
                     if line.startswith("{")]
        binaries = [row for row in artifacts if row.get("reason") == "compiler-artifact"
                    and row.get("target", {}).get("kind") == ["bin"] and row["target"]["name"] == "opi"]
        require(len(binaries), 1, "Cargo-reported opi release binary")
        cargo = binaries[0]
        require(cargo["profile"]["opt_level"], "3", "Rust release opt level")
        require(cargo["profile"]["test"], False, "Rust release bin")
        identity = {"binarySha256": file_hash(exe), "cargoLogSha256": file_hash(args.cargo_log), "artifact": cargo}
        bins = {"release": exe, "binary-only": exe}
    else:
        require((args.pi / "install").exists(), False, "build tree must be moved away before replay")
        identity = json.loads((args.pi / "programs.json").read_bytes())
        binary = identity["binary"]
        bins = {layout: args.pi.resolve() / layout / binary["name"] for layout in ("release", "binary-only")}
        for path in bins.values():
            require(file_hash(path), binary["sha256"], str(path))
        require(list(bins["binary-only"].parent.iterdir()), [bins["binary-only"]], "relocated executable alone")
    write(root / "program.json", {"platform": platform.platform(), "runtime": runtime, "identity": identity})
    for round_index in range(1, args.rounds + 1):
        out = root / f"r{round_index}"
        out.mkdir()
        reopen = CASES_BY_ID["after-denied-text"]
        shared_profile = CASES_BY_ID["denied-text"] in selected and reopen in selected
        for case in selected:
            if case == reopen and shared_profile:
                continue
            cases = (case, reopen) if case.id == "denied-text" and shared_profile else (case,)
            for trace in run_cases(bins, cases, out / case.id, runtime):
                write(out / f"{trace['case']}.json", trace)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    binaries = parser.add_mutually_exclusive_group(required=True)
    binaries.add_argument("--pi", type=Path)
    binaries.add_argument("--rust", type=Path)
    parser.add_argument("--cargo-log", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--case", action="append", choices=tuple(CASES_BY_ID))
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if bool(args.rust) != bool(args.cargo_log) or args.rounds < 1:
        parser.error("supply the Cargo build log with --rust and use at least one round")
    capture(args)
