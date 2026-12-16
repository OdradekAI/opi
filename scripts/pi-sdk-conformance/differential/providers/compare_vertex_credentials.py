"""Verify Vertex wire, phase ordering and declared cross-runtime differences."""
from argparse import ArgumentParser
from collections import Counter
from copy import deepcopy
import json
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from agent.replay_agent_strict_cleanup import write


ROUTES = {
    "global": "aiplatform.googleapis.com",
    "us": "aiplatform.us.rep.googleapis.com",
    "eu": "aiplatform.eu.rep.googleapis.com",
}
ADC_PROJECT = {
    "adc-stored-source": ("stored-project", "us-central1", "stored"),
    "adc-call-scope": ("stored-project", "eu", "call"),
    "adc-legacy-project": ("legacy-project", "us", "host"),
    "adc-primary-project": ("host-project", "global", "host"),
    "adc-named-region": ("host-project", "europe-west4", "host"),
    "adc-registered-both": ("registered-project", "global", "call"),
    "adc-registered-legacy": ("legacy-registration", "europe-west4", "host"),
    "adc-registered-project-legacy-location": ("registered-project", "europe-west4", "host"),
    "adc-registered-legacy-project-location": ("legacy-registration", "global", "host"),
    "adc-registered-project-only": ("registered-project", "eu", "host"),
    "adc-registered-location-only": ("stored-project", "global", "host"),
    "adc-registered-location-legacy-env": ("legacy-env-project", "eu", "host"),
    "adc-registered-no-ambient-scope": ("registered-project", "global", "host"),
    "adc-registered-full-model": ("legacy-registration", "europe-west4", "host"),
    "adc-registered-denied": ("registered-project", "global", "host"),
}
SCOPE = "https://www.googleapis.com/auth/cloud-platform"
AUDIENCE = "//iam.googleapis.com/projects/123456789/locations/global/workloadIdentityPools/fixture/providers/oidc"
GRANT = "urn:ietf:params:oauth:grant-type:"
TOKEN_TYPE = "urn:ietf:params:oauth:token-type:"
SUCCESS = ["start", "text_start", "text_delta", "text_end", "done"]


def express_key(step):
    return {
        "express-ambient": "host-express",
        "express-call-env": "call-express",
        "express-stored": "stored-express",
        "express-explicit": "explicit-express",
        "express-file-ignored": "host-express",
        "express-ambient-base": "explicit-express",
        "express-model-base": "explicit-express",
        "express-ephemeral": "auth_tokens/fixture-live-only",
        "express-full-model": "host-express",
        "express-ambient-full-model": "host-express",
        "express-custom-full-model": "host-express",
        "express-registered": "host-express",
        "express-registered-full-model": "host-express",
    }.get(step["id"])


def source(step, platform):
    name = step["id"]
    if name in {"default-file-native", "default-file-both"}:
        return "appdata" if platform == "win32" else "home"
    if name == "default-file-config-dir":
        return "sdk"
    if name == "adc-service-account":
        return "service"
    if step.get("isolated_ca"):
        return "user"
    return ADC_PROJECT.get(name, ("host-project", "us-central1", "host"))[2]


def route(step, model):
    name = step["id"]
    model = step.get("model", model)
    qualified = model.startswith("projects/")
    resource = model if qualified else f"publishers/google/models/{model}"
    suffix = f"/{resource}:streamGenerateContent?alt=sse"
    if base := step.get("base"):
        url = urlsplit(base)
        version = "" if name in {"adc-model-base", "adc-custom-full-model",
                                 "adc-registered-custom-full-model"} else "/v1"
        return url.netloc, url.path.rstrip("/") + version + suffix
    key = express_key(step)
    project, location, _ = ADC_PROJECT.get(name, ("host-project", "us-central1", "host"))
    if key:
        host, prefix = ROUTES["global"], ""
    else:
        host = ROUTES.get(location, f"{location}-aiplatform.googleapis.com")
        prefix = "" if qualified else f"/projects/{project}/locations/{location}"
    if "GOOGLE_VERTEX_BASE_URL" in step["host"]:
        return "vertex-gateway.test", "/ambient/v1" + prefix + suffix
    return host, "/v1" + prefix + suffix


