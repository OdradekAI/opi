"""Pair published Pi and a Rust release consumer against a local Vertex peer."""

import json
from pathlib import Path
import platform
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from agent.replay_agent_strict_cleanup import TOOLS, arguments, write
from providers.replay_builtin_routes import create_certificate
from catalog.replay_cloud_lookup import freeze
from sdk.replay_schema_corpus import build_probe
from lifecycle.replay_telemetry import require


PI = TOOLS / "providers/observe_vertex_credentials.mjs"
RUST = PI.with_suffix(".rs")
HOSTS = (
    "aiplatform.googleapis.com", "aiplatform.us.rep.googleapis.com",
    "aiplatform.eu.rep.googleapis.com", "us-central1-aiplatform.googleapis.com",
    "europe-west4-aiplatform.googleapis.com", "vertex-gateway.test", "oauth2.googleapis.com",
)
SCOPE = {"GOOGLE_CLOUD_PROJECT": "host-project", "GOOGLE_CLOUD_LOCATION": "us-central1"}
FILE = "GOOGLE_APPLICATION_CREDENTIALS"
KEY = "GOOGLE_CLOUD_API_KEY"
BASE = "GOOGLE_VERTEX_BASE_URL"
FULL_MODEL = "projects/model-project/locations/global/publishers/google/models/gemini-2.5-flash"


def fixture():
    cases = []

    def case(name, *, host=None, stored=None, env=None, **settings):
        cases.append({"id": name, "host": host or {}, "stored": stored or {}, "env": env or {}, **settings})

    def adc(name, *, host=None, stored=None, env=None, credentials="@host-adc",
            scope=SCOPE, **settings):
        ambient = scope | ({FILE: credentials} if credentials is not None else {}) | (host or {})
        case(name, host=ambient, stored=stored, env=env, **settings)

    case("express-ambient", host={KEY: "host-express"})
    case("express-call-env", host={KEY: "host-express"}, env={KEY: "call-express"})
    case("express-stored", host={KEY: "host-express"}, env={KEY: "call-express"},
         stored={"key": "stored-express", "env": {FILE: "@bad-json"}})
    adc("express-explicit", key="  explicit-express  ", env={KEY: "call-express"},
        stored={"key": "stored-express"}, credentials="@bad-json")
    adc("express-file-ignored", host={KEY: "host-express"}, credentials="@absent")
    adc("blank-explicit", key="", host={KEY: "host-express"})
    adc("marker-explicit", key="gcp-vertex-credentials", host={KEY: "host-express"})
    adc("marker-stored", stored={"key": "<ADC>"}, host={KEY: "host-express"})
    case("express-ephemeral", key="auth_tokens/fixture-live-only")
    adc("stored-env-key-is-not-credential", stored={"env": {KEY: "stored-env-only"}})
    adc("adc-stored-source", stored={"env": {FILE: "@stored-adc", "GOOGLE_CLOUD_PROJECT": "stored-project"}})
    adc("adc-call-scope", stored={"env": {FILE: "@stored-adc", "GOOGLE_CLOUD_LOCATION": "global",
                                         "GOOGLE_CLOUD_PROJECT": "stored-project"}},
        env={FILE: "@call-adc", "GOOGLE_CLOUD_LOCATION": "eu"})
    adc("adc-legacy-project", scope={"GCLOUD_PROJECT": "legacy-project", "GOOGLE_CLOUD_LOCATION": "us"})
    adc("adc-primary-project", host={"GCLOUD_PROJECT": "legacy-project", "GOOGLE_CLOUD_LOCATION": "global"})
    adc("adc-named-region", host={"GOOGLE_CLOUD_LOCATION": "europe-west4",
                                 "GOOGLE_API_KEY": "unused", "GEMINI_API_KEY": "also-unused"})
    adc("adc-ambient-base", host={BASE: "https://vertex-gateway.test/ambient/"})
    adc("adc-model-base", base="https://vertex-gateway.test/model/v1beta1/",
        host={BASE: "https://vertex-gateway.test/ambient/"})
    adc("express-ambient-base", key="explicit-express", host={BASE: "https://vertex-gateway.test/ambient/"})
    adc("express-model-base", key="explicit-express", base="https://vertex-gateway.test/model/",
        host={BASE: "https://vertex-gateway.test/ambient/"})
    adc("default-file-native", credentials=None, defaults=["native"])
    adc("default-file-both", credentials=None, defaults=["home", "appdata"])
    adc("default-file-config-dir", credentials=None, defaults=["home", "appdata", "sdk"],
        host={"CLOUDSDK_CONFIG": "@sdk-dir"})
    adc("adc-missing-selected", credentials="@absent", defaults=["home", "appdata"])
    adc("adc-malformed-selected", credentials="@bad-json", defaults=["home", "appdata"])
    adc("adc-incomplete", scope={"GOOGLE_CLOUD_PROJECT": "host-project"})
    adc("adc-unsupported-stored", stored={"oauth": True})
    adc("adc-authorized-user", credentials="@user-adc", isolated_ca=True)
    adc("adc-service-account", credentials="@service-adc", isolated_ca=True)
    adc("adc-sts-denied", token_error=True)
    adc("adc-model-denied", model_error=True)
    adc("adc-payload-rejected", cancel="payload-reject")
    adc("adc-cancel-before", cancel="before")
    adc("adc-cancel-payload", cancel="payload")
    adc("adc-cancel-exchange", cancel="exchange", reopen=True)
    adc("adc-cancel-rotating", credentials="@user-adc", isolated_ca=True, cancel="exchange", reopen=True)
    adc("adc-cancel-rotating-refresh", credentials="@user-adc", isolated_ca=True, cancel="exchange",
        reopen=True, renew=True)
    adc("adc-cancel-model", cancel="model", reopen=True)
    adc("adc-lookup", lookup=True)
    case("express-full-model", host={KEY: "host-express"}, model=FULL_MODEL)
    adc("adc-full-model", model=FULL_MODEL)
    case("express-ambient-full-model", host={KEY: "host-express", BASE: "https://vertex-gateway.test/ambient/"},
         model=FULL_MODEL)
    adc("adc-ambient-full-model", host={BASE: "https://vertex-gateway.test/ambient/"}, model=FULL_MODEL)
    case("express-custom-full-model", host={KEY: "host-express"}, base="https://vertex-gateway.test/model/",
         model=FULL_MODEL)
    adc("adc-custom-full-model", base="https://vertex-gateway.test/model/v1beta1/", model=FULL_MODEL)

    registered = {"project": "registered-project", "location": "global"}
    legacy = {"legacyProject": "legacy-registration", "legacyLocation": "europe-west4"}
    adc("adc-registered-both", registration=registered | legacy,
        stored={"env": {"GOOGLE_CLOUD_PROJECT": "stored-project", "GOOGLE_CLOUD_LOCATION": "us"}},
        env={FILE: "@call-adc", "GOOGLE_CLOUD_PROJECT": "call-project", "GOOGLE_CLOUD_LOCATION": "eu"})
    adc("adc-registered-legacy", registration=legacy)
    adc("adc-registered-project-legacy-location",
        registration={"project": "registered-project"} | legacy)
    adc("adc-registered-legacy-project-location",
        registration={"location": "global"} | legacy)
    adc("adc-registered-project-only", registration={"project": "registered-project"},
        env={"GOOGLE_CLOUD_LOCATION": "eu"})
    adc("adc-registered-location-only", registration={"location": "global"},
        stored={"env": {"GOOGLE_CLOUD_PROJECT": "stored-project"}})
    adc("adc-registered-location-legacy-env", registration={"location": "eu"},
        scope={"GCLOUD_PROJECT": "legacy-env-project", "GOOGLE_CLOUD_LOCATION": "us"})
    adc("adc-registered-no-ambient-scope", registration=registered, scope={}, piStoredScope=True)
    adc("adc-registered-full-model", registration=legacy, model=FULL_MODEL)
    adc("adc-registered-custom-full-model", registration=registered, model=FULL_MODEL,
        base="https://vertex-gateway.test/model/v1beta1/")
    adc("adc-registered-denied", registration=registered, model_error=True)
    case("express-registered", registration=registered, host={KEY: "host-express", FILE: "@absent"})
    case("express-registered-full-model", registration=registered, host={KEY: "host-express"},
         model=FULL_MODEL)
    return {"cases": cases, "hosts": HOSTS, "model": "gemini-2.5-flash", "maxTokens": 96}


