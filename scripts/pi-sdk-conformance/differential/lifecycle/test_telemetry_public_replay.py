import subprocess
import sys
import unittest
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lifecycle.replay_telemetry_public import compare_exports, compare_query, compare_render, verify_clock


class TelemetryPublicReplayTests(unittest.TestCase):
    def test_shared_incorrect_render_does_not_pass(self):
        data = {"empty": "", "round": "round (-0.002ms)", "order": "", "forest": "", "host_values": ""}
        with self.assertRaisesRegex(ValueError, "Pi render round"):
            compare_render(data, data)

    def test_wrong_cursor_boundary_does_not_pass(self):
        valid = {
            "default_length": 20, "pages_cover_all": True, "ordered": True, "cursor_shape": True,
            "cursor_roundtrip": True, "pages_after_default": 2, "cursor_bounds": [1, 0],
            "zero_empty": [0, False],
        }
        with self.assertRaisesRegex(ValueError, "Rust queries"):
            compare_query(
                valid | {"zero_matched": "TypeError", "invalid_cursor": ["SyntaxError", 0]},
                valid | {"zero_matched": [0, False], "invalid_cursor": [True, True], "cursor_bounds": [0, 1]},
            )

    def test_unflushed_span_must_not_be_visible(self):
        unflushed = {
            "fault": "none", "outcome": "passed",
            "order": ["flush:begin", "flush:commit", "flush:begin", "flush:unchanged", "close:begin", "release"],
            "before_commit": [{"name": "success", "status": "ok", "events": []}],
            "committed": [{"name": "success", "status": "ok", "events": []}], "causes": [],
        }
        with self.assertRaisesRegex(ValueError, "file export none"):
            compare_exports([unflushed, {"fault": "flush"}, {"fault": "close"}, {"fault": "both"}], [])

    def test_relative_event_cannot_follow_span_end(self):
        with self.assertRaisesRegex(ValueError, "relative event time"):
            verify_clock({
                "before": 100_000, "after": 100_005, "start": 100_001, "end": 100_004,
                "anchoredBefore": 100_000, "anchoredAfter": 100_005, "event": 5, "interval": 100_000,
            }, "Rust")

    def test_cli_rejects_fewer_than_three_rounds(self):
        from lifecycle.replay_telemetry_public import __file__ as runner

        result = subprocess.run([
            sys.executable, "-B", runner, "--profile", "core", "--snapshot", "unused",
            "--cargo-json", "unused", "--output", "unused", "--rounds", "2",
        ], capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("--rounds must be >= 3", result.stderr)


if __name__ == "__main__":
    unittest.main()
