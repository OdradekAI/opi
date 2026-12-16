from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.compare_standalone_oauth import DEVICE_TURN, RESULT, compare, grade_device, grade_openrouter, reference_programs
from auth.replay_standalone_oauth import (
    ACCESS, DEVICE, DEVICE_CHAT, DEVICE_PROMPT, KIMI_CLIENT_ID, KIMI_MODEL, KIMI_USER_FLOW, OAUTH_REGISTRARS, POLL, POLL_CODE,
)


def cancelled_listener():
    return {"nativeRequestCount": 0, "wire": [], "strayCallback": 404, "portClosed": True,
            "loginExit": 1, "callback": None, "released": [], "reopened": None,
            "connects": [], "closedTunnels": []}


def denied_device():
    def form(path, status, body):
        return {"path": path, "method": "POST", "status": status, "hold": None, "body": body,
                "headers": {"content-type": "application/x-www-form-urlencoded", "accept": "application/json"}}

    old = ACCESS + "-prior"
    return {
        "wire": [
            form(DEVICE, 200, {"client_id": [KIMI_CLIENT_ID]}),
            form(POLL, 400, {"client_id": [KIMI_CLIENT_ID], "device_code": [POLL_CODE],
                             "grant_type": [KIMI_USER_FLOW]}),
            {"path": DEVICE_CHAT, "method": "POST", "status": 200, "hold": None,
             "headers": {"authorization": "Bearer " + old}, "body": {
                 "model": KIMI_MODEL, "stream": True, "max_completion_tokens": 32768,
                 "messages": [{"role": "system", "content": "Fixture"}, {"role": "user", "content": DEVICE_PROMPT}],
             }},
        ],
        "logins": [{"exit": 1, "success": False, "denied": True, "cancel_reported": False,
                    "prior_file": True, "result_file": True}],
        "released": [], "connects": [], "closedTunnels": [],
        "model": {"credential": old, "events": DEVICE_TURN["rust"].copy(), "result": deepcopy(RESULT)},
    }


class StandaloneOAuthReplayTest(unittest.TestCase):
    def test_cancelled_listener_releases_without_writing_or_exchanging(self):
        self.assertEqual(grade_openrouter("cancel-listener", "pi", cancelled_listener(), "1.6.1")["requests"], 0)
        for field, change in (("portClosed", False), ("strayCallback", 200), ("loginExit", 0)):
            with self.subTest(field=field):
                observed = cancelled_listener() | {field: change}
                with self.assertRaises(ValueError):
                    grade_openrouter("cancel-listener", "pi", observed, "1.6.1")

    def test_denied_device_can_reopen_using_the_earlier_credential(self):
        result = grade_device("device-denied", "rust", denied_device(), "Windows", "1.6.1")
        self.assertEqual(result["firstTurn"], RESULT)

    def test_denied_device_cannot_use_an_uncommitted_token(self):
        observation = denied_device()
        observation["wire"][-1]["headers"]["authorization"] = f"Bearer {ACCESS}"
        with self.assertRaisesRegex(ValueError, "committed device account"):
            grade_device("device-denied", "rust", observation, "Linux", "1.6.1")

    def test_denied_device_rejects_extra_poll(self):
        observation = denied_device()
        observation["wire"].insert(2, observation["wire"][1])
        with self.assertRaisesRegex(ValueError, "poll statuses"):
            grade_device("device-denied", "rust", observation, "Linux", "1.6.1")

    def test_reordered_terminal_and_summary_are_rejected(self):
        observation = denied_device()
        observation["model"]["events"][-2:] = ["session_summary", "AgentEnd"]
        with self.assertRaisesRegex(ValueError, "event order"):
            grade_device("device-denied", "rust", observation, "Linux", "1.6.1")

    def test_reference_programs_require_matching_hosts(self):
        cli = {"platform": "Linux-6.6-x86_64", "piRelease": {"binarySha256": "a" * 64}, "rustAfterSha256": "b" * 64}
        product = {"platform": "Linux", "rust": {"rpc": "c" * 64, "tty": "d" * 64}}
        self.assertEqual(reference_programs(cli, product), {"pi": "a" * 64, "product": "b" * 64, **product["rust"]})
        with self.assertRaisesRegex(ValueError, "invalid reference digest"):
            reference_programs(dict(cli, rustAfterSha256=""), product)
        product["platform"] = "Windows"
        with self.assertRaisesRegex(ValueError, "reference platform"):
            reference_programs(cli, product)

        with self.assertRaisesRegex(ValueError, "supported reference platform"):
            reference_programs(dict(cli, platform="Darwin-24"), dict(product, platform="Darwin"))

    def test_oauth_run_must_use_the_referenced_pi_binary(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cli, product = root / "cli.json", root / "product.json"
            cli.write_text(json.dumps({"platform": "Windows-11", "piRelease": {"binarySha256": "a" * 64},
                                       "rustAfterSha256": "b" * 64}), encoding="utf-8")
            product.write_text(json.dumps({"platform": "Windows", "rust": {"rpc": "c" * 64, "tty": "d" * 64}}),
                               encoding="utf-8")
            run = root / "base-bare-1"
            run.mkdir()
            report = {"platform": "Windows", "layout": "bare", "pi": {"sha256": "e" * 64},
                      "cli": {"version": "0.0.0", "recognized_noninteractive": dict.fromkeys(OAUTH_REGISTRARS, 1)}}
            (run / "report.json").write_text(json.dumps(report), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "reference Pi artifact"):
                compare(root, 3, cli, product)

    def test_cli_rejects_two_rounds_without_creating_a_verdict(self):
        with tempfile.TemporaryDirectory() as directory:
            script = Path(__file__).with_name("compare_standalone_oauth.py")
            output = Path(directory) / "verdict.json"
            completed = subprocess.run(
                [sys.executable, "-B", str(script), "--input", directory, "--rounds", "2",
                 "--cli-report", "missing", "--product-report", "missing", "--output", str(output)],
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(completed.returncode, 2)
            self.assertIn("minimum independent baseline and paired rounds", completed.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
