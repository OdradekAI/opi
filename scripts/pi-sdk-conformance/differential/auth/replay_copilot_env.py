"""Compare Pi 1.6.1 and opi Copilot environment credentials over loopback TLS."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import platform
import queue
import ssl
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from auth.replay_copilot_pi_profile import (
    ADOPTION, BASE, FOLLOWUP, GRANT, MODEL, MODULES, NODE_GUARD, PRODUCT_ARCHIVE,
    PRODUCT_LOCK, PROVIDER, SAVED_EXPIRY, SOURCES, TLS_FIXTURES, CopilotReplay, Handler,
    chat, chat_history, exchange, keychain_entry, loopback, pem_fixture, token, turn,
)
from catalog.replay_remote_catalog import product_library, write
from lifecycle.replay_telemetry import require, verify_baseline


ENV = "COPILOT_GITHUB_TOKEN"
MESSAGES = "claude-sonnet-4.6"
PATHS = {BASE: "/responses", MODEL: "/chat/completions", MESSAGES: "/v1/messages"}
VALUES = {
    # An access-token-shaped value still goes to the catalog's personal endpoint.
    "env-shaped": "tid=synthetic-env;exp=2;proxy-ep=proxy.fixture.invalid;",
    "env-opaque": "synthetic-opaque-copilot-env",
}
PROMPT = "Check the Copilot environment"
SOURCES = (*SOURCES, "packages/ai/src/auth/context.ts", "packages/ai/src/auth/helpers.ts",
           "packages/ai/src/api/anthropic-messages.ts", "packages/coding-agent/src/cli/auth-command.ts")
MODULES = (*MODULES, "auth/context.js", "auth/helpers.js", "api/anthropic-messages.js")
ENV_GUARD = NODE_GUARD.replace(
    "  if (exchanges.has(url.href)) {",
    """  if (url.origin === "https://api.individual.githubcopilot.com"
      && ["/responses", "/chat/completions", "/v1/messages"].includes(url.pathname)) {
    return transportFetch(origin + url.pathname + url.search, { ...init, redirect: "error" });
  }
  if (exchanges.has(url.href)) {""",
)

CASES = (
    "environment-only", "saved-model-preference", "environment-messages",
    "environment-rejected", "environment-chat-rejected", "environment-messages-rejected",
    "existing-oauth-first", "imported-oauth-revoked", "logout-and-reopen",
)


class EnvHandler(Handler):
    def expected_secret(self, label):
        if label in VALUES:
            return VALUES[label]
        return super().expected_secret(label)

    def expected_query(self, path):
        return "beta=true" if self.server.runtime == "pi" and path == "/v1/messages" else ""


class EnvReplay(CopilotReplay):
    env_token = VALUES["env-shaped"]

    def driver(self, runtime, root, action, offline):
        command, env = super().driver(runtime, root, action, offline)
        if self.env_token is not None:
            env[ENV] = self.env_token
        if runtime == "rust" and self.wire_driver and action == "rpc":
            env["OPI_COPILOT_REPLAY_USE_ENV"] = "1"
        return command, env

    def pi_logout(self, root):
        command, env = self.driver("pi", root, "rpc", True)
        result = subprocess.run(
            [*command[:4], "auth", "logout", PROVIDER], cwd=root / "workspace", env=env,
            capture_output=True, encoding="utf-8", timeout=25,
        )
        (root / "logout.out").write_text(result.stdout, encoding="utf-8")
        (root / "logout.err").write_text(result.stderr, encoding="utf-8")
        require(result.returncode, 0, "Pi auth logout")


def profile(root, origin, *, settings=None, saved=None, expired=False):
    for directory in ("opi", "pi", "sessions", "synthetic-keychain", "workspace"):
        (root / directory).mkdir(parents=True)
    (root / "system.txt").write_text("Synthetic Copilot environment test", encoding="utf-8")
    if settings is not None:
        write(root / "pi/settings.json", {"defaultProvider": PROVIDER, "defaultModel": settings})
    if saved is None:
        return
    common = {"access": token(origin, "saved"), "refresh": GRANT}
    if saved == "native":
        write(keychain_entry(root), {**common, "version": 1, "kind": "oauth",
              "expires_at": SAVED_EXPIRY // 1000 + 300, "available_model_ids": [MODEL]})
        keychain_entry(root, marker=True).write_text("oauth_token", encoding="utf-8")
        # An older Pi account must not replace a saved opi account.
        common["access"] = token(origin, "old-pi")
    write(root / "pi/auth.json", {PROVIDER: {**common, "type": "oauth",
          "expires": 1 if expired else SAVED_EXPIRY, "availableModelIds": [MODEL]}})


def snapshot(root):
    return {
        "entries": {entry.name: file_hash(entry) for entry in (root / "synthetic-keychain").iterdir()},
        "adoption": file_hash(root / "opi" / ADOPTION) if (root / "opi" / ADOPTION).is_file() else None,
        "pi": {name: file_hash(root / "pi" / name) for name in ("settings.json", "auth.json")
               if (root / "pi" / name).is_file()},
    }


def check_env_untouched(root, runtime, original):
    current = snapshot(root)
    require(current["entries"], original["entries"], "environment did not change protected entries")
    require(current["adoption"], original["adoption"], "environment did not change adoption state")
    require(current["pi"].get("settings.json"), original["pi"].get("settings.json"),
            "environment did not change saved model settings")
    pi_auth = root / "pi/auth.json"
    if runtime == "pi" and pi_auth.is_file():
        require(json.loads(pi_auth.read_text(encoding="utf-8")), {}, "Pi did not save environment token")
    # A product process may write ordinary runtime files, but never copy the
    # environment token to them. Inspect only these isolated fixture roots.
    for directory in ("opi", "pi", "sessions", "synthetic-keychain"):
        for file in (root / directory).rglob("*"):
            if file.is_file():
                raw = file.read_bytes()
                require(any(value.encode() in raw for value in VALUES.values()), False,
                        f"environment token absent from {file.name}")
    return current


def rejected_turn(rpc, runtime, *, oauth):
    rpc.send("prompt", "rejected", message=PROMPT)
    end_type, summary_type = (
        ("agent_end", "agent_settled") if runtime == "pi" else ("AgentEnd", "run_summary")
    )
    end = rpc.wait(lambda row: row.get("type") == end_type, "failed agent end")
    rpc.wait(lambda row: row.get("type") == summary_type, "failed run summary")
    types = [row["type"] for row in rpc.rows]
    if runtime == "pi":
        failure = end["messages"][-1]
        require(failure["stopReason"], "error", "Pi failed terminal outcome")
        hint = "OAuth refresh failed for github-copilot: 401" if oauth else "401"
        require(hint in failure["errorMessage"], True, "Pi observed the intended 401")
    else:
        remediation = [row["remediation"] for row in rpc.rows if row["type"] == "CredentialRevoked"]
        require(remediation, ["/login github-copilot"] if oauth else [],
                "only OAuth rejection should ask to log in")
        require("CredentialNeeded" in types, False, "no missing-credential event after rejection")
    require(types.index(end_type) < types.index(summary_type), True, "failed turn settled in order")
    return types


def observe(replay, tls, runtime, root, case):
    oauth = case in ("existing-oauth-first", "imported-oauth-revoked", "logout-and-reopen")
    revoked = case == "imported-oauth-revoked"
    rejection = case.endswith("-rejected")
    logout = case == "logout-and-reopen"
    preferred = case == "saved-model-preference"
    if "messages" in case:
        model = MESSAGES
    elif preferred or case == "environment-chat-rejected" or oauth and not logout:
        model = MODEL
    else:
        model = BASE
    saved = ("native" if runtime == "rust" and case == "existing-oauth-first" else "pi") if oauth else None
    path = PATHS[model]
    env_label = "env-opaque" if preferred else "env-shaped"
    replay.env_token = VALUES[env_label]
    expected = [exchange(mode="revoked")] if revoked else (
        [chat("saved", model)] if oauth and not logout else
        [("POST", path, env_label, "revoked" if rejection else None)]
    )
    if case == "environment-only":
        expected.append(("POST", path, env_label, None))
    with loopback(tls, expected, EnvHandler) as peer:
        peer.runtime = runtime
        replay.origin = peer.origin
        replay.wire_driver = False
        profile(root, peer.origin, settings=model if model != BASE else None, saved=saved, expired=revoked)
        original = snapshot(root)
        if logout:
            replay.listing(runtime, root, "before-logout", [MODEL])
            if runtime == "pi":
                replay.pi_logout(root)
            else:
                replay.logout(root, "logout")
            original = snapshot(root)
            require(original["entries"], {}, "logout removed the synthetic OAuth entry")
        with replay.rpc(runtime, root, "offline-start", True) as rpc:
            startup = rpc.state(runtime)
            require(startup, f"{PROVIDER}:{model}", "offline startup model")
        listed = replay.listing(runtime, root, "offline-models", [MODEL] if oauth and not logout else None)
        if not oauth or logout:
            require(len(listed), 33, "full offline environment chat catalog")
        require(peer.wire, [], "startup, listing and logout use no network")
        before_online = snapshot(root)
        replay.wire_driver = True
        with replay.rpc(runtime, root, "first-online", True) as rpc:
            require(rpc.state(runtime), startup, "online startup model")
            if case == "environment-only":
                target = {"provider": PROVIDER, "modelId": model} if runtime == "pi" else {"model": startup}
                rpc.send("set_model", "env-select", **target)
                rpc.response("env-select")
            if revoked or rejection:
                turns = [rejected_turn(rpc, runtime, oauth=revoked)]
            else:
                usage = (2, 1, None) if runtime == "rust" and model == MESSAGES else (2, 1, 3)
                turns = [turn(rpc, runtime, "prompt", PROMPT, ["user", "assistant"], usage)]
                if case == "environment-only":
                    roles = ["user", "assistant"] * (2 if runtime == "rust" else 1)
                    turns.append(turn(rpc, runtime, "followup", FOLLOWUP, roles))
        history = [[("user", PROMPT)]] if not revoked else []
        if case == "environment-only":
            history.append([("user", PROMPT), ("assistant", "ready"), ("user", FOLLOWUP)])
        posts = [row for row in peer.wire if row["method"] == "POST"]
        require([chat_history(row["body"]) for row in posts], history, "actual request histories")
        for row in posts:
            require(row["body"]["model"], model, "wire model ID")
            require((row["intent"], row["initiator"]), ("conversation-edits", "user"),
                    "Copilot request metadata")
        if not oauth or logout:
            final = check_env_untouched(root, runtime, original)
        else:
            final = snapshot(root)
            require(final, before_online, "fresh or rejected OAuth retained existing storage")
            if saved == "native":
                require(final, original, "existing opi store takes precedence over imported profile")
        return {"startup": startup, "offline": listed, "turns": turns, "wire": peer.wire,
                "before": original, "after": final}


def observe_before(replay, tls, directory):
    observations = {}
    for runtime in ("pi", "rust"):
        root = directory / runtime
        with loopback(tls, [("POST", "/responses", "env-shaped", None)] if runtime == "pi" else [],
                      EnvHandler) as peer:
            peer.runtime = runtime
            replay.origin = peer.origin
            profile(root, peer.origin)
            listing = replay.listing(runtime, root, "before", None)
            require(len(listing), 33 if runtime == "pi" else 0, "pre-fix catalog size")
            # Use the old Rust product RPC core with the equivalent explicit
            # model so the missing credential is observable on the wire path.
            replay.model = f"{PROVIDER}:{BASE}" if runtime == "rust" else None
            with replay.rpc(runtime, root, "first-online", True) as rpc:
                startup = rpc.state(runtime)
                require(startup, f"{PROVIDER}:{BASE}", "pre-fix explicit model for the same call")
                if runtime == "pi":
                    turns = [turn(rpc, runtime, "before", PROMPT, ["user", "assistant"])]
                else:
                    rpc.send("prompt", "before", message=PROMPT)
                    failure = rpc.wait(lambda row: row.get("type") == "CredentialNeeded",
                                       "pre-fix missing Copilot credential")
                    require(failure["provider_id"], PROVIDER, "pre-fix provider")
                    rpc.wait(lambda row: row.get("type") == "run_summary", "pre-fix failed run")
                    turns = [[row["type"] for row in rpc.rows]]
            observations[runtime] = {"startup": startup, "offline": listing, "turns": turns,
                                     "wire": peer.wire}
    return observations


def local_controls(replay, tls, directory):
    observations = {}
    for name, value in (("unset", None), ("blank", " \t"), ("empty-saved", VALUES["env-shaped"])):
        replay.env_token = value
        replay.wire_driver = False
        with loopback(tls, [], EnvHandler) as peer:
            replay.origin = peer.origin
            observations[name] = {}
            for runtime in ("pi", "rust"):
                root = directory / name / runtime
                profile(root, peer.origin, saved="pi" if name == "empty-saved" else None)
                if name == "empty-saved":
                    path = root / "pi/auth.json"
                    auth = json.loads(path.read_text(encoding="utf-8"))
                    auth[PROVIDER]["availableModelIds"] = []
                    write(path, auth)
                observations[name][runtime] = replay.listing(runtime, root, name, [])
    with loopback(tls, [], EnvHandler) as peer:
        root = directory / "explicit-opi"
        replay.origin = peer.origin
        profile(root, peer.origin, settings=MODEL)
        explicit = "anthropic:claude-sonnet-4-5-20250514"
        (root / "opi/config.toml").write_text(f'[defaults]\nmodel = "{explicit}"\n', encoding="utf-8")
        with replay.rpc("rust", root, "explicit-start", True) as rpc:
            require(rpc.state("rust"), explicit, "explicit opi model keeps precedence")
        observations["explicitOpi"] = explicit
    return observations


def chat_projection(wire):
    # Auth labels and model history are comparable even when the two RPC
    # sessions generate different request IDs or represent instructions differently.
    return [{**{key: row[key] for key in ("method", "path", "auth", "status")},
             "model": row.get("body", {}).get("model"),
             "history": chat_history(row["body"]) if "body" in row else None,
             "cap": next((row["body"][name] for name in ("max_output_tokens", "max_tokens",
                         "max_completion_tokens") if name in row["body"]), None) if "body" in row else None}
            for row in wire]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("snapshot", "pi-archive", "pi-install", "rust-cli-driver", "output"):
        parser.add_argument("--" + flag, type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path)
    parser.add_argument("--before-only", action="store_true")
    parser.add_argument("--case", choices=CASES, action="append")
    args = parser.parse_args()
    if not args.before_only and args.rust_executable is None:
        parser.error("--rust-executable is required for the paired run")
    try:
        args.rust_driver = args.rust_cli_driver.resolve(strict=True)
        if args.rust_executable is not None:
            args.rust_executable = args.rust_executable.resolve(strict=True)
        source = args.snapshot.resolve(strict=True)
        baseline = verify_baseline(source, SOURCES, tuple(("ai", path) for path in MODULES))
        installation = args.pi_install.resolve(strict=True)
        product, count = product_library(args.pi_archive.resolve(strict=True), installation, source)
        for path in MODULES:
            require(file_hash(installation / "node_modules/@earendil-works/pi-ai/dist" / path),
                    file_hash(source.parent / "node_modules/@earendil-works/pi-ai/dist" / path),
                    f"published AI module {path}")
        output = args.output.resolve()
        output.mkdir()
        ca, cert, key = (output / f"{name}.pem" for name in ("ca", "cert", "key"))
        material = TLS_FIXTURES.read_text(encoding="utf-8")
        for path, const in ((ca, "CERT_CA"), (cert, "CERT_SERVER_RSA"), (key, "KEY_SERVER_RSA")):
            path.write_text(pem_fixture(material, const), encoding="ascii", newline="\n")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        guard = output / "network-guard.mjs"
        guard.write_text(ENV_GUARD, encoding="utf-8")
        replay = EnvReplay(args, product / "dist/bundle/cli.js", guard, ca)
        binaries = [path for path in (args.rust_driver, args.rust_executable) if path]
        hashes = {str(path): file_hash(path) for path in binaries}
        cases = {}
        if args.before_only:
            cases["pre-fix"] = observe_before(replay, tls, output)
        else:
            for case in dict.fromkeys(args.case or CASES):
                pair = {runtime: observe(replay, tls, runtime, output / case / runtime, case)
                        for runtime in ("pi", "rust")}
                for key in ("startup", "offline"):
                    require(pair["pi"][key], pair["rust"][key], f"{case}: {key}")
                require(chat_projection(pair["pi"]["wire"]), chat_projection(pair["rust"]["wire"]),
                        f"{case}: projected model requests")
                cases[case] = pair
                print(f"{case} passed", flush=True)
            cases["controls"] = local_controls(replay, tls, output / "controls")
        require({str(path): file_hash(path) for path in binaries}, hashes, "replayed executable bytes")
        write(output / "report.json", {"schema": 1, "host": platform.platform(), "baseline": baseline,
              "verifiedProductFiles": count, "product": {"npmSha512": PRODUCT_ARCHIVE, "lockSha256": PRODUCT_LOCK},
              "rustSha256": hashes, "cases": cases})
    except (AssertionError, KeyError, ValueError, OSError, queue.Empty, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
