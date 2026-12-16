"""Tests for the S04/S05 evidence checker."""

from copy import deepcopy
import json
import subprocess
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.replay_resource_soak import POLICY, RUNTIMES, check_pair, expected_summary, planned


class ResourceSoakTests(unittest.TestCase):
    def test_soak_help_does_not_require_posix_signals(self):
        for name in ("replay_resource_soak.py", "replay_transport_soak.py"):
            with self.subTest(script=name):
                result = subprocess.run(
                    [sys.executable, str(Path(__file__).with_name(name)), "--help"],
                    capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--regrade", result.stdout)

    def setUp(self):
        self.policy = json.loads(POLICY.read_text(encoding="utf-8"))
        self.command = {"mode": "cancel", "count": 1, "replay": False, "concurrency": 1}
        self.baseline = {
            "pi": {"fd": 21, "sockets": 0, "live": {}, "listeners": 0, "pending": {}, "gc_passes": 4},
            "rust": {"fd": 9, "sockets": 3, "tcp_sockets": 0, "live": {}, "tasks": 0},
        }
        self.row = {"command": self.command}
        for runtime in RUNTIMES:
            self.row[runtime] = {
                "client": {"count": 1, "peak": 1, "witnesses": {"request_callbacks": 1, "stream": 1},
                           "sample": expected_summary(self.command, self.policy, runtime),
                           "resources": deepcopy(self.baseline[runtime])},
                "peer": {"requests": 1, "exact_keys": True, "released": 1, "open": 0,
                         "sockets": 0, "faults": [], "interrupted": 1, "peak": 1,
                         "wire": {"session": "cancel/0"}},
            }

    def test_plan_runs_ten_thousand_for_every_concurrency_and_scenario(self):
        rows = list(planned(self.policy, False, [], 32))
        soak = [command for phase, command in rows if phase == "soak"]
        pairs = {(command["mode"], command["concurrency"]) for command in soak}
        self.assertEqual(len(pairs), 15)
        self.assertEqual(len(soak), len({command["key_prefix"] for command in soak}))
        for mode, concurrency in pairs:
            cell = [command for command in soak if (command["mode"], command["concurrency"]) == (mode, concurrency)]
            self.assertEqual(sum(command["count"] for command in cell), 10_000)
            self.assertTrue(all(not command["replay"] for command in cell))

    def test_accepts_distinct_error_delivery_and_runtime_descriptors(self):
        check_pair(self.row, self.baseline, self.policy)

    def test_rejects_unreleased_objects_and_missing_transport_events(self):
        for runtime, block, field, value in (
            ("pi", "resources", "live", {"tool_snapshot": 1}),
            ("pi", "resources", "listeners", 1),
            ("rust", "resources", "tasks", 1),
            ("rust", "resources", "tcp_sockets", 1),
            ("rust", "resources", "fd", 10),
            ("rust", "sample", "raw", 0),
        ):
            with self.subTest(runtime=runtime, field=field):
                row = deepcopy(self.row)
                row[runtime]["client"][block][field] = value
                with self.assertRaises(ValueError):
                    check_pair(row, self.baseline, self.policy)

    def test_rejects_duplicate_session_and_outstanding_peer(self):
        for field, value in (("exact_keys", False), ("released", 0), ("sockets", 1), ("interrupted", 0)):
            with self.subTest(field=field):
                row = deepcopy(self.row)
                row["pi"]["peer"][field] = value
                with self.assertRaises(ValueError):
                    check_pair(row, self.baseline, self.policy)


if __name__ == "__main__":
    unittest.main()
