"""Negative controls for the standalone CLI grading rules."""

import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from sdk.compare_full_pi_cli import RUST_PREFIX, check_listing, compare_case, observe
from sdk.replay_full_pi_cli import CASES_BY_ID


class FullPiCliReplayTest(unittest.TestCase):
    def test_missing_auth_requires_typed_exit_and_zero_wire(self):
        case = CASES_BY_ID["missing-auth"]
        sequence = RUST_PREFIX + ["AgentEnd", "session_summary", "CredentialNeeded"]
        stdout = "\n".join(json.dumps({"type": kind}) for kind in sequence) + "\n"
        trace = {"case": case.id, "exit": 3, "wire": [], "stdout": stdout, "stderr": "credential needed"}
        self.assertEqual(observe("rust", case, trace)["events"]["sequence"], sequence)
        with self.assertRaisesRegex(ValueError, "/missing-auth exit"):
            observe("rust", case, trace | {"exit": 4})
        with self.assertRaisesRegex(ValueError, "missing-credential phase"):
            observe("rust", case, trace | {"stdout": stdout.replace('{"type": "AgentEnd"}\n', "")})
        with self.assertRaisesRegex(ValueError, "request count"):
            observe("rust", case, trace | {"wire": [{"method": "POST"}]})

    def test_model_identity_is_checked_alongside_row_count(self):
        case = CASES_BY_ID["list-sigv4"]
        p = {"wire": None, "models": {"amazon-bedrock": {"expected": "columns"}}}
        r = {"wire": None, "models": {"amazon-bedrock": {"replacement": "display name"}}}
        compare_case(case, p, p)
        with self.assertRaisesRegex(ValueError, "Bedrock model ids"):
            compare_case(case, p, r)
        trace = {"stdout": "amazon-bedrock duplicate columns\namazon-bedrock duplicate columns\n"}
        with self.assertRaisesRegex(ValueError, "duplicate amazon-bedrock/duplicate"):
            check_listing("pi", case, trace, case.id)

    def test_comparison_keeps_wire_and_terminal_values(self):
        case = CASES_BY_ID["bare-anthropic-key"]
        event = {"text": "Hello", "tokens": [10, 5, 0, 0], "reason": "stop", "responseId": "msg_fixture", "cost": 0.000035}
        view = {"wire": {"path": "/v1/messages?beta=true", "cap": 64000}, "events": event}
        compare_case(case, view, view)
        with self.assertRaisesRegex(ValueError, "wire contract"):
            compare_case(case, view, view | {"wire": view["wire"] | {"cap": 8192}})
        with self.assertRaisesRegex(ValueError, "terminal tokens"):
            compare_case(case, view, view | {"events": event | {"tokens": [0, 5, 0, 0]}})


if __name__ == "__main__":
    unittest.main()
