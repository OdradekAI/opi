"""Exercise the frozen Pi npm CLI and the native opi-ai binary with isolated cwd/stdin."""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import socket
import stat
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit
from urllib.request import ProxyHandler, build_opener

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline


PROVIDERS = (
    ("anthropic", "Anthropic"), ("github-copilot", "GitHub Copilot"),
    ("kimi-coding", "Kimi For Coding"), ("meta", "Meta"), ("openai", "OpenAI"),
    ("openai-codex", "OpenAI Codex"), ("openrouter", "OpenRouter"), ("radius", "Radius"),
    ("xai", "xAI"),
)
LIST = "".join(f"{id:20} {name}\n" for id, name in PROVIDERS)
MENU = "".join(f"  {i}. {name}\n" for i, (_, name) in enumerate(PROVIDERS, 1))
MENU += "Enter number (1-9): "
USAGE = " <command> [provider]\n\nCommands:\n  login [provider]  Login to an OAuth provider\n"
USAGE += "  list              List available providers\n\nProviders:\n"
USAGE += "".join(f"  {line}\n" for line in LIST.splitlines())
METHODS = {
    "anthropic": ("Select Anthropic login method:", "Browser login (default)", "Copy code login (headless)"),
    "openai-codex": ("Select OpenAI Codex login method:", "Browser login (default)", "Device code login (headless)"),
    "radius": ("Sign in to Radius:", "Sign in with browser (recommended)",
               "Sign in with device code (when signing in from another device)"),
}
COPILOT_PROMPT = "GitHub Enterprise URL/domain (blank for github.com) (company.ghe.com): "
DEVICE = "\nOpen this URL in your browser:\nhttp://127.0.0.1/approve?user_code=CLI-1234\nEnter code: CLI-1234\n"
SAVED = "\nCredentials saved to auth.json\n"
OTHER = {"retained": {"type": "api_key", "key": "synthetic-retained", "custom": [1, 2]}}
INVALID = b"{malformed\n"
CANARY = "synthetic-cli-denial"
CLIENT_ID = "17e5f671-d194-4dfb-9706-5516cb48c098"
TOKEN_FORM = f"client_id={CLIENT_ID}&device_code=synthetic-private-code&grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"
TIMEOUT = 45
URL_LINE = re.compile(r"(?<=Open this URL in your browser:\n)https?://[^\r\n]+")
CALLBACK_PATH = re.compile(r"^/oauth/callback/[0-9a-f-]{36}$")


def method_menu(provider):
    title, first, second = METHODS[provider]
    return f"\n{title}\n  1. {first}\n  2. {second}\nEnter number (1-2): "


@dataclass(frozen=True)
class Case:
    name: str
    args: tuple[str, ...]
    stdout: str | None
    code: int = 0
    stderr: str = ""
    input: bytes = b""
    action: str = ""
    seed: bytes | None = None