def predicted(step, platform, side):
    """Describe phase boundaries independently of the captured traffic."""
    name = step["id"]
    mode = step.get("cancel")
    selection = source(step, platform)
    key = express_key(step)
    rotating = mode == "exchange" and selection == "user"
    closed_before_payload = (
        name in {"adc-missing-selected", "adc-incomplete", "adc-unsupported-stored"}
        or name == "default-file-native" and platform == "win32" and side == "pi"
    )
    creds = [] if key else ["oauth"] if selection in {"user", "service"} else ["subject", "sts"]
    phases = ["begin", "checked"]
    if step.get("lookup"):
        if side == "rust":
            phases += creds
        phases.append("lookup")
    if mode == "before":
        phases += ["cancel", "terminal"]
    elif closed_before_payload:
        phases += ["terminal"]
    elif name == "adc-malformed-selected":
        phases += ["payload", "terminal"] if side == "pi" else ["terminal"]
    elif step.get("token_error"):
        phases += ["payload", *creds, "http-400", "terminal"] if side == "pi" else [*creds, "terminal"]
    elif mode == "payload-reject":
        phases += [*(creds if side == "rust" else []), "payload", "terminal"]
    elif mode == "payload":
        phases += ["payload", "cancel", *creds, "terminal"] if side == "pi" else [
            *creds, "payload", "cancel", "terminal"]
    elif mode == "exchange":
        if side == "pi":
            phases += ["payload", *creds, "cancel", "release", "terminal", "settled"]
        else:
            phases += [*creds, "cancel", "terminal", *(["release"] if rotating else []), "settled"]
    else:
        phases += ["payload", *creds] if side == "pi" else [*creds, "payload"]
        if name == "express-ephemeral":
            phases.append("terminal")
        elif step.get("model_error"):
            phases += ["model", "http-403", "terminal"]
        elif mode == "model":
            phases += ["model", "raw-content", "cancel", "terminal", "settled"]
        else:
            phases += ["model", "raw-content", "raw-finish", "terminal"]
    if step.get("reopen"):
        if side == "rust" and rotating:
            phases.append("rotation-ack")
        phases.append("cleanup")
        reuse = side == "rust" and rotating and not step.get("renew")
        refresh = [] if reuse else creds
        phases += ["payload", *refresh] if side == "pi" else [*refresh, "payload"]
        phases += ["model", "raw-content", "raw-finish", "terminal"]
    phases.append("end")
    stop = "stop"
    if mode in {"before", "exchange", "model", "payload"}:
        stop = "aborted"
    elif closed_before_payload or name in {"adc-malformed-selected", "express-ephemeral", "adc-payload-rejected"} \
            or step.get("token_error") or step.get("model_error"):
        stop = "error"
    return phases, stop


class Verdict:
    def __init__(self):
        self.checks = 0
        self.failures = []

    def equal(self, label, got, want):
        self.checks += 1
        if got != want:
            self.failures.append({"assertion": label, "actual": got, "expected": want})


def verify_terminal(verdict, tag, terminal, stop, partial, side):
    def eq(name, got, want):
        verdict.equal(f"{tag}/{name}", got, want)
    expected_text = "vertex ok" if stop == "stop" or partial else ""
    expected_events = SUCCESS if stop == "stop" else [*(SUCCESS[:3] if partial else []), "error"]
    eq("event-order", terminal["events"], expected_events)
    eq("stop", terminal["stop"], stop)
    eq("text", terminal["text"], expected_text)
    eq("raw-stop", terminal["rawStop"], "STOP" if stop == "stop" else None)
    usage = [12, 3, 15] if stop == "stop" else [0, 0, 0 if side == "pi" else None]
    eq("usage", terminal["usage"], usage)
    eq("error-presence", terminal["error"] is not None, stop != "stop")
    if side == "rust" and stop == "aborted":
        eq("abort-type", terminal["cause"]["name"], "Cancelled")


