import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers import replay_mistral as replay


class MistralReplayTests(unittest.TestCase):
    def test_native_callback_fields_project_without_mutating_the_observation(self):
        callback = {"maxTokens": 4, "messages": [
            {"role": "assistant", "toolCalls": [{"id": "fixture01"}]},
            {"role": "tool", "toolCallId": "fixture01", "content": [{"type": "image_url", "imageUrl": "fixture"}]},
        ]}
        wire = replay.callback_wire(callback, chat=False)
        self.assertEqual(wire["max_tokens"], 4)
        self.assertEqual(wire["messages"][0]["tool_calls"][0]["id"], "fixture01")
        self.assertEqual(wire["messages"][1]["tool_call_id"], "fixture01")
        self.assertEqual(wire["messages"][1]["content"][0]["image_url"], "fixture")
        self.assertIn("toolCallId", callback["messages"][1])

    def test_eof_fixture_leaves_the_finish_event_unterminated(self):
        output, = replay.replies({"reply": "multiline-eof"}, "mistral-fixture")
        self.assertFalse(output.endswith(("\n", "\r")))
        tail = output.split("\r\n\r\n")[-1]
        data = "\n".join(line.removeprefix("data: ") for line in tail.splitlines() if line.startswith("data: "))
        self.assertEqual(json.loads(data)["choices"][0]["finish_reason"], "stop")

    def test_replay_id_projection_rejects_a_mismatched_tool_result(self):
        data = {"messages": [
            {"role": "system", "content": "Initial instructions\n\nRevised instructions"},
            {"role": "assistant", "tool_calls": [{"id": "fixture01"}, {"id": "fixture02"}]},
            {"role": "tool", "tool_call_id": "fixture02"},
            {"role": "tool", "tool_call_id": "fixture01"},
        ]}
        checks = replay.Checks()
        replay.wire_history(data, {"id": "fixture", "history": True}, "rust", checks)
        self.assertEqual([row["check"] for row in checks.differences], ["fixture rust paired result IDs"])

    def test_wrong_snapshot_fails_before_creating_output(self):
        with TemporaryDirectory() as directory:
            missing = Path(directory) / "snapshot"
            output = Path(directory) / "output"
            command = [
                sys.executable, "-B", replay.__file__, "--snapshot", str(missing),
                "--rust-executable", sys.executable, "--output", str(output),
            ]
            error = subprocess.run(command, capture_output=True, text=True, timeout=20)
            self.assertEqual(error.returncode, 2, error.stdout + error.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
