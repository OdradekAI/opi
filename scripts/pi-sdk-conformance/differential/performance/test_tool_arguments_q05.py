import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.measure_tool_arguments_q05 import FIXTURE, argument_text, check_call, grade, validate_interleaved_trace


class ToolArgumentsQ05Tests(unittest.TestCase):
    def setUp(self):
        self.policy = json.loads(FIXTURE.read_text(encoding="utf-8"))
        self.scoring = self.policy["scoring"]
        self.scoring.update(paired_batches=2, bootstrap_resamples=20)

    def rows(self, small, large):
        return [
            {"batch": index, "order": order,
             "pi": [{"bytes": small}, {"bytes": large}], "rust": [{"bytes": small}, {"bytes": large}]}
            for index, order in enumerate((["pi", "rust"], ["rust", "pi"]))
        ]

    def test_original_json_sizes_and_32_character_boundaries(self):
        raw = argument_text(self.policy)
        self.assertEqual([len(text) % 32 for text in raw], [5, 18])
        self.assertEqual([len(json.loads(text)["content"]) for text in raw], [25_000, 250_000])

    def test_strict_allocation_limits(self):
        large = self.policy["samples"][1]["json_bytes"] * self.scoring["max_large_json_exclusive"]
        small = large // self.scoring["max_large_small_exclusive"]
        for runtime in ("pi", "rust"):
            bound = grade(self.rows(small, large), self.policy)[runtime]
            self.assertFalse(bound["large_small_pass"])
            self.assertFalse(bound["large_json_pass"])
            good = grade(self.rows(small + 1, large - 1), self.policy)[runtime]
            self.assertTrue(good["large_small_pass"])
            self.assertTrue(good["large_json_pass"])

    def test_rejects_missing_pair_and_repeated_batch_order(self):
        rows = self.rows(10, 100)
        with self.assertRaisesRegex(ValueError, "complete scored batches"):
            grade(rows[:1], self.policy)
        rows[1]["order"] = rows[0]["order"]
        with self.assertRaisesRegex(ValueError, "alternating runtime order"):
            grade(rows, self.policy)

    def test_collection_traffic_counts_as_allocated_and_all_events_must_be_consumed(self):
        sample = self.policy["samples"][0]
        call = {"deltas": sample["deltas"], "event_count": sample["deltas"] + 4,
                "trace": None, "bytes": 300, "net": 100, "collected": 200, "collections": 1}
        check_call(call, "faux", "pi", sample, True)
        with self.assertRaisesRegex(ValueError, "V8 allocation accounting"):
            check_call({**call, "bytes": 100}, "faux", "pi", sample, True)
        with self.assertRaisesRegex(ValueError, "all start, block and terminal events"):
            check_call({**call, "event_count": call["event_count"] - 1}, "faux", "pi", sample, True)

    def test_preview_observation_requires_every_tool_and_exact_raw_prefix_lengths(self):
        sample = {"chars": 8, "deltas": 4, "interleaved": True, "read_previews": True,
                  "materialized_rust_units": 72}
        call = {"deltas": 4, "event_count": 10, "trace": None, "bytes": 100,
                "view": {"tools": 8, "units": 72}}
        check_call(call, "azure-responses-sse", "rust", sample, True)
        for view, error in (({"tools": 4, "units": 72}, "both arguments read"),
                            ({"tools": 8, "units": 71}, "event-time raw prefixes")):
            with self.assertRaisesRegex(ValueError, error):
                check_call({**call, "view": view}, "azure-responses-sse", "rust", sample, True)

    def test_mixed_trace_checks_escaped_payload_and_closing_delta(self):
        function = ["call_1|fc_1", "write", {"path": "x", "content": ""}]
        grammar = ["call_2|ctc_2", "write_grammar", {"source": "line\n"}]
        raw = '{"path":"x","content":""}'
        preview = {"args": grammar[2]}
        events = [["start"], ["tool_call_start", 0, "call_1", "write"],
                  ["tool_call_start", 1, "call_2", "write_grammar"],
                  ["tool_call_delta", 0, raw], ["tool_call_delta", 1, '{"source":"line\\n'],
                  ["tool_call_delta", 1, '"}'], ["tool_call_end", 1, grammar],
                  ["tool_call_end", 0, function], ["done", "tool_use"]]
        trace = {"events": events, "previews": [[2, preview], [3, preview]], "retained": preview,
                 "result": {"provider": "azure", "model": "fixture", "reason": "tool_use",
                            "content": [["tool", function], ["tool", grammar]]}}
        route = {"provider": "azure", "model": "fixture"}
        texts = [raw, '{"source":"line\\n"}']
        validate_interleaved_trace({"trace": trace}, texts, 32, route, "rust", mixed=True)
        del events[5]
        with self.assertRaisesRegex(ValueError, "ordered interleaved events"):
            validate_interleaved_trace({"trace": trace}, texts, 32, route, "rust", mixed=True)


if __name__ == "__main__":
    unittest.main()