def verify_round(plan, capture, *, legacy=False):
    verdict = Verdict()
    platform = capture["platform"]
    counts = {side: Counter() for side in ("pi", "rust")}
    names = {step["id"] for step in plan["cases"]}
    for side in ("pi", "rust"):
        verdict.equal(f"{side}/cases", sorted(capture[side]), sorted(names))
        verdict.equal(f"{side}/wire", sorted(capture["wire"][side]), sorted(names))
        for step in plan["cases"]:
            name = step["id"]
            obs = capture[side][name]
            rows = capture["wire"][side][name]
            selected = source(step, platform)
            key = express_key(step)
            phases, stop = predicted(step, platform, side)

            def eq(field, got, want):
                verdict.equal(f"{side}/{name}/{field}", got, want)

            eq("phase-order", [row[0] for row in rows], phases)
            reads = (1 if side == "rust" else 2) + int(not ("key" in step or step.get("cancel") == "before"))
            if step["stored"].get("oauth") and side == "pi":
                reads -= 1
            reads += int(bool(step.get("lookup"))) + int(bool(step.get("reopen")))
            eq("store-reads", obs["reads"], reads)
            ready = name not in {"express-ephemeral", "adc-missing-selected", "adc-incomplete",
                                 "adc-unsupported-stored"}
            if name == "default-file-native" and platform == "win32" and side == "pi":
                ready = False
            eq("configuration", obs["ready"], ready)
            if side == "rust":
                eq("configuration-error", obs.get("checkError") is not None, name == "adc-unsupported-stored")
            if step.get("lookup"):
                eq("lookup", obs["lookup"], {"ready": True, "token": None, "base": None} if side == "pi" else {
                    "ready": True, "scheme": "Bearer", "base": "https://us-central1-aiplatform.googleapis.com"
                    "/v1/projects/host-project/locations/us-central1/publishers/google/models"})
            else:
                eq("no-extra-lookup", obs["lookup"], None)
            verify_terminal(verdict, f"{side}/{name}/first", obs["first"], stop, step.get("cancel") == "model", side)
            if step.get("reopen"):
                verify_terminal(verdict, f"{side}/{name}/reopened", obs["reopened"], "stop", False, side)
            else:
                eq("no-more-results", obs["reopened"], None)
            if side == "rust" and stop == "error":
                error = "AuthFailed" if step.get("model_error") else {
                    "adc-payload-rejected": "CallbackPhase", "adc-incomplete": "CredentialNeeded",
                }.get(name, "Config")
                eq("error-kind", obs["first"].get("cause", {}).get("name"), error)
            if name == "express-ephemeral":
                eq("ephemeral-diagnostic", "only supported by the live API" in (obs["first"]["error"] or ""), True)

            token = f"bearer-{selected}"
            if selected == "user" and step.get("reopen") and (side == "pi" or step.get("renew")):
                token += "-reopen"
            attempts = Counter()
            for row in rows:
                kind = row[0]
                attempts[kind] += 1
                number = attempts[kind]
                if kind == "settled":
                    mode = step["cancel"]
                    expected_kind = "model" if mode == "model" else "oauth" if selected == "user" else "sts"
                    finished = expected_kind == "oauth" or (expected_kind == "sts" and side == "pi")
                    eq("held-peer-release", row[1:], [expected_kind, finished, expected_kind == "oauth"])
                if kind not in {"subject", "sts", "oauth", "model"}:
                    continue
                counts[side][kind] += 1
                data = row[1]
                prefix = f"{kind}-{number}"
                eq(prefix + "/method", data["method"], "GET" if kind == "subject" else "POST")
                if kind in {"subject", "sts"}:
                    eq(prefix + "/loopback-origin", data["host"].split(":")[0], "127.0.0.1")
                if kind != "model":
                    eq(prefix + "/no-model-credentials", [data[field] for field in ("auth", "apiKey", "quota")],
                       [None, None, None])
                if kind == "subject":
                    eq(prefix + "/source", data["path"], "/subject/" + selected)
                    eq(prefix + "/status", data["status"], 200)
                elif kind in {"oauth", "sts"}:
                    form = dict(parse_qsl(data["body"], strict_parsing=True))
                    eq(prefix + "/form-decoding", data["form"], form)
                    if kind == "sts":
                        eq(prefix + "/path", data["path"], "/sts")
                        eq(prefix + "/form", form, {"grant_type": GRANT + "token-exchange", "audience": AUDIENCE,
                            "requested_token_type": TOKEN_TYPE + "access_token", "scope": SCOPE,
                            "subject_token": "subject-" + selected, "subject_token_type": TOKEN_TYPE + "jwt"})
                        eq(prefix + "/status", data["status"], 400 if step.get("token_error") else 200)
                    else:
                        eq(prefix + "/origin", [data["host"], data["path"], data["status"]],
                           ["oauth2.googleapis.com", "/token", 200])
                        if selected == "user":
                            refresh = "fixture-rotated" if side == "rust" and number == 2 else "fixture-refresh"
                            eq(prefix + "/refresh-form", form, {"grant_type": "refresh_token",
                                "client_id": "fixture-cid", "client_secret": "fixture-csec", "refresh_token": refresh})
                        else:
                            eq(prefix + "/grant", {k: v for k, v in form.items() if k != "assertion"},
                               {"grant_type": GRANT + "jwt-bearer"})
                            eq(prefix + "/signed-jwt", data.get("assertion"), {
                                "header": {"alg": "RS256"},
                                "claims": {"iss": "fixture@fixture-project.iam.gserviceaccount.com",
                                           "aud": "https://oauth2.googleapis.com/token", "scope": SCOPE}})
                else:
                    host, path = route(step, plan["model"])
                    eq(prefix + "/host-and-path", [data["host"], data["path"]], [host, path])
                    eq(prefix + "/credential", [data["apiKey"], data["auth"], data["quota"]],
                       [key, None if key else "Bearer " + token, "fixture-quota" if selected == "user" else None])
                    eq(prefix + "/status", data["status"], 403 if step.get("model_error") else 200)
                    eq(prefix + "/body", data["body"], {"contents": [
                        {"parts": [{"text": "vertex credentials fixture"}], "role": "user"}],
                        "generationConfig": {"maxOutputTokens": plan["maxTokens"], "thinkingConfig": {"thinkingBudget": 0}}})
            counts[side]["settled"] += attempts["settled"]
    verdict.equal("proxy/authorized-and-closed", all(
        row["status"] == 200 and row["closed"] and not row["originCredentialsAtProxy"]
        and row["authority"].removesuffix(":443") in plan["hosts"] for row in capture["connect"]), True)
    if not legacy or "connectByCase" in capture:
        mapping = capture.get("connectByCase", {})
        verdict.equal("proxy/sides", sorted(mapping), ["pi", "rust"])
        assigned = Counter()
        for side, cases in mapping.items():
            verdict.equal(f"{side}/proxy/cases", sorted(cases), sorted(names))
            for name, authorities in cases.items():
                assigned.update(authorities)
                sends = Counter(row[1]["host"] + ":443" for row in capture["wire"][side][name]
                                if row[0] in {"oauth", "model"})
                leftover = Counter(authorities)
                verdict.equal(f"{side}/{name}/proxy-covers-sends", sends <= leftover, True)
                leftover.subtract(sends)
                if side == "pi" and name == "adc-cancel-model":
                    # Undici can open another tunnel around an aborted fetch without a POST.
                    allowed = {"us-central1-aiplatform.googleapis.com:443"}
                    verdict.equal(f"{side}/{name}/aborted-tunnel", sum((+leftover).values()) <= 1
                                  and set(+leftover) <= allowed, True)
                else:
                    verdict.equal(f"{side}/{name}/no-extra-tunnels", +leftover, {})
        verdict.equal("proxy/tunnel-attribution", assigned, Counter(row["authority"] for row in capture["connect"]))
    return verdict, {side: dict(count) for side, count in counts.items()}


