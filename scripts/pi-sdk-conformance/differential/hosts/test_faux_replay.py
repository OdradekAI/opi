import copy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from hosts.replay_faux import comparable_reply, compare_events
from streaming.replay_overflow import Checks


def event(kind, delta, text):
    return [kind, 0, delta, {"content": [{"type": "text", "text": text}]}]


class FauxReplayTests(unittest.TestCase):
    def test_deferred_pre_cancel_requires_the_routed_api(self):
        reply = {"api": "generated", "error": "cancelled", "usage": [0, 0, 0, 0, None]}
        for case in ("submit-pre-cancel", "local-cancel"):
            with self.subTest(case=case):
                check = Checks()
                comparable_reply(check, reply, case, "rust", case)
                self.assertFalse(check.differences)
                comparable_reply(check, {**reply, "api": "Anthropic"}, case, "rust", case)
                self.assertEqual([rule["check"] for rule in check.differences], [case + " setup API identity"])

    def test_pi_buffered_alias_does_not_hide_incorrect_rust_snapshot(self):
        pi = [event("text_start", None, "hello"), event("text_delta", "hell", "hello"),
              event("text_delta", "o", "hello")]
        rust = [event("text_start", None, ""), event("text_delta", "hell", "hell"),
                event("text_delta", "o", "hello")]
        check = Checks()
        compare_events(check, pi, rust, "sample", "sample")
        self.assertFalse(check.differences)
        broken = copy.deepcopy(rust)
        broken[1][3]["content"][0]["text"] = "hello"
        compare_events(check, pi, broken, "sample", "sample")
        self.assertEqual([failure["check"] for failure in check.differences],
                         ["sample event 1 event-time Rust snapshot"])

    def test_invalid_pin_exits_before_creating_output(self):
        cli = Path(__file__).with_name("replay_faux.py")
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "out"
            result = subprocess.run(
                [sys.executable, "-B", str(cli), "--snapshot", str(Path(tmp) / "wrong"),
                 "--rust-executable", sys.executable, "--output", str(output)],
                capture_output=True, text=True, timeout=15, check=False,
            )
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn("snapshot directory", result.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
