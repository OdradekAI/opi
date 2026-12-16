import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers import replay_pi_messages as replay


class PiMessagesReplayTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fixture = json.loads(replay.FIXTURE.read_text(encoding="utf-8"))

    def test_framing_fixture_uses_cr_bom_and_unterminated_multi_data_tail(self):
        frame, = replay.wire_body(self.fixture, {"reply": "framing"})
        self.assertTrue(frame.startswith("\ufeffdata: "))
        self.assertIn("\r\rdata: ", frame)
        self.assertFalse(frame.endswith(("\r", "\n")))
        text = frame.split("event: message\r\n", 1)[1]
        data = "\n".join(line.removeprefix("data: ") for line in text.splitlines())
        self.assertEqual(json.loads(data), replay.terminal(self.fixture))

    def test_history_payload_keeps_tool_removal_and_cost(self):
        history = replay.payload(self.fixture, {"history": True})["context"]["messages"]
        self.assertEqual([row["role"] for row in history], ["system", "user", "assistant", "toolResult", "system", "user"])
        self.assertEqual(history[2]["usage"]["cost"]["total"], self.fixture["usage"]["cost"]["total"])
        self.assertEqual(history[4]["toolsRemoved"], [{"name": "old"}])

    def test_wrong_snapshot_fails_before_creating_output(self):
        with TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            command = [sys.executable, "-B", replay.__file__, "--snapshot", directory,
                       "--rust-executable", sys.executable, "--output", str(output)]
            result = subprocess.run(command, capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