def negative_controls(plan, capture):
    def request(trace, side, case, name):
        return next(row[1] for row in trace["wire"][side][case] if row[0] == name)
    scenarios = {
        "endpoint-host": lambda t: request(t, "rust", "adc-call-scope", "model").update(host="aiplatform.googleapis.com"),
        "express-key-precedence": lambda t: request(t, "rust", "express-stored", "model").update(apiKey="call-express"),
        "file-precedence": lambda t: request(t, "rust", "adc-call-scope", "subject").update(path="/subject/host"),
        "exchange-scope": lambda t: request(t, "pi", "adc-primary-project", "sts")["form"].update(scope="wrong"),
        "quota-header": lambda t: request(t, "rust", "adc-authorized-user", "model").update(quota=None),
        "oauth-ack": lambda t: t["wire"]["rust"]["adc-cancel-rotating"].remove(["rotation-ack"]),
        "socket-cleanup": lambda t: next(row for row in t["wire"]["rust"]["adc-cancel-exchange"]
                                         if row[0] == "settled").__setitem__(2, True),
        "terminal-order": lambda t: t["rust"]["adc-cancel-model"]["first"]["events"].reverse(),
        "proxy-auth-header": lambda t: t["connect"][0].update(originCredentialsAtProxy=True),
    }
    if "adc-full-model" in capture["wire"]["rust"]:
        scenarios["duplicated-resource-scope"] = lambda t: request(t, "rust", "adc-full-model", "model").update(
            path="/v1/projects/host-project/locations/us-central1" + route(
                next(case for case in plan["cases"] if case["id"] == "adc-full-model"), plan["model"])[1][3:])
    if "adc-registered-both" in capture["wire"]["rust"]:
        scenarios["registered-scope-precedence"] = lambda t: request(
            t, "rust", "adc-registered-both", "model"
        ).update(path="/v1/projects/call-project/locations/eu/publishers/google/models/"
                      + plan["model"] + ":streamGenerateContent?alt=sse")
    result = {}
    for name, mutate in scenarios.items():
        bad = deepcopy(capture)
        mutate(bad)
        verdict, _ = verify_round(plan, bad)
        result[name] = len(verdict.failures)
    return result


