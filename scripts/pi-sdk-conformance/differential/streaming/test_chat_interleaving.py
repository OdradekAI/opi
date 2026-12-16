from __future__ import annotations

import copy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR
from streaming.replay_chat_interleaving import check_current, compare, same_materials


class ChatInterleavingComparison(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        path = FIXTURE_DIR / "regressions" / "chat-interleaving.json"
        cls.record = json.loads(path.read_bytes())

    def setUp(self) -> None:
        self.pi, self.before, self.after = (
            copy.deepcopy(self.record[side])
            for side in ("pi", "opi_before", "opi_after")
        )

    def test_current_contract_keeps_preview_and_whitespace(self):
        chat = self.pi["chat"]
        current = copy.deepcopy(chat)
        for trace in current.values():
            trace["result"]["content"][1]["raw"] = '{"a":"BCDEF","n":2}'
        check_current(current, chat)
        with self.assertRaisesRegex(ValueError, "checkpoints"):
            check_current(self.after, chat)
        current["resumed_whitespace"]["chat_requests"][1]["messages"][1]["content"] = "ABCD"
        with self.assertRaisesRegex(ValueError, "chat_requests"):
            check_current(current, chat)

    def test_sealed_pair_requires_the_archived_mapper_only(self):
        before = dict.fromkeys(("repository", "snapshot", "runtime", "baseline", "inputs", "catalog",
                                "source_comparison", "inspection"))
        before["trees"] = {"crates/opi-ai/src": {"files": [{"path": "api/openai.rs", "sha256": "a"}]}}
        after = copy.deepcopy(before)
        files = after["trees"]["crates/opi-ai/src"]["files"]
        files[0]["sha256"] = "b"
        same_materials(before, after)
        files.append({"path": "api/openai_completions.rs", "sha256": "c"})
        with self.assertRaisesRegex(ValueError, "source drift"):
            same_materials(before, after)

    def test_frozen_pair_retains_finish_timing_and_preview_differences(self) -> None:
        result = compare(self.pi, self.before, self.after)
        self.assertEqual(result, self.record["comparison"])
        self.assertFalse(result["strict_alignment"])

    def test_regression_to_a_split_text_block_fails(self) -> None:
        self.after["resumed_text"] = self.before["resumed_text"]
        with self.assertRaisesRegex(ValueError, "text delta indexes"):
            compare(self.pi, self.before, self.after)

    def test_whitespace_loss_in_continuation_fails(self) -> None:
        self.after["resumed_whitespace"]["chat_requests"][1]["messages"][1]["content"] = "ABCD"
        with self.assertRaisesRegex(ValueError, "Chat request bodies differ"):
            compare(self.pi, self.before, self.after)

    def test_ignoring_held_finish_timing_fails(self) -> None:
        self.after["resumed_text"]["checkpoints"][6] = self.pi["chat"]["resumed_text"]["checkpoints"][6]
        with self.assertRaisesRegex(ValueError, "fixed Opi closes at real finish"):
            compare(self.pi, self.before, self.after)

    def test_preview_difference_must_remain_visible(self) -> None:
        trace = self.after["resumed_text"]
        event = next(event for event in trace["events"] if event["kind"] == "toolcall_delta")
        event["message"]["content"][1]["arguments"] = {}
        with self.assertRaisesRegex(ValueError, "incomplete argument previews"):
            compare(self.pi, self.before, self.after)

    def test_durable_replays_the_final_blocks_in_order(self) -> None:
        self.pi["durable"]["opi_after"]["replayed"].reverse()
        with self.assertRaisesRegex(ValueError, "Durable stored/replayed blocks"):
            compare(self.pi, self.before, self.after)


if __name__ == "__main__":
    unittest.main()