def replay(args):
    output = args.output.resolve()
    output.mkdir()
    snapshot = args.snapshot.resolve(strict=True)
    manifest = output / "cases.json"
    specs = fixture()
    write(manifest, specs)
    baseline = freeze(snapshot)
    for package, names in {
        "@google/genai": ("dist/node/index.mjs",),
        "google-auth-library": (
            "build/src/auth/googleauth.js", "build/src/auth/oauth2client.js",
            "build/src/auth/jwtclient.js", "build/src/auth/refreshclient.js",
        ),
    }.items():
        root = snapshot.parent / "node_modules" / package
        baseline["dependencies"][package]["files"].update({name: file_hash(root / name) for name in names})
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True, stem="observe-vertex-credentials",
                            externs=frozenset({"opi_ai", "serde_json", "tokio", "tokio_util", "futures_util"}))
    ca, _ = create_certificate(output, HOSTS)
    command = ["node", "--experimental-import-meta-resolve", str(PI), str(snapshot), candidate["exe"],
               str(manifest), str(output)]
    rounds = []
    for index in range(1, args.rounds + 1):
        target = output / f"round-{index}.json"
        with target.open("xb") as stdout, target.with_suffix(".stderr").open("xb") as stderr:
            run = subprocess.run(command + [str(index)], cwd=REPO_ROOT, env=runtime_environment(),
                                 stdout=stdout, stderr=stderr, timeout=180)
        require(run.returncode, 0, f"loopback observer (see {target.with_suffix('.stderr')})")
        rounds.append({"trace": target.name, "sha256": file_hash(target)})
        print(f"round {index}: {len(specs['cases'])} Vertex cases", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged release consumer")
    sources = [PI, RUST, PI.parents[1] / "codex_connect_proxy.mjs", Path(__file__).resolve(),
               Path(__file__).with_name("compare_vertex_credentials.py"), manifest,
               ca, output / "fixture-cert.pem", REPO_ROOT / "Cargo.lock",
               *[REPO_ROOT / "crates/opi-ai/src" / name for name in (
                   "auth/builtin_vertex.rs", "auth/adc/native.rs", "auth/adc/external.rs", "api/vertex.rs",
                   "providers/vertex.rs", "models/auth_owner.rs")]]
    write(output / "report.json", {"baseline": baseline, "candidate": candidate, "command": command,
          "platform": platform.platform(), "rounds": rounds, "sources": {
              str(source): file_hash(source) for source in sources}})


if __name__ == "__main__":
    replay(arguments(__doc__))