OLD_FILE = json.dumps(OTHER, indent=1).encode()
MISSING_CHOICE = "Error: Unknown provider: \n"
CASES = (
    *(Case(name, args, "Usage: <executable>" + USAGE) for name, args in (
        ("no-args", ()), ("empty-command", ("",)), ("help", ("help",)),
        ("long-help", ("--help",)), ("short-help", ("-h", "ignored")),
    )),
    Case("list", ("list",), LIST),
    Case("list-extra-operand", ("list", "ignored"), LIST, seed=OLD_FILE),
    Case("unknown-command", ("models",), "", 1, "Error: Unknown command: models\n"),
    Case("unknown-option", ("--version",), "", 1, "Error: Unknown command: --version\n"),
    Case("unknown-provider", ("login", "azure"), "", 1, "Error: Unknown provider: azure\n"),
    Case("case-sensitive-provider", ("login", "Anthropic"), "", 1, "Error: Unknown provider: Anthropic\n"),
    Case("provider-help-is-an-operand", ("login", "--help"), "", 1, "Error: Unknown provider: --help\n"),
    Case("provider-eof", ("login",), MENU),
    Case("provider-empty-operand", ("login", ""), MENU),
    Case("provider-eof-unterminated", ("login",), MENU, input=b"20"),
    Case("provider-blank", ("login",), MENU, 1, MISSING_CHOICE, input=b"\n"),
    Case("provider-out-of-range", ("login",), MENU, 1, MISSING_CHOICE, input=b"20\r"),
    Case("provider-invalid-number", ("login",), MENU, 1, MISSING_CHOICE, input=b"NaN\n"),
    *(Case(f"{id}-invalid-method", ("login", id), method_menu(id),
           1, "Error: Invalid selection\n", input=b"0\n") for id in METHODS),
    Case("anthropic-method-eof", ("login", "anthropic"), method_menu("anthropic")),
    Case("radius-method-eof", ("login", "radius"), method_menu("radius")),
    Case("copilot-invalid-domain", ("login", "github-copilot"), COPILOT_PROMPT,
         1, "Error: Invalid GitHub Enterprise URL/domain\n", input=b"http://[bad\n"),
    Case("copilot-domain-eof", ("login", "github-copilot"), COPILOT_PROMPT),
    Case("anthropic-copy-empty", ("login", "anthropic"), None, 1,
         "Error: Missing authorization code\n", action="anthropic"),
    Case("chatgpt-paste-empty", ("login", "openai"), None, 1,
         "Error: Paste the full callback URL from the browser\n", action="openai"),
    Case("openrouter-paste-empty", ("login", "openrouter"), None, 1,
         "Error: Missing authorization code\n", action="openrouter"),
    Case("openrouter-callback-denied-with-stdin-open", ("login", "openrouter"), None, 1,
         f"Error: OpenRouter authorization failed: {CANARY}\n", action="callback", seed=OLD_FILE),
    Case("kimi-direct", ("login", "kimi-coding", "ignored"), DEVICE + SAVED, action="device"),
    Case("kimi-menu-merge", ("login",), MENU + DEVICE + SAVED, input=b" +03junk\r\n",
         action="device", seed=OLD_FILE),
    Case("kimi-fallback-host", ("login", "kimi-coding"), DEVICE + SAVED, action="device-fallback"),
    Case("kimi-denied", ("login", "kimi-coding"), DEVICE, 1,
         "Error: Kimi Code login was denied.\n", action="device-denied", seed=OLD_FILE),
    Case("kimi-malformed-file", ("login", "kimi-coding"), DEVICE + SAVED, action="device", seed=INVALID),
)


class DevicePeer(ThreadingHTTPServer):
    def __init__(self, denied):
        self.requests = []
        self.denied = denied
        super().__init__(("127.0.0.1", 0), DeviceHandler)

    @property
    def host(self):
        return f"http://127.0.0.1:{self.server_port}"

    def __enter__(self):
        self.thread = threading.Thread(target=self.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self.thread.start()
        return self

    def __exit__(self, *args):
        self.shutdown()
        self.thread.join()
        self.server_close()


class DeviceHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        self.server.requests.append({
            "path": self.path, "method": self.command, "contentType": self.headers["Content-Type"].split(";")[0],
            "accept": self.headers["Accept"], "form": body,
        })
        if self.path == "/api/oauth/device_authorization":
            response = {"device_code": "synthetic-private-code", "user_code": "CLI-1234",
                        "verification_uri": "http://127.0.0.1/approve",
                        "verification_uri_complete": "http://127.0.0.1/approve?user_code=CLI-1234",
                        "interval": 1, "expires_in": 15}
            status = 200
        elif self.path == "/api/oauth/token":
            response = {"access_token": "synthetic-access", "refresh_token": "synthetic-refresh", "expires_in": 3600}
            status = 200
            if self.server.denied:
                response, status = {"error": "access_denied", "detail": "synthetic-private-detail"}, 400
        else:
            response, status = {"error": "unexpected fixture request"}, 404
        payload = json.dumps(response).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, _format, *args):
        pass


