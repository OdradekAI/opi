"""Check that the registration replay rejects incomplete or altered traces."""

from copy import deepcopy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from hosts.replay_lazy_bedrock_oauth import BEDROCK_CASES, OAUTH_CASES, TEST, expected_wire, observe_log


def log(trace, *, pre_fix=False, executed=True):
    summary = ("FAILED. 0 passed; 1 failed; 0 ignored;" if pre_fix else
               f"ok. {int(executed)} passed; 0 failed; 0 ignored;")
    return f"test {TEST} ... LAZY_REGISTRATION_PAIR {json.dumps(trace)}\ntest result: {summary}\n"


class LazyRegistrationReplay(unittest.TestCase):
    def setUp(self):
        events = ["start", "text_start", "text_delta", "text_end", "done"]
        bedrock = [
            {"case": case, "stop": stop, "text": "Hello" if stop == "stop" else "",
             "statuses": statuses, "events": events.copy() if stop == "stop" else ["error"],
             "body_detail": case == "first-503"}
            for case, stop, statuses in zip(
                BEDROCK_CASES, ("aborted", "error", "stop", "aborted", "stop", "stop"),
                ([], [503], [200], [], [200], [200]), strict=True,
            )
        ]
        oauth = [
            {"case": case, "outcome": outcome, "stored": stored, "prompts": int(case in OAUTH_CASES[1:4]),
             "devices": int(case == "device-login"), "body_detail": case == "first-discovery-failure"}
            for case, outcome, stored in zip(
                OAUTH_CASES, ("aborted", "error", "aborted", "ok", "ok", "ok"),
                ("empty", "empty", "empty", "login", "rotated", "rotated"), strict=True,
            )
        ]
        empty = {"sdks": [], "bedrock": 0, "oauth": []}
        pi = {
            "bedrock": bedrock, "oauth": oauth,
            "imports": {"beforeRegistration": empty, "afterRegistration": empty,
                        "final": {"sdks": ["@aws-sdk/client-bedrock-runtime"], "bedrock": 1,
                                  "oauth": ["radius", "meta"]}},
            "loader": {"bedrockCalls": 2, "bedrockPendingAfterAbort": True, "bedrockAfterRelease": "aborted",
                       "oauthResolutionFailures": 1, "oauthSameWrapper": "error", "oauthFreshWrapper": "ok"},
        }
        rust = {key: deepcopy(pi[key]) for key in ("bedrock", "oauth")}
        for row in rust["bedrock"] + rust["oauth"]:
            row["body_detail"] = False
        rust["wire"] = expected_wire(False)
        self.trace = {"pi": pi, "rust": rust, "pi_wire": expected_wire(False)}

    def test_accepts_matched_and_exact_pre_fix_traces(self):
        self.assertEqual(observe_log(log(self.trace), False), self.trace)
        rust = self.trace["rust"]
        rust["wire"] = expected_wire(True)
        rust["oauth"][0]["prompts"] = 1
        rust["oauth"][2]["outcome"] = "error"
        self.assertEqual(observe_log(log(self.trace, pre_fix=True), True), self.trace)
        with self.assertRaisesRegex(ValueError, "Rust actual requests"):
            observe_log(log(self.trace), False)

    def test_rejects_zero_execution(self):
        with self.assertRaisesRegex(ValueError, "executed test count"):
            observe_log(log(self.trace, executed=False), False)

    def test_rejects_reordered_stream_events(self):
        self.trace["rust"]["bedrock"][2]["events"][1:3] = ["text_delta", "text_start"]
        with self.assertRaisesRegex(ValueError, "Bedrock|bedrock recover"):
            observe_log(log(self.trace), False)

    def test_rejects_extra_model_attempt(self):
        self.trace["rust"]["wire"].insert(1, self.trace["rust"]["wire"][0].copy())
        with self.assertRaisesRegex(ValueError, "Rust actual requests"):
            observe_log(log(self.trace), False)

    def test_rejects_loss_of_redaction(self):
        self.trace["rust"]["oauth"][1]["body_detail"] = True
        with self.assertRaisesRegex(ValueError, "oauth first-discovery-failure"):
            observe_log(log(self.trace), False)


if __name__ == "__main__":
    unittest.main()
