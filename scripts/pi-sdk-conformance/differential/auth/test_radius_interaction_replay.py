import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_radius_interaction import TESTS, read_observation, validate_endpoint_rows, validate_expiry_rows


class RadiusInteractionReplay(unittest.TestCase):
    def test_rejects_no_exact_test_execution(self):
        test, marker = TESTS["endpoint"]
        log = (f"test {test} ... {marker} {json.dumps([])}\n"
               "test result: ok. 0 passed; 0 failed; 0 ignored; 26 filtered out;\n")
        with self.assertRaisesRegex(ValueError, "executed named test count"):
            read_observation(log, test, marker, False)

    def test_rejects_unexpected_endpoint_side_effect(self):
        rows = []
        for browser in (True, False):
            for label in ("non-http", "relative", "normalized"):
                aligned = label == "normalized"
                state = {"presented": aligned, "normalized": aligned,
                         "pkce_query": True if browser and aligned else None}
                rows.append({"mode": "browser" if browser else "device-code", "case": label,
                             "pi": state, "rust": state.copy(),
                             "wire": [{"method": "GET" if browser else "POST", "valid": True,
                                       "path": "/v1/oauth" if browser else "/v1/oauth/device"}]})
        validate_endpoint_rows(rows, False)
        rows[0]["wire"].append({"method": "POST", "path": "/v1/oauth/token", "valid": True})
        with self.assertRaisesRegex(ValueError, "only the initial gateway request"):
            validate_endpoint_rows(rows, False)

    def test_checks_effective_minimum_and_one_refresh(self):
        rows = []
        for label, issued, rotated, minimum, outcomes in (
            ("reuse", 390, 900, None, ["issued"] * 2),
            ("near-expiry", 330, 900, None, ["rotated"] * 2),
            ("short-refresh", 330, 30, None, ["rotated"]),
            ("explicit-minimum", 390, 430, 400, ["too-short"]),
            ("expired-refresh", 120, -1, None, ["rotated"]),
        ):
            stored = "issued" if label == "reuse" else "rotated"
            pi = {"issued_expiry": "margin", "outcomes": outcomes,
                  "stored": stored, "stored_expiry": "margin"}
            rust = pi | {"issued_expiry": "service", "stored_expiry": "service"}
            if label == "expired-refresh":
                rust["outcomes"] = ["expired"]
            wire = ["device-start", "device-exchange"] + (["refresh"] if stored == "rotated" else [])
            rows.append({"case": label, "issued_ttl": issued, "refresh_ttl": rotated, "minimum": minimum,
                         "pi": pi, "rust": rust, "pi_wire": wire, "rust_wire": wire.copy()})
        validate_expiry_rows(rows, False)
        rows[3]["rust"]["outcomes"] = ["rotated"]
        with self.assertRaisesRegex(ValueError, "rust explicit-minimum result"):
            validate_expiry_rows(rows, False)
        rows[3]["rust"]["outcomes"] = ["too-short"]
        rows[1]["rust_wire"].append("refresh")
        with self.assertRaisesRegex(ValueError, "rust near-expiry actual gateway requests"):
            validate_expiry_rows(rows, False)


if __name__ == "__main__":
    unittest.main()
