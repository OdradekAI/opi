"""Targeted checks for S04/S05 admission and lifetime accounting."""

from copy import deepcopy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.replay_transport_soak import SIDES, check_local, load_inputs, local_plan, plan


def alive_resources(side, count):
    resources = {
        "fd": 9, "sockets": 0, "threads": 2, "live": {},
        "witnesses": {"request_callbacks": count},
    }
    if side == "pi":
        resources.update(listeners=0, pending={}, gc_passes=4)
    else:
        resources.update(tasks=0, tcp_sockets=0)
    return resources


class TransportSoakAdmission(unittest.TestCase):
    def setUp(self):
        self.policy, self.routes = load_inputs()

    def test_fixed_matrix_exercises_every_cell(self):
        rows = list(plan(self.policy, short=False))
        cells = {}
        keys = set()
        for phase, row in rows:
            self.assertNotIn(row["key_prefix"], keys)
            keys.add(row["key_prefix"])
            if phase == "soak":
                cell = row["mode"], row["concurrency"]
                cells[cell] = cells.get(cell, 0) + row["count"]
                self.assertFalse(row["replay"])
        self.assertEqual(len(cells), 15)
        self.assertEqual(set(cells.values()), {10_000})
        self.assertEqual(len(rows), 196)
        self.assertTrue(self.routes["bedrock-http2"]["http2"])

    def test_local_schedule_has_independent_supplemental_work(self):
        rows = list(local_plan(self.policy, short=False))
        self.assertEqual(sum(row["count"] for phase, row in rows if phase == "registrations"), 10_000)
        self.assertEqual(sum(row["count"] for phase, row in rows if phase == "deferred"), 10_000)
        self.assertEqual(sum(row["count"] for phase, row in rows if phase == "soak"), 150_000)

    def test_unread_accepts_zero_queue_reads_and_rejects_events(self):
        row = {
            "phase": "soak",
            "command": {"mode": "unread", "count": 1, "concurrency": 1, "replay": False},
        }
        for side in SIDES:
            row[side] = {"client": {
                "count": 1, "peak": 1, "resources": alive_resources(side, 1),
                "sample": {"trace": [], "delivered": "abandoned", "callbacks": 1},
            }}
        check_local(row, {}, self.policy)
        read = deepcopy(row)
        read["pi"]["client"]["sample"]["trace"] = ["start"]
        with self.assertRaisesRegex(ValueError, "unread Faux delivery"):
            check_local(read, {}, self.policy)

    def test_deferred_admission_distinguishes_held_jobs_and_leaks(self):
        row = {"phase": "deferred", "command": {"count": 4}}
        for side, held in (("pi", [1, 1, 1, 1]), ("rust", [0, 1, 0, 0])):
            row[side] = {"client": {
                "count": 4, "held": held, "factory_runs": 1, "resources": alive_resources(side, 4),
            }}
        check_local(row, {}, self.policy)
        pending = deepcopy(row)
        pending["rust"]["client"]["held"][0] = 1
        with self.assertRaisesRegex(ValueError, "pending value"):
            check_local(pending, {}, self.policy)
        row["pi"]["client"]["resources"]["live"] = {"request_callbacks": 1}
        with self.assertRaisesRegex(ValueError, "live request objects"):
            check_local(row, {}, self.policy)


if __name__ == "__main__":
    unittest.main()
