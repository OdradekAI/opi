"""Replay each released OpenRouter image model through the SDK and the product."""

from __future__ import annotations

import argparse
from base64 import b64encode
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import platform
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from catalog.replay_product_images import (
    AI_DIST, API, CHAT_ONLY, DRIVER, HERE, INPUT, REMOTE, SHARED, SOURCES,
    USAGE, generate, listing, observe, product_library,
    require, verify_baseline, verify_results, verify_wire, write,
)


PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
GIF = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"
SVG = b64encode(b'<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1">'
                b'<rect width="1" height="1" fill="#207be2"/></svg>').decode("ascii")
REFERENCE = [INPUT[0], {"type": "image", "mimeType": "image/png", "data": PNG}, INPUT[2]]
TEXT = [INPUT[0], INPUT[2]]
BILL = USAGE | {"total_tokens": 9999, "cost": 123.45}
SDK_DIST = ("index.js", "models.js", "auth/credential-store.js")
SDK_SOURCES = ("packages/ai/src/index.ts", "packages/ai/src/auth/credential-store.ts",
               "packages/ai/src/types.ts", "packages/ai/test/openrouter-images.test.ts")


def model_turn(name, row, **changes):
    model = row["id"]
    if model.endswith("-vector"):
        mime, data = "image/svg+xml", SVG
    else:
        mime, data = "image/png", PNG
    output = ([{"type": "text", "text": "Image notes 蓝色"}] if "text" in row["output"] else []) + [
        {"type": "image", "mimeType": mime, "data": data},
        {"type": "image", "mimeType": "image/gif", "data": GIF},
    ]
    return generate(name, model, **({"input": REFERENCE if "image" in row["input"] else TEXT,
                                    "output": output, "usage": BILL} | changes))


def catalog_steps(builtin, entry):
    rows = list(builtin.values())
    product = entry == "product"
    steps = [listing("unconfigured", "hidden")]
    steps.extend(model_turn(f"m{i:02}-no-key", row, status=None, outcome="error")
                 for i, row in enumerate(rows, 1))
    steps.extend([
        generate("chat-only", CHAT_ONLY, status=None, outcome="selection"),
        generate("wrong-provider", provider="openai", status=None, outcome="selection"),
        generate("unknown-id", "unknown-image", status=None, outcome="selection"),
        listing("saved-account-a", "builtin", account="a"),
    ])
    if product:
        steps.append(listing("personalize-a", "public", action="refresh", key="a"))

    gated = set()
    for i, row in enumerate(rows, 1):
        prefix = f"m{i:02}"
        capabilities = (tuple(row["input"]), tuple(row["output"]))
        gate = "gated-body" if capabilities not in gated else ""
        gated.add(capabilities)
        text_only = "image" not in row["input"]
        steps.extend([
            model_turn(f"{prefix}-success", row, mode=gate),
            model_turn(f"{prefix}-rejected", row, status=400 if text_only else (400, 401, 429, 503)[i % 4],
                       input=REFERENCE, outcome="error"),
            model_turn(f"{prefix}-pre-cancel", row, status=None, mode="pre-cancel", outcome="aborted"),
            model_turn(f"{prefix}-cancel", row, mode="cancel-heads" if i % 4 == 0 else "cancel-body",
                       outcome="aborted"),
        ])
    steps.extend([
        listing("reopen-after-cancel", "public" if product else "builtin", action="reopen"),
        model_turn("reopen-same-key-first-call", builtin[SHARED]),
        listing("rotate-to-b", "pi-public" if product else "builtin", account="b"),
    ])
    if product:
        steps.append(listing("personalize-b", "public", action="refresh", key="b"))
    steps.append(listing("reopen-account-b", "public" if product else "builtin", action="reopen"))
    steps.extend(model_turn(f"m{i:02}-reopened", row, key="b") for i, row in enumerate(rows, 1))
    steps.append(listing("remove-account", "pi-public-hidden" if product else "hidden", account=None))
    return steps


def response_steps(builtin):
    row = builtin[SHARED]
    cases = (
        ("empty-body", 200, "error"), ("no-content", 204, "error"), ("bad-json", 200, "error"),
        ("missing-choices", 200, "error"), ("object-images", 200, "error"),
        ("null-image", 200, "error"), ("wrong-url-type", 200, "error"),
        ("string-images", 200, "stop"), ("empty-choices", 200, "stop"),
        ("control", 200, "stop"),
    )
    return [listing("saved-account-a", "builtin", account="a"), *(
        model_turn(mode, row, status=status, mode=mode, outcome=outcome) for mode, status, outcome in cases
    ), model_turn("plain-json", row, mode="plain-json", outcome="error", rust_outcome="stop")]


