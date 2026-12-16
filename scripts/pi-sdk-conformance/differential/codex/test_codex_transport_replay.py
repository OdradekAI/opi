import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codex.replay_codex_transport import SUCCESS_RAW, body, cases, check_call, compare_proxy


class CodexTransportChecks(unittest.TestCase):
    def setUp(self):
        self.scenario = "reuse-auto"
        self.spec = cases("rust")[self.scenario]["follow"]
        session = "reuse-auto-target"
        self.row = {
            "requests": [{"step": "follow", "kind": "create", "connection": 1,
                          "body": {"type": "response.create", **body(session, self.spec.input, "resp_warm")}}],
            "result": {"events": ["start", "text_start", "text_delta", "text_end", "done"],
                       "payloads": [body(session, self.spec.input)],
                       "callbacks": ["payload", *(f"raw:{event}" for event in SUCCESS_RAW)],
                       "stop": "stop", "cancelled": False, "responseId": "resp_follow",
                       "usage": [5, 3, 0, 8], "text": "Hello from SSE", "error": None},
        }

    def mismatches(self, row):
        issues = []

        def check(actual, expected, label):
            if actual != expected:
                issues.append(label)

        check_call(check, self.scenario, "follow", row, self.spec, "rust")
        return issues

    def test_expected_delta_and_sequence(self):
        self.assertEqual(self.mismatches(self.row), [])

    def test_extra_create_is_detected_even_if_the_result_matches(self):
        self.row["requests"].append(copy.deepcopy(self.row["requests"][0]))
        self.assertEqual(self.mismatches(self.row), ["route order"])

    def test_stale_continuation_and_duplicate_start_are_detected(self):
        self.row["requests"][0]["body"]["previous_response_id"] = "stale"
        self.row["result"]["events"].insert(1, "start")
        self.assertEqual(self.mismatches(self.row), ["WS body", "public event order"])

    def test_proxy_must_receive_connect_without_origin_credentials_and_release_it(self):
        endpoint = "127.0.0.1:50001"
        tunnel = {"authority": endpoint, "status": 200, "closed": True, "originCredentialsAtProxy": False}
        step = {"requests": [{"kind": "upgrade", "headers": {"host": endpoint}}],
                "connects": [{"authority": endpoint, "status": 200}]}
        trace = {"connection": {"rust": {"calls": {"first": step}, "tunnels": [tunnel]}}}
        self.assertEqual(compare_proxy(trace), [])
        tunnel["originCredentialsAtProxy"] = True
        self.assertEqual(len(compare_proxy(trace)), 1)
        tunnel["originCredentialsAtProxy"] = False
        tunnel["closed"] = False
        self.assertEqual(len(compare_proxy(trace)), 1)
        tunnel["closed"] = True
        step["connects"] = []
        self.assertEqual(len(compare_proxy(trace)), 1)


if __name__ == "__main__":
    unittest.main()
