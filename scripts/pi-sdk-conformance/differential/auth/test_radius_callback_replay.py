import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_radius_callback import TEST, observe_log


class RadiusCallbackReplay(unittest.TestCase):
    def setUp(self):
        wire = [{"method": "GET", "path": "/v1/oauth", "valid": True},
                {"method": "POST", "path": "/v1/oauth/token", "valid": True}] * 2
        failure = {"outcome": "rejected", "status": 502, "held": True,
                   "success_page": False, "page_detail": False, "error_detail": False}
        success = failure | {"outcome": "ok", "status": 200, "success_page": True}
        self.trace = {"rust": [failure, success],
                      "pi": [failure | {"page_detail": True, "error_detail": True}, success.copy()],
                      "rust_wire": wire[:], "pi_wire": wire[:]}

    def log(self):
        return (f"test {TEST} ... RADIUS_CALLBACK_PAIR {json.dumps(self.trace)}\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 23 filtered out;\n")

    def test_rejects_callback_sent_before_exchange(self):
        observe_log(self.log(), False)
        self.trace["rust"][1]["held"] = False
        with self.assertRaisesRegex(ValueError, "rust browser outcome"):
            observe_log(self.log(), False)

    def test_rejects_extra_token_request(self):
        self.trace["pi_wire"].append(self.trace["pi_wire"][-1])
        with self.assertRaisesRegex(ValueError, "pi actual gateway requests"):
            observe_log(self.log(), False)

    def test_rejects_zero_executed_tests(self):
        with self.assertRaisesRegex(ValueError, "executed test count"):
            observe_log(self.log().replace("1 passed", "0 passed"), False)


if __name__ == "__main__":
    unittest.main()
