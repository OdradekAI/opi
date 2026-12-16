"""Selection and evidence boundaries for Agent context and overflow replays."""

from copy import deepcopy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from agent import compare_agent_context_overflow as compare
from agent import replay_agent_context_overflow as replay


class AgentContextOverflowTests(unittest.TestCase):
    def setUp(self):
        self.source, self.estimates, self.diagnosis = [
            json.loads(path.read_bytes()) for path in (replay.FIXTURE, replay.context.FIXTURE, replay.overflow.FIXTURE)
        ]

    def select(self, *names):
        return replay.select_cases(self.source, self.estimates, self.diagnosis, names)

    def test_each_case_can_select_its_own_inputs(self):
        for case in self.source["anchors"] + self.source["recovery"]:
            with self.subTest(case=case["id"]):
                agent, context, overflow = self.select(case["id"])
                self.assertEqual([row["id"] for row in agent["cases"]], [case["id"]])
                self.assertEqual(set(context["histories"]), {"compacted", case.get("history", "exhausted")})
                self.assertIn("tail", context["messages"])
                self.assertEqual([row["id"] for row in overflow["wire"]],
                                 [case["wire"]] if "wire" in case else [])
                direct = "wire" not in case and case.get("direct", True)
                self.assertEqual([row["id"] for row in context["wire"]], [case["id"]] if direct else [])
                self.assertEqual(overflow["diagnostics"], [])

    def test_fixture_order_and_shared_wire(self):
        agent, _, overflow = self.select("chat-explicit-repeated", "chat-explicit-restart")
        self.assertEqual([row["id"] for row in agent["cases"]], ["chat-explicit-restart", "chat-explicit-repeated"])
        self.assertEqual([row["id"] for row in overflow["wire"]], ["chat-400-code"])
        self.assertEqual(list(overflow["routes"]), ["chat"])

    def test_invalid_selection_and_duplicate_inputs(self):
        for names in ((), ("unknown",), ("chat-image-override",) * 2):
            with self.subTest(names=names), self.assertRaises(ValueError):
                self.select(*names)
        self.source["anchors"].append(self.source["anchors"][0])
        with self.assertRaisesRegex(ValueError, "unique"):
            self.select("chat-image-override")

    def test_missing_inputs_do_not_silently_shrink_coverage(self):
        self.estimates["wire"] = []
        with self.assertRaisesRegex(ValueError, "estimator input"):
            self.select("chat-image-override")
        self.diagnosis["wire"] = []
        with self.assertRaisesRegex(ValueError, "overflow inputs"):
            self.select("chat-explicit-restart")
        del self.estimates["messages"]["tail"]
        with self.assertRaisesRegex(KeyError, "tail"):
            self.select("chat-system-invalidates")

    def test_reordered_observations_and_requests_are_detected(self):
        cases = {"cases": [{"id": "a"}, {"id": "b"}]}
        pi = {"observed": {"rows": cases["cases"]}, "posts": cases["cases"], "closed": {}}
        for key, label in (("rows", "rust Agent cases"), ("posts", "rust case order on the wire")):
            with self.subTest(key=key):
                rust = deepcopy(pi)
                owner = rust["observed"] if key == "rows" else rust
                owner[key] = owner[key][::-1]
                checks = compare.replay_agent(cases, {"pi": pi, "rust": rust}, {})
                self.assertEqual([diff["check"] for diff in checks.differences], [label])

    def test_verification_requires_all_selected_pairs(self):
        cases, context, overflow = self.select("chat-explicit-restart")
        pair = {"pi": {}, "rust": {}}
        for partial in ({}, {"overflow": {"pi": {}}}):
            with self.subTest(partial=partial), self.assertRaisesRegex(ValueError, "incomplete"):
                compare.verify(cases, context, overflow, [{"context": pair, "agent": pair, **partial}], selected=True)


if __name__ == "__main__":
    unittest.main()
