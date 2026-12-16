import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming.replay_overflow import Checks
from performance.replay_session_retention import compare_steps, compare_wire, plan


class RetentionComparisonTests(unittest.TestCase):
    def test_plan_has_unique_action_keys(self):
        keys = [step["key"] for step in plan()]
        self.assertEqual(len(keys), len(set(keys)))

    def test_checks_actual_delta_and_reuse(self):
        steps = [
            {"key": "pool-fill-95", "sdk": "codex", "op": "call", "session": "pool-fill-95", "turn": 1},
            {"key": "pool-hot", "sdk": "codex", "op": "call", "session": "pool-fill-95", "turn": 2},
        ]
        trace = [(step["key"], {
            "events": ["start", "done"], "text": "", "id": f"resp_ws_{step['turn']}",
            "input": 2, "output": 1, "read": 0, "write": 0, "faux": False,
        }) for step in steps]
        wire = [
            ["ws", "pool-fill-95", 1, {"input": ["turn-1"], "previous": None, "store": False}],
            ["ws", "pool-fill-95", 1, {"input": ["turn-2"], "previous": "resp_ws_1", "store": False}],
        ]
        check = Checks()
        compare_steps(check, steps, trace, wire, False)
        self.assertEqual(check.differences, [])

        wire[1][2] = 2
        wire[1][-1]["previous"] = None
        compare_steps(check, steps, trace, wire, False)
        self.assertEqual([diff["check"] for diff in check.differences],
                         ["pool-hot full or continuation payload", "pool-hot actual socket reuse"])

    def test_connection_without_close_fails_even_with_request(self):
        check = Checks()
        compare_wire(check, [
            ["open", "pool-test", 1],
            ["ws", "pool-test", 1, {"input": ["turn-1"], "previous": None, "store": False}],
        ], True)
        self.assertIn("every opened socket confirmed closed", [diff["check"] for diff in check.differences])


if __name__ == "__main__":
    unittest.main()