def main():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--expect-difference", action="store_true")
    args = parser.parse_args()
    report = json.loads((args.output / "report.json").read_bytes())
    plan = json.loads((args.output / "cases.json").read_bytes())
    reviews = []
    controls = {}
    for proof in report["rounds"]:
        trace = args.output / proof["trace"]
        if file_hash(trace) != proof["sha256"]:
            raise ValueError(f"trace identity changed: {trace}")
        observation = json.loads(trace.read_bytes())
        verdict, counts = verify_round(plan, observation, legacy=args.expect_difference)
        reviews.append({"trace": proof["trace"], "counts": counts, "checks": verdict.checks,
                        "failures": verdict.failures})
        if not controls and not args.expect_difference:
            controls = negative_controls(plan, observation)
    write(args.output / "comparison.json", {"rounds": reviews, "negativeControls": controls})
    differences = [failure for result in reviews for failure in result["failures"]]
    print(f"{len(reviews)} rounds, {sum(result['checks'] for result in reviews)} checks, "
          f"{len(differences)} differences, {len(controls)} negative controls")
    for failure in differences[:30]:
        print(json.dumps(failure, ensure_ascii=False))
    if args.expect_difference:
        if not differences:
            raise SystemExit("expected red comparison was green")
    elif differences or len(reviews) < 3 or not controls or not all(controls.values()):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