def callback_url(stdout):
    auth = URL_LINE.search(stdout)
    if not auth:
        raise ValueError("browser command did not present an authorization URL")
    query = dict(parse_qsl(urlsplit(auth.group()).query))
    callback = urlsplit(query["callback_url"])
    if (callback.scheme != "http" or callback.hostname != "127.0.0.1"
            or not callback.port or not CALLBACK_PATH.fullmatch(callback.path)
            or callback.username or callback.password or callback.query or callback.fragment):
        raise ValueError("unexpected OpenRouter callback")
    return callback.geturl()


def deny_callback(uri):
    opener = build_opener(ProxyHandler({}))
    try:
        with opener.open(uri + "?error=access_denied&error_description=" + CANARY, timeout=5) as response:
            return response.status, CANARY.encode() in response.read()
    except HTTPError as error:
        with error:
            return error.code, CANARY.encode() in error.read()


def listener_closed(uri):
    port = urlsplit(uri).port
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=5):
            return False
    except ConnectionRefusedError:
        return True


def interactive(command, cwd, env, action):
    # Read ordinary subprocess pipe bytes while stdin remains open. In the
    # callback case, wait for process exit before closing the parent stdin end.
    with subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        changed = threading.Condition()
        stdout = bytearray()
        done = False

        def collect():
            nonlocal done
            while chunk := proc.stdout.read1(4096):
                with changed:
                    stdout.extend(chunk)
                    changed.notify_all()
            with changed:
                done = True
                changed.notify_all()

        reader = threading.Thread(target=collect, daemon=True)
        reader.start()

        def wait_for(mark):
            with changed:
                changed.wait_for(lambda: mark in stdout or done, timeout=TIMEOUT)
                if mark not in stdout:
                    raise ValueError(f"{action}: prompt missing; stdout was {bytes(stdout)!r}")
                return stdout.decode()

        def answer(line):
            proc.stdin.write(line)
            proc.stdin.flush()

        callback = None
        try:
            if action == "anthropic":
                wait_for(b"Enter number (1-2): ")
                answer(b"2\n")
                wait_for(b" (code#state): ")
            elif action == "openai":
                wait_for(b"paste the final redirect URL here: (http://127.0.0.1:1455/auth/callback): ")
            else:
                observed = wait_for(b"): ")
                if action == "callback":
                    uri = callback_url(observed)
                    status, echo = deny_callback(uri)
            if action != "callback":
                answer(b"\n")
            code = proc.wait(timeout=TIMEOUT)
            if action == "callback":
                callback = {"httpStatus": status, "remoteDetailInBody": echo,
                            "stdinHeldOpen": not proc.stdin.closed, "listenerClosed": listener_closed(uri)}
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            reader.join(timeout=5)
        return code, bytes(stdout), proc.stderr.read(), callback


def normalize_stdout(stdout):
    for name in ("npx @earendil-works/pi-ai", "opi-ai"):
        prefix = f"Usage: {name} "
        if stdout.startswith(prefix):
            return "Usage: <executable> " + stdout.removeprefix(prefix)
    match = URL_LINE.search(stdout)
    if not match:
        return stdout
    url = urlsplit(match.group())
    query = parse_qsl(url.query, keep_blank_values=True)
    normalized = []
    callback = None
    for key, value in query:
        if key in ("code_challenge", "state", "nonce"):
            if not re.fullmatch(r"[A-Za-z0-9_-]{32,128}", value):
                raise ValueError(f"unexpected generated OAuth {key}")
            value = f"<{key}>"
        elif key == "ext_agent_host_id":
            if not re.fullmatch(r"urn:uuid:[0-9a-f-]{36}", value):
                raise ValueError("missing generated ChatGPT device ID")
            value = "urn:uuid:<device>"
        elif key == "callback_url":
            callback = callback_url(stdout)
            value = "http://127.0.0.1:<port>/oauth/callback/<id>"
        normalized.append((key, value))
    canonical_url = urlunsplit((url.scheme, url.netloc, url.path, urlencode(sorted(normalized)), url.fragment))
    stdout = stdout[:match.start()] + canonical_url + stdout[match.end():]
    if callback:
        stdout = stdout.replace(callback, "http://127.0.0.1:<port>/oauth/callback/<id>")
    return stdout


