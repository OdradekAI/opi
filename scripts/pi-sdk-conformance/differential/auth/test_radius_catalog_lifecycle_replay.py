import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_radius_catalog_lifecycle import validate_legacy, validate_overlap


def overlap(first, second, count=1, final="fresh", late=False):
    wire = [{"request": "refresh", "credential": "issued", "saved": ["seed"], "valid": True}]
    wire.extend({"request": "catalog", "credential": "rotated", "saved": ["seed"],
                 "bearer": "rotated", "valid": True} for _ in range(count))
    before = {"credential": "rotated", "saved": ["newer"]} if late else {"credential": "issued", "saved": ["seed"]}
    return {"wire": wire, "observed": {"outcomes": [first, second], "checkpoint": before,
            "final": {"credential": "rotated", "saved": [final]}, "restored": [final]}}


def legacy(imported=None, base=None, refresh=False):
    saved = ["fresh"] if refresh else imported
    wire = [{"request": "catalog", "credential": "issued", "bearer": "issued",
             "valid": True, "saved": imported}] if refresh else []
    return {"observed": {"after_import": imported, "base": base, "saved": saved,
                         "live": saved or [], "credential_unchanged": True}, "wire": wire}


class RadiusCatalogLifecycleReplay(unittest.TestCase):
    def setUp(self):
        self.overlap = [
            dict(case="cancel-response", pi=overlap("cancelled", "completed"), rust=overlap("cancelled", "published")),
            dict(case="replace-rotation", pi=overlap("completed", "completed"), rust=overlap("cancelled", "published")),
            dict(case="parallel-rotation", pi=overlap("completed", "completed", 2),
                 rust=overlap("published", "superseded", 2)),
            dict(case="late-catalog", pi=overlap("completed", "completed", 2, "stale", True),
                 rust=overlap("superseded", "published", 2, "newer", True)),
        ]
        self.legacy = [
            dict(case="legacy-missing-cache", pi=legacy(["legacy"], "GATEWAY/legacy/v1", True),
                 rust=legacy(["legacy"], "GATEWAY/legacy/v1", True)),
            dict(case="legacy-empty-cache", pi=legacy([]), rust=legacy([])),
            dict(case="legacy-invalid-rows", pi=legacy(), rust=legacy()),
            dict(case="legacy-wrong-origin", pi=legacy(["legacy"], "https://untrusted.invalid/legacy"), rust=legacy()),
        ]

    def test_rejects_duplicate_rotation_and_catalog_before_commit(self):
        rows = self.overlap
        validate_overlap(rows)
        wire = rows[2]["rust"]["wire"]
        wire.insert(1, copy.deepcopy(wire[0]))
        with self.assertRaisesRegex(ValueError, "rust parallel-rotation"):
            validate_overlap(rows)
        del wire[1]
        rows[0]["pi"]["wire"][1]["credential"] = "issued"
        with self.assertRaisesRegex(ValueError, "pi cancel-response"):
            validate_overlap(rows)

    def test_rejects_stale_rust_catalog_after_the_newer_commit(self):
        rows = self.overlap
        rows[-1]["rust"]["observed"]["final"]["saved"] = ["stale"]
        rows[-1]["rust"]["observed"]["restored"] = ["stale"]
        with self.assertRaisesRegex(ValueError, "rust late-catalog"):
            validate_overlap(rows)

    def test_rejects_a_missing_import_or_cross_origin_catalog(self):
        rows = self.legacy
        validate_legacy(rows)
        old = copy.deepcopy(rows)
        old[0]["rust"] = legacy(refresh=True)
        validate_legacy(old, pre_fix=True)
        with self.assertRaisesRegex(ValueError, "rust legacy-missing-cache"):
            validate_legacy(old)
        wire = rows[0]["rust"]["wire"][0]
        wire["saved"] = None
        with self.assertRaisesRegex(ValueError, "rust legacy-missing-cache"):
            validate_legacy(rows)
        wire["saved"] = ["legacy"]
        rows[-1]["rust"] = copy.deepcopy(rows[-1]["pi"])
        with self.assertRaisesRegex(ValueError, "rust legacy-wrong-origin"):
            validate_legacy(rows)


if __name__ == "__main__":
    unittest.main()
