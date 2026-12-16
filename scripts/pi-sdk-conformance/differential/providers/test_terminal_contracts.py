"""Exercise the live protocol comparators on reduced, paired regression traces."""

import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from copy import deepcopy
from pathlib import Path
from unittest.mock import patch

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers import compare_anthropic_repeated_message_stop as anthropic_repeated_message_stop
from providers import compare_bedrock_repeated_metadata as bedrock_repeated_metadata
from providers import compare_gemini_repeated_finish as gemini_repeated_finish
from providers import compare_mistral_repeated_finish as mistral_repeated_finish
from providers import compare_openai_chat_response_observer as openai_chat_response_observer
from providers import compare_openai_choice_usage as openai_choice_usage
from providers import compare_pi_messages_terminal as pi_messages_terminal
from providers import compare_responses_repeated_terminal as responses_repeated_terminal
from common import FIXTURE_DIR, REPO_ROOT


REGRESSION_REVISION = "f9a26365568127461c47a07a37dcb42c140a3ac5"
CASES = (
    (anthropic_repeated_message_stop, "anthropic-repeated-message-stop.json"),
    (bedrock_repeated_metadata, "bedrock-repeated-metadata.json"),
    (gemini_repeated_finish, "gemini-repeated-finish.json"),
    (mistral_repeated_finish, "mistral-repeated-finish.json"),
    (openai_chat_response_observer, "openai-chat-response-observer.json"),
    (openai_choice_usage, "openai-choice-usage.json"),
    (pi_messages_terminal, "pi-messages-terminal.json"),
    (responses_repeated_terminal, "responses-repeated-terminal.json"),
)


def load(name):
    pair = json.loads((FIXTURE_DIR / "regressions" / name).read_bytes())
    if pair["origin"]["pi_revision"] != REGRESSION_REVISION:
        raise ValueError(f"unexpected Pi revision for {name}")
    fixture = json.loads((REPO_ROOT / "crates/opi-ai/tests/data" / name).read_bytes())
    return fixture, pair["pi"], pair["rust"]


class TerminalContracts(unittest.TestCase):
    def test_chat_observer_requires_an_explicit_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "unexpected.json"
            result = subprocess.run([sys.executable, openai_chat_response_observer.__file__,
                                     "--rust-exe", sys.executable, "--output", str(output)],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 2)
            self.assertIn("--snapshot", result.stderr)
            self.assertFalse(output.exists())

    def test_live_reports_identify_imports_without_borrowing_the_fixture_revision(self):
        for comparator, name in CASES:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                package = root / "packages/ai"
                package.mkdir(parents=True)
                (package / "package.json").write_text('{"name":"@earendil-works/pi-ai","version":"9.8.7"}')
                sources = getattr(comparator, "PI_SOURCES", ("packages/ai/src/api/openai-completions.ts",))
                for item in (*sources, *comparator.PI_ENTRIES):
                    (root / item).parent.mkdir(parents=True, exist_ok=True)
                    (root / item).write_bytes(b"fixture")
                output = root / "result.json"
                observer = comparator is openai_chat_response_observer
                args = [comparator.__file__, "--snapshot", tmp, "--output", str(output)]
                args += (["--rust-exe", sys.executable] if observer else [
                    "--repo", str(REPO_ROOT), "--rust-executable", sys.executable,
                    "--fixture", str(REPO_ROOT / "crates/opi-ai/tests/data" / name),
                ])
                _, pi, rust = load(name)

                def run(command, **kwargs):
                    row = pi if command[0] == "node" else rust
                    return subprocess.CompletedProcess(command, 0, json.dumps(row).encode(), b"")

                with (patch("common.subprocess.run", side_effect=run) as calls,
                      patch.object(sys, "argv", args), redirect_stdout(io.StringIO())):
                    comparator.main()
                self.assertEqual(calls.call_count, 6)
                report = json.loads(output.read_bytes())
                self.assertIsNone(report["pi_revision" if observer else "revision"])
                self.assertEqual(report["pi_runtime"]["version"], "9.8.7")
                self.assertEqual(set(report["pi_runtime"]["entries"]), set(comparator.PI_ENTRIES))

                def drift(command, **kwargs):
                    (root / comparator.PI_ENTRIES[0]).write_bytes(b"changed during replay")
                    return run(command, **kwargs)

                rejected = root / "drift.json"
                args[args.index("--output") + 1] = str(rejected)
                with (patch("common.subprocess.run", side_effect=drift), patch.object(sys, "argv", args),
                      self.assertRaisesRegex(ValueError, "runtime changed")):
                    comparator.main()
                self.assertFalse(rejected.exists())

    def test_missing_or_ambiguous_observation_is_not_a_pass(self):
        from common import run_trace

        for stdout in (b"running 0 tests", b"{}\n{}"):
            result = subprocess.CompletedProcess([], 0, stdout, b"")
            with patch("common.subprocess.run", return_value=result), self.assertRaisesRegex(ValueError, "one JSON"):
                run_trace(["observer"], REPO_ROOT)

    def test_captured_pairs_and_independent_controls(self):
        for comparator, name in CASES:
            with self.subTest(name=name):
                fixture, pi, rust = load(name)
                comparator.compare_traces(fixture, pi, rust)
                for side in (pi, rust):
                    changed = deepcopy(side)
                    if comparator is openai_chat_response_observer:
                        changed["first"]["event_types"] = ["done"]
                    elif comparator is openai_choice_usage:
                        changed["usage"]["output"] += 1
                    else:
                        row = changed["cases"][0] if "cases" in changed else changed
                        row["done_count"] += 1
                    with self.assertRaises(ValueError):
                        if side is pi:
                            comparator.compare_traces(fixture, changed, rust)
                        else:
                            comparator.compare_traces(fixture, pi, changed)

    def test_lost_tail_event_is_detected(self):
        for comparator, name in CASES:
            fixture, pi, rust = load(name)
            row = pi["cases"][0] if "cases" in pi else pi
            if "provider_events" in row:
                with self.subTest(name=name):
                    row["provider_events"].pop()
                    with self.assertRaises(ValueError):
                        comparator.compare_traces(fixture, pi, rust)

    def test_mistral_start_difference_is_observed(self):
        _, pi, rust = load("mistral-repeated-finish.json")
        self.assertEqual(len(mistral_repeated_finish.start_differences(pi, rust)), 1)
        self.assertEqual(mistral_repeated_finish.start_differences(pi, pi), [])

    def test_responses_keeps_observer_scope_explicit(self):
        _, pi, rust = load("responses-repeated-terminal.json")
        self.assertIn("provider_events", pi)
        self.assertNotIn("provider_events", rust)

    def test_choice_usage_and_bedrock_metadata(self):
        _, pi, _ = load("openai-choice-usage.json")
        self.assertEqual(pi["usage"], {"input": 25, "output": 20, "cache_read": 75, "cache_write": 0, "total": 120})
        _, pi, _ = load("bedrock-repeated-metadata.json")
        self.assertEqual(pi["usage"], {"input": 12, "output": 7, "cache_read": 3})
        self.assertEqual(pi["raw_stop"], "end_turn")


if __name__ == "__main__":
    unittest.main()