def execute(case, command, target):
    cwd = target / "cwd"
    cwd.mkdir(parents=True)
    auth = cwd / "auth.json"
    if case.seed is not None:
        auth.write_bytes(case.seed)
        if os.name == "posix":
            auth.chmod(0o644)
    command = [*command, *case.args]
    env = runtime_environment()
    requests = []
    callback = None
    start_ms = time.time_ns() // 1_000_000
    if case.action.startswith("device"):
        with DevicePeer(case.action == "device-denied") as peer:
            env["KIMI_CODE_OAUTH_HOST"] = "" if case.action == "device-fallback" else peer.host
            env["KIMI_OAUTH_HOST"] = peer.host if case.action == "device-fallback" else "http://127.0.0.1:1"
            result = subprocess.run(command, cwd=cwd, input=case.input, env=env, capture_output=True, timeout=TIMEOUT)
            requests = peer.requests.copy()
        code, stdout, stderr = result.returncode, result.stdout, result.stderr
    elif case.action:
        code, stdout, stderr, callback = interactive(command, cwd, env, case.action)
    else:
        result = subprocess.run(command, cwd=cwd, input=case.input, env=env, capture_output=True, timeout=TIMEOUT)
        code, stdout, stderr = result.returncode, result.stdout, result.stderr
    (target / "stdout").write_bytes(stdout)
    (target / "stderr").write_bytes(stderr)
    now_ms = time.time_ns() // 1_000_000
    saved = auth.read_bytes() if auth.is_file() else None
    output = {
        "command": command, "code": code, "stdout": stdout.decode(), "stderr": stderr.decode(),
        "stdoutSha256": file_hash(target / "stdout"), "stderrSha256": file_hash(target / "stderr"),
        "authSha256": file_hash(auth) if saved is not None else None,
        "authMode": stat.S_IMODE(auth.stat().st_mode) if saved is not None else None,
        "authUnchanged": saved == case.seed, "callback": callback, "requests": requests,
        "extraFiles": sorted(path.name for path in cwd.iterdir() if path != auth),
    }
    if case.action.startswith("device") and code == 0 and saved:
        entries = json.loads(saved)
        credential = entries.get("kimi-coding", {})
        expires = credential.pop("expires", None)
        output["credential"] = {
            "entries": entries,
            "expiresInFixtureWindow": type(expires) is int and start_ms <= expires - 3_600_000 <= now_ms,
            "pretty": saved == json.dumps(json.loads(saved), indent=2).encode(),
        }
    return output


