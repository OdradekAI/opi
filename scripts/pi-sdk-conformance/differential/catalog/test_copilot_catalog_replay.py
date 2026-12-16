"""Comparator regressions for the controlled Copilot account replay."""

import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_copilot_catalog import canonical_step, compare_case, pem_fixture, TLS_FIXTURES, wire_contract


class CopilotCatalogReplayTests(unittest.TestCase):
    def test_legacy_and_explicit_empty_are_distinct(self):
        step = {
            "op": "observe", "source": "oauth", "chat": ["gpt-6-luna"], "classifiers": [],
            "combined": ["chat:gpt-6-luna"], "direct": [True, True],
            "stored": {"classifiers": [], "chat": ["gpt-6-luna"], "expires": 1_900_000_000},
        }
        trace = {
            "steps": [step, {"op": "reopen"}, step], "wire": [], "upstreamUrls": [],
            "serverErrors": [], "catalogsPending": 0,
        }
        case = {"name": "stored-empty", "pi": trace, "rust": copy.deepcopy(trace)}
        compare_case(case, [])
        case["rust"]["steps"][0]["stored"]["classifiers"] = None
        with self.assertRaisesRegex(ValueError, "persisted classifiers"):
            compare_case(case, [])

    def test_expiry_measurement_checks_the_runtime_specific_value(self):
        step = {
            "op": "observe", "chat": [], "combined": [], "classifiers": [],
            "stored": {"expires": 1_999_999_700},
        }
        self.assertEqual(canonical_step(step, "pi")["stored"]["expires"], 2_000_000_000)
        with self.assertRaisesRegex(ValueError, "service expiry"):
            canonical_step(step, "rust")

    def test_classifier_failure_requires_error_and_typed_rust_cause(self):
        step = {"op": "classify", "terminal": "error", "typedError": True, "error": "controlled refusal"}
        self.assertTrue(canonical_step(step, "rust")["error"])
        with self.assertRaisesRegex(ValueError, "typed failure"):
            canonical_step(step, "pi")
        with self.assertRaisesRegex(ValueError, "public failure"):
            canonical_step({**step, "error": None}, "rust")

    def test_wire_comparison_preserves_policy_headers_and_json_body(self):
        request = {
            "role": "account-a", "method": "POST", "path": "/models/gpt-6-luna/policy", "status": 200,
            "headers": {"accept": "*/*", "openai-intent": "chat-policy", "content-type": "application/json"},
            "body": '{"state":"enabled"}',
        }
        self.assertEqual(wire_contract(request)[2], {"state": "enabled"})
        self.assertNotEqual(wire_contract(request),
                            wire_contract({**request, "headers": {**request["headers"], "accept": "application/json"}}))

    def test_only_expected_certificate_constants_are_extracted(self):
        source = TLS_FIXTURES.read_text(encoding="utf-8")
        self.assertTrue(pem_fixture(source, "CERT_SERVER_RSA").startswith("-----BEGIN CERTIFICATE-----"))
        with self.assertRaisesRegex(ValueError, "missing synthetic TLS fixture"):
            pem_fixture(source, "DOES_NOT_EXIST")


if __name__ == "__main__":
    unittest.main()
