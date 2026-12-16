"""Compare consecutive Radius browser callbacks with one pinned Pi gateway peer."""

from __future__ import annotations

import argparse
import html
import json
from pathlib import Path
import re
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from auth.replay_get_auth import candidate
from lifecycle.replay_telemetry import require, verify_baseline


TARGET = "oauth_radius"
TEST = "radius_browser_token_non_ok_fails_typed_without_echo"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_radius_callback.mjs"
UNITS = ("providers/radius", "auth/oauth/radius", "auth/oauth/callback-server", "auth/oauth/pkce", "utils/oauth-page")
SOURCES = tuple(f"packages/ai/src/{name}.ts" for name in UNITS) + ("packages/ai/test/radius-oauth.test.ts",)
DIST = tuple(("ai", f"{name}.js") for name in UNITS)


def observe_log(stdout, pre_fix):
    require(stdout.count(f"test {TEST} ..."), 1, "exact named test")
    summary = (r"^test result: FAILED\. 0 passed; 1 failed; 0 ignored;" if pre_fix else
               r"^test result: ok\. 1 passed; 0 failed; 0 ignored;")
    require(len(re.findall(summary, stdout, re.M)), 1, "executed test count")
    observations = re.findall(r"RADIUS_CALLBACK_PAIR (\{[^\r\n]+\})", stdout)
    require(len(observations), 1, "one paired observation")
    trace = json.loads(observations[0])
    wire = [{"method": "GET", "path": "/v1/oauth", "valid": True},
            {"method": "POST", "path": "/v1/oauth/token", "valid": True}] * 2
    for runtime in ("pi", "rust"):
        require(trace[f"{runtime}_wire"], wire, f"{runtime} actual gateway requests")
        error = runtime == "pi"
        early = pre_fix and runtime == "rust"
        require(trace[runtime], [
            {"outcome": "rejected", "status": 200 if early else 502, "held": not early,
             "success_page": early, "page_detail": error, "error_detail": error},
            {"outcome": "ok", "status": 200, "held": not early, "success_page": True,
             "page_detail": False, "error_detail": False},
        ], f"{runtime} browser outcome")
    return trace


def page_text(body):
    """Read the shared browser-facing text while retaining the original HTML."""
    def element(tag):
        content = re.search(rf"<{tag}>(.*?)</{tag}>", body, re.S)
        return html.unescape(content[1]) if content else None

    details = re.search(r'<(div|pre) class="details">(.*?)</\1>', body, re.S)
    return {
        "title": element("title"), "heading": element("h1"), "message": element("p"),
        "details": html.unescape(details[2]) if details else None,
    }


def observe_pages(stdout):
    matches = re.findall(r"RADIUS_CALLBACK_PAGES (\{[^\r\n]+\})", stdout)
    require(len(matches), 1, "one set of browser pages")
    pages = json.loads(matches[0])
    result = {}
    for runtime in ("pi", "rust"):
        require([page["status"] for page in pages[runtime]], [502, 200], f"{runtime} consecutive page status")
        projection = []
        for page in pages[runtime]:
            require(page["contentType"], "text/html; charset=utf-8", f"{runtime} page content type")
            require(page["cacheControl"], "no-store", f"{runtime} page cache policy")
            heading = "Authentication successful" if page["status"] == 200 else "Authentication failed"
            text = page_text(page["body"])
            require([text["title"], text["heading"]], [heading, heading], f"{runtime} page heading")
            require(bool(text["message"]), True, f"{runtime} page message")
            projection.append({"status": page["status"], **text})
        result[runtime] = projection
    require(result["rust"][0]["details"], None, "Rust failure suppresses upstream detail")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--expect-pre-fix", action="store_true")
    args = parser.parse_args()
    if args.snapshot.name != "pi-1.6.1" or args.rounds < 1:
        parser.error("expected pi-1.6.1 and a positive round count")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    require(baseline["node"], "v24.13.0", "Node version")
    environment = runtime_environment()
    baseline["undici"] = subprocess.check_output(["node", "-p", "process.versions.undici"],
                                                 env=environment, text=True).strip()
    require(baseline["undici"], "7.18.2", "Node Undici")
    build = candidate(args.cargo_log, TARGET)
    output = args.output.resolve()
    output.mkdir()
    settings = {"OPI_PI_RADIUS_CALLBACK": str(snapshot)}
    command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", TEST]
    rounds = []
    for index in range(1, args.rounds + 1):
        run = subprocess.run(command, cwd=REPO_ROOT, env=environment | settings,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=25)
        log = output / f"round-{index}.log"
        log.write_bytes(run.stdout)
        require(run.returncode, 101 if args.expect_pre_fix else 0, f"test exit in {log}")
        trace = observe_log(run.stdout.decode("utf-8"), args.expect_pre_fix)
        pages = None if args.expect_pre_fix else observe_pages(run.stdout.decode("utf-8"))
        if rounds:
            require(trace, rounds[0]["trace"], "repeated observations")
            require(pages, rounds[0]["pages"], "repeated page observations")
        rounds.append({"command": command, "environment": settings, "named_tests": 1,
                       "exit": run.returncode, "log_sha256": file_hash(log), "trace": trace, "pages": pages})
        print(f"round {index}: one named test, two callback pages and four actual gateway requests per side", flush=True)
    require(candidate(args.cargo_log, TARGET), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "observer_sha256": file_hash(OBSERVER),
              "runner_sha256": file_hash(Path(__file__)), "pre_fix": args.expect_pre_fix, "rounds": rounds}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