def verify(runtime, trace, steps, builtin, lookup):
    wire = verify_wire(runtime, trace, steps, builtin, permit_pi_body_timeout=True)
    results, failures = [], []
    for step, observed in zip(steps, trace["results"], strict=True):
        try:
            results.extend(verify_results(runtime, {**trace, "results": [observed]}, [step], builtin, lookup))
        except ValueError as error:
            failures.append({"step": step["name"], "detail": str(error)})
    return (wire, results), failures


def counts(trace):
    results = [row["output"] for row in trace["results"]]
    events = Counter(event[0] for result in results for event in result.get("events", []))
    methods = Counter(row["method"] for row in trace["requests"])
    return {
        "catalogViews": sum("known" in result for result in results),
        "knownRecordsChecked": sum(model is not None for result in results for model in result.get("known", [])),
        "get": methods["GET"], "post": methods["POST"], "payloadCallbacks": events["payload"],
        "responseCallbacks": events["response"], "resultEvents": events["result"],
        "selectionErrors": events["selection-error"],
        "heldSocketsClosed": sum(state == "disconnected" for _, state in trace["release"]),
        "heldSocketsEndedByPeer": sum(state == "peer-timeout-after-result" for _, state in trace["release"]),
        "gatedBodiesReleased": sum(state == "body-released-before-observer" for _, state in trace["release"]),
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--pi-archive", type=Path, required=True)
    parser.add_argument("--pi-install", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--side", choices=("pi", "rust"))
    parser.add_argument("--entry", choices=("sdk", "product"), action="append")
    parser.add_argument("--probe", choices=("catalog", "response"), action="append")
    args = parser.parse_args(argv)
    try:
        if args.rounds < 1:
            raise ValueError("--rounds must be positive")
        if args.side != "pi" and args.rust_executable is None:
            raise ValueError("--rust-executable is required for Rust replays")
        root = args.output.resolve()
        snapshot = args.snapshot.resolve()
        modules = (*AI_DIST, *SDK_DIST)
        baseline = verify_baseline(snapshot, (*SOURCES, *SDK_SOURCES), tuple(("ai", path) for path in modules))
        product, verified_files = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), snapshot)
        ai = product.with_name("pi-ai") / "dist"
        for path in modules:
            require(file_hash(ai / path), baseline["dist"][f"packages/ai/dist/{path}"], "product AI module")
        catalog_path = ai / "providers/data/openrouter.json"
        rows = json.loads(catalog_path.read_text(encoding="utf-8"))[API].values()
        builtin = {row["id"]: row for row in sorted(rows, key=lambda row: row["id"])}
        require((len(rows), len(builtin)), (74, 74), "unique published image records")
        lookup = [*builtin, REMOTE, CHAT_ONLY]
        driver = args.rust_executable.resolve(strict=True) if args.rust_executable else None
        root.mkdir()

        runs, differences, expected = [], [], {}
        entries = tuple(dict.fromkeys(args.entry or ("sdk", "product")))
        probes = tuple(dict.fromkeys(args.probe or ("catalog", "response")))
        for runtime in (args.side,) if args.side else ("pi", "rust"):
            for round_no in range(1, args.rounds + 1):
                for entry in entries:
                    for probe in probes:
                        steps = catalog_steps(builtin, entry) if probe == "catalog" else response_steps(builtin)
                        work = root / runtime / f"{round_no:02}-{entry}-{probe}"
                        command = (["node", str(HERE / "tools/catalog/observe_product_images.mjs"), str(product), str(work)]
                                   if runtime == "pi" else [str(driver), DRIVER, "--exact", "--ignored", "--nocapture"])
                        trace = observe(runtime, command, work, None, steps, None, None,
                                        entry=entry, lookup=lookup)
                        projection, errors = verify(runtime, trace, steps, builtin, lookup)
                        if not errors:
                            first = expected.setdefault((entry, probe), projection)
                            if first != projection:
                                errors = [{"detail": "normalized wire/results differ from the first valid round"}]
                        identity = {"runtime": runtime, "round": round_no, "entry": entry, "probe": probe}
                        differences.extend(identity | error for error in errors)
                        stats = counts(trace)
                        digest = sha256(json.dumps(projection, sort_keys=True, ensure_ascii=False).encode()).hexdigest()
                        runs.append(identity | {"counts": stats, "catalogs": trace["catalogs"],
                                                "projectionSha256": digest, "differences": len(errors)})
                        print(runtime, round_no, entry, probe, f"{stats['post']} POSTs, {len(errors)} differences", flush=True)
                        for error in errors:
                            print(error["detail"], file=sys.stderr, flush=True)
        write(root / "report.json", {
            "status": "differences" if differences else "matched",
            "baseline": baseline, "platform": platform.platform(), "verifiedProductFiles": verified_files,
            "openRouterImageCatalogSha256": file_hash(catalog_path), "models": builtin,
            "rustSha256": file_hash(driver) if driver else None, "rounds": args.rounds,
            "runs": runs, "differences": differences,
        })
        return 1 if differences else 0
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"OpenRouter image catalog replay failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