def compare(case, pi, rust):
    differences = []
    launcher = case.stdout is not None and case.stdout.startswith("Usage: ")
    malformed = case.name == "kimi-malformed-file"
    denied_callback = case.action == "callback"
    expect_fields = {"type": "oauth", "access": "synthetic-access", "refresh": "synthetic-refresh"}

    def check(actual, expected, label):
        if actual != expected:
            differences.append(label)

    for runtime, observed in (("pi", pi), ("rust", rust)):
        pi_side = runtime == "pi"
        strict_file = malformed and not pi_side
        success_device = case.action.startswith("device") and case.code == 0 and not strict_file
        expected_code = 1 if strict_file else case.code
        expected_stderr = case.stderr
        if denied_callback and not pi_side:
            expected_stderr = "Error: invalid provider configuration: [REDACTED]\n"
        if strict_file:
            expected_stderr = "Error: auth.json must contain a JSON object\n"
        expected_stdout = DEVICE if strict_file else case.stdout
        if launcher:
            name = "npx @earendil-works/pi-ai" if pi_side else "opi-ai"
            expected_stdout = expected_stdout.replace("<executable>", name, 1)
        check(observed["code"], expected_code, f"{runtime}.exit")
        check(observed["stderr"], expected_stderr, f"{runtime}.stderr")
        if expected_stdout is not None:
            check(observed["stdout"], expected_stdout, f"{runtime}.stdout")
        check(observed["authUnchanged"], not success_device, f"{runtime}.fileChanged")
        if success_device:
            check(observed.get("credential"), {
                "entries": {**(OTHER if case.seed == OLD_FILE else {}), "kimi-coding": expect_fields},
                "expiresInFixtureWindow": True, "pretty": True,
            }, f"{runtime}.credential")
            if os.name == "posix":
                check(observed["authMode"], 0o600, f"{runtime}.fileMode")
        extras = [".auth.json.lock"] if not pi_side and (success_device or strict_file) else []
        check(observed["extraFiles"], extras, f"{runtime}.fileCleanup")
        if case.action.startswith("device"):
            requests = [
                {"path": path, "method": "POST", "contentType": "application/x-www-form-urlencoded",
                 "accept": "application/json", "form": form}
                for path, form in [("/api/oauth/device_authorization", f"client_id={CLIENT_ID}"),
                                   ("/api/oauth/token", TOKEN_FORM)]
            ]
            check(observed["requests"], requests, f"{runtime}.requests")
        if denied_callback:
            check(observed["callback"], {"httpStatus": 400, "remoteDetailInBody": pi_side,
                                        "stdinHeldOpen": True, "listenerClosed": True}, f"{runtime}.callback")
        for private in ("synthetic-access", "synthetic-refresh", "synthetic-private-code", "synthetic-private-detail"):
            check(private in observed["stdout"] + observed["stderr"], False, f"{runtime}.redaction:{private}")
    if not malformed:
        check(normalize_stdout(pi["stdout"]), normalize_stdout(rust["stdout"]), "pair.stdout")
    retained = []
    if launcher:
        retained.append("launcher-name")
    if malformed:
        retained.append("malformed-credentials-preserved")
    if denied_callback:
        retained.append("callback-error-detail-redacted")
    return {"differences": differences, "retained": retained}


def release(snapshot):
    sources = ("cli.ts", "providers/all.ts", "auth/types.ts", "auth/oauth/kimi-coding.ts",
               "auth/oauth/openrouter.ts", "auth/oauth/anthropic.ts", "auth/oauth/openai-chatgpt.ts",
               "auth/oauth/github-copilot.ts", "auth/oauth/openai-codex.ts", "auth/oauth/radius.ts")
    baseline = verify_baseline(snapshot, [f"packages/ai/src/{source}" for source in sources], ())
    package = snapshot.parent / "node_modules/@earendil-works/pi-ai"
    manifest = json.loads((package / "package.json").read_text(encoding="utf-8"))
    require(manifest["bin"], {"pi-ai": "dist/cli.js"}, "published bin")
    return package / manifest["bin"]["pi-ai"], {**baseline, "binSha256": file_hash(package / "dist/cli.js")}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        entry, upstream = release(args.snapshot.resolve())
        candidate = args.rust_executable.resolve()
        candidate_hash = file_hash(candidate)
        args.output_dir.mkdir(parents=True, exist_ok=False)
        rows = []
        for case in CASES:
            pi = execute(case, ["node", str(entry)], args.output_dir / "pi" / case.name)
            rust = execute(case, [str(candidate)], args.output_dir / "rust" / case.name)
            rows.append({"name": case.name, "pi": pi, "rust": rust, **compare(case, pi, rust)})
        require(file_hash(candidate), candidate_hash, "Rust executable after replay")
        report = {"piRelease": upstream, "rustSha256": candidate_hash, "platform": platform.platform(),
                  "cargoLockSha256": file_hash(REPO_ROOT / "Cargo.lock"), "cases": rows}
        (args.output_dir / "comparison.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        different = [row for row in rows if row["differences"]]
        for row in different:
            print(f'{row["name"]}: {", ".join(row["differences"])}', file=sys.stderr)
        print(f"{len(rows) - len(different)}/{len(rows)} paired AI CLI cases passed")
        return 1 if different else 0
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"AI CLI replay failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
