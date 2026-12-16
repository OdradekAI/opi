import copy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_radius_catalog_auth import EXCHANGE, TESTS, catalog, expected, validate_commit, validate_threshold
from auth.replay_radius_interaction import read_observation


class RadiusCatalogAuthReplay(unittest.TestCase):
    def test_requires_the_exact_test_to_run(self):
        test, marker = TESTS["commit"]
        log = (f"test {test} ... {marker} {json.dumps([])}\n"
               "test result: ok. 0 passed; 0 failed; 0 ignored; 11 filtered out;\n")
        with self.assertRaisesRegex(ValueError, "executed named test count"):
            read_observation(log, test, marker, False)

    def test_detects_an_extra_rotation_with_a_still_usable_credential(self):
        rows = []
        for label, credential, wire in (
            ("fresh", "issued", [catalog("issued")]),
            ("inside-chat-window", "issued", [catalog("issued")]),
            ("inside-radius-margin", "rotated", [EXCHANGE, catalog("rotated")]),
            ("expired", "rotated", [EXCHANGE, catalog("rotated")]),
        ):
            result = expected("published", credential, ["fresh"], wire)
            rows.append({"case": label, "pi": result, "rust": copy.deepcopy(result)})
        validate_threshold(rows, False)
        rows[1]["rust"] = expected("published", "rotated", ["fresh"], [EXCHANGE, catalog("rotated")])
        with self.assertRaisesRegex(ValueError, "rust inside-chat-window"):
            validate_threshold(rows, False)
        validate_threshold(rows, True)

    def test_rejects_a_catalog_request_before_persistence_or_after_cancellation(self):
        rotate = [EXCHANGE]
        fetched = [EXCHANGE, catalog("rotated")]
        seed, fresh = ["seed"], ["fresh"]
        outcomes = {
            "held-commit": expected("published", "rotated", fresh, fetched, held=True),
            "cancel-before-entry": expected("cancelled", "issued", [], [], saved=seed, reads=False),
            "cancel-pending-commit": expected("cancelled", "rotated", seed, rotate, held=True),
            "exchange-failed": expected("exchange-error", "issued", seed, rotate),
            "write-failed": expected("write-error", "issued", seed, rotate),
            "catalog-failed": expected("catalog-error", "rotated", seed, fetched),
            "short-rotation": expected("published", "rotated", fresh, fetched),
            "expired-rotation": expected("expired-access", "rotated", seed, rotate),
            "offline-restore": expected("offline", "issued", seed, [], reads=False),
        }
        rows = [
            {"case": label, "pi": copy.deepcopy(result), "rust": copy.deepcopy(result)}
            for label, result in outcomes.items()
        ]
        rows[-2]["pi"] = expected("published", "rotated", fresh, fetched)
        rows[-1]["pi"] = expected("offline", "issued", seed, [])
        validate_commit(rows)

        early = copy.deepcopy(rows)
        early[0]["rust"]["wire"][1]["durable"] = "issued"
        with self.assertRaisesRegex(ValueError, "Rust held-commit"):
            validate_commit(early)
        rows[2]["rust"]["wire"].append(catalog("rotated"))
        with self.assertRaisesRegex(ValueError, "Rust cancel-pending-commit"):
            validate_commit(rows)


if __name__ == "__main__":
    unittest.main()
