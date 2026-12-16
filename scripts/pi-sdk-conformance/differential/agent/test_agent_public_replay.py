import copy
import io
import json
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from agent import replay_agent_history_options as history
from agent import replay_agent_partial_json as partial
from agent import replay_agent_public as public
from agent import replay_agent_tool_schema as tool_schema
from agent.replay_agent_public import ALPHA, BETA, CASES, compare, verify_declarations


class ReplaySelectionTests(unittest.TestCase):
    def list_cases(self, runner, *extra):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                [sys.executable, "-B", runner.__file__, "--list-cases", *extra],
                cwd=tmp, capture_output=True, text=True,
            )
            self.assertEqual(list(Path(tmp).iterdir()), [])
        self.assertEqual(result.returncode, 2 if extra else 0, result.stderr)
        if extra:
            self.assertIn("use --list-cases alone", result.stderr)
        return result.stdout.splitlines()

    def test_partial_list_groups_sdk_and_agent_in_selection_order(self):
        rows = partial.expand()["cases"]
        ids = [f"{row['label']}/{row['name']}" for row in rows]
        lines = self.list_cases(partial)
        self.assertEqual([line.split("\t")[0] for line in lines], list(dict.fromkeys(ids)))
        self.assertIn("openai-chat-sse/upper_partial_exponent\tSDK", lines)
        self.assertIn("openai-chat-sse/coercion\tAgent", lines)
        self.assertIn("openai-responses-sse/done-invalid\tSDK,Agent", lines)

    def test_tool_schema_list_includes_direct_sdk_case(self):
        lines = self.list_cases(tool_schema)
        self.assertEqual([line.split("\t")[0] for line in lines], [row["id"] for row in tool_schema.plan()])
        self.assertIn("openai-chat-sse/deny\tAgent", lines)
        self.assertIn("bedrock-converse-stream/native-tool-choice-none\tSDK", lines)

    def test_listing_rejects_execution_arguments(self):
        for runner, options in (
            (partial, ["--event-cost"]), (tool_schema, ["--select", "deny"]),
            (partial, ["--case", "openai-chat-sse/coercion"]),
            (tool_schema, ["--source-build", "build", "cargo.jsonl", "output"]),
        ):
            with self.subTest(runner=runner.__name__, options=options):
                self.assertEqual(self.list_cases(runner, *options), [])

    def test_strict_rejection_control_needs_only_the_selected_case(self):
        name = "openai-chat-sse/strict-bare-const-require"
        case = next(row for row in tool_schema.plan() if row["id"] == name)
        rejected = {"wire": [], "upgrades": [], "observed": {"failure": True, "trace": []}}
        rows = [{"id": name, "pi": rejected, "rust": copy.deepcopy(rejected)}]
        self.assertEqual(tool_schema.compare([case], rows)["defects"], [])
        self.assertEqual(tool_schema.verify_mutations([case], rows),
                         ["missing scenario", "rust model request count"])

    def test_unsupported_or_ambiguous_selections_fail_before_observation(self):
        public_args = ["--test-binary", "candidate", "--output", "unused"]
        for main, args in (
            (public.main, [*public_args, "--source-build", "build", "--case", "proxy-custom"]),
            (public.main, [*public_args, "--snapshot", "release", "--before", "--case", "pending-and-continue"]),
            (public.main, [*public_args, "--snapshot", "release", "--case", "dynamic", "--case", "dynamic"]),
            (public.main, [*public_args, "--snapshot", "release", "--before", "--observe-only"]),
            (history.main, ["log", "out"]),
            (history.main, ["--snapshot", "release", "another", "log", "out"]),
            (history.main, ["--source-build", "build", "log", "out"]),
            (history.main, ["--snapshot", "release", "log", "out", "--parallel-only"]),
            (history.main, ["--source-build", "build", "--snapshot", "release", "log", "out"]),
            (history.main, ["build", "log", "out", "--parallel-only", "--case", "parallel-chat"]),
            (history.main, ["--snapshot", "release", "--case", "parallel-chat", "log", "out", "--repeat", "1"]),
        ):
            with self.subTest(args=args), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                main(args)
            self.assertEqual(error.exception.code, 2)

    def test_parallel_case_uses_the_selected_material(self):
        for target, verifier in (
            (["--source-build", ".", "--case", "parallel-chat"], "verify_build"),
            (["--snapshot", ".", "--case", "parallel-chat"], "verify_baseline"),
            ([".", "--parallel-only"], "verify_build"),
            (["."], "verify_baseline"),
        ):
            with (self.subTest(target=target), patch.object(history, verifier, side_effect=ValueError("selected")),
                  self.assertRaisesRegex(ValueError, "selected")):
                history.main([*target, "log", "out"])

    def test_missing_parallel_observation_cannot_produce_a_verdict(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            with (patch.object(history, "verify_build", return_value={"version": "3.4.5"}),
                  patch.object(history, "build_probe", return_value={"exe": __file__}),
                  patch.object(history, "observe", return_value={"observed": {"rows": []}}),
                  self.assertRaisesRegex(ValueError, "observed cases")):
                history.main(["--source-build", tmp, "--case", "parallel-chat", __file__, str(output)])
            self.assertFalse((output / "verification.json").exists())

    def test_observe_only_captures_one_case_without_a_verdict(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            with (patch.object(public, "verify_build", return_value={"version": "3.4.5"}),
                  patch.object(public, "execute", return_value={}) as execute,
                  patch.object(public, "compare") as compare_pair,
                  patch.object(public, "verify_declarations") as declarations,
                  redirect_stdout(io.StringIO())):
                public.main(["--source-build", tmp, "--case", "dynamic", "--observe-only", "--rounds", "1",
                             "--test-binary", __file__, "--output", str(output)])
            self.assertEqual(execute.call_count, 2)
            compare_pair.assert_not_called()
            declarations.assert_not_called()
            report = json.loads((output / "report.json").read_bytes())
            self.assertEqual(report["mode"], "observe-only")
            self.assertEqual(list(report["rounds"][0]), ["dynamic"])
            self.assertFalse((output / "verification.json").exists())


class AgentComparisonTests(unittest.TestCase):
    def setUp(self):
        case = patch.dict(CASES, {"fixture": {"steps": [{}]}})
        case.start()
        self.addCleanup(case.stop)
        system = {
            "role": "system", "content": "", "timestamp": 0,
            "toolsAdded": [{"name": "lookup", "description": "Look up", "parameters": {}}],
        }
        reply = {
            "role": "assistant", "api": "Exact/β", "model": "fixture", "provider": "fixture",
            "stopReason": "stop", "content": [{"type": "text", "text": "reply"}],
        }
        self.pi = {
            "trace": {"initial": [], "rounds": [{
                "events": [
                    {"type": "message_start", "message": system},
                    {"type": "message_end", "message": system},
                    {"type": "message_end", "message": reply},
                ],
                "history": [system, reply], "failed": False,
            }]},
            "requests": [{
                "method": "POST", "path": "/api/stream", "bearer": True,
                "body": {"context": {"messages": [system.copy()]}, "model": {"api": reply["api"]}},
            }],
            "observed": ["start", "text_start", "text_delta", "text_end"],
        }
        self.rust = copy.deepcopy(self.pi)
        compare("fixture", self.pi, self.rust)

    def test_rejects_reordered_declaration_events(self):
        self.rust["trace"]["rounds"][0]["events"].reverse()
        with self.assertRaisesRegex(ValueError, "events"):
            compare("fixture", self.pi, self.rust)

    def test_rejects_omitted_tool_declarations_on_the_wire(self):
        del self.rust["requests"][0]["body"]["context"]["messages"][0]["toolsAdded"]
        with self.assertRaisesRegex(ValueError, "request bodies"):
            compare("fixture", self.pi, self.rust)

    def test_shared_omission_or_stale_replacement_cannot_pass_by_agreement(self):
        history = [
            {"toolsAdded": [ALPHA]},
            {"toolsAdded": [BETA], "toolsRemoved": [{"name": "alpha"}]},
            {"toolsAdded": [{"name": "beta", "description": "Revised beta"}], "toolsRemoved": [{"name": "beta"}]},
            {"toolsRemoved": [{"name": "beta"}]},
        ]
        requests = [{"body": {"context": {"messages": history[:count]}}} for count in range(1, 5)]
        pair = {side: {"requests": requests} for side in ("pi", "rust")}
        verify_declarations("pending-and-continue", pair)
        history[2]["toolsAdded"] = [BETA]
        with self.assertRaisesRegex(ValueError, "POST 3 tool changes"):
            verify_declarations("pending-and-continue", pair)
        history[0].clear()
        with self.assertRaisesRegex(ValueError, "POST 1 tool changes"):
            verify_declarations("pending-and-continue", pair)

    def test_rejects_case_folded_custom_api_in_history(self):
        self.rust["trace"]["rounds"][0]["history"][1] = {
            **self.rust["trace"]["rounds"][0]["history"][1], "api": {"Custom": "exact/β"},
        }
        with self.assertRaisesRegex(ValueError, "history"):
            compare("fixture", self.pi, self.rust)

    def test_rejects_case_folded_custom_api_in_request(self):
        self.rust["requests"][0]["body"]["model"]["api"] = "exact/β"
        with self.assertRaisesRegex(ValueError, "request bodies"):
            compare("fixture", self.pi, self.rust)


if __name__ == "__main__":
    unittest.main()
