"""Exercise archive runners with controlled Cargo output and real extracted-source checks."""

import hashlib
import io
import json
from contextlib import redirect_stdout
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from packages import run_anthropic_nested_package as nested
from packages import run_provider_contract_package as provider


# Scenario, packaged fixture, expected Cargo targets and passing test counts.
CASES = (
    ("anthropic_nested", "anthropic-usage-updates", {"anthropic_usage_updates": 5, "anthropic_nested_usage": 1}),
    ("anthropic_repeated_message_stop", "anthropic-repeated-message-stop", {"anthropic_repeated_message_stop": 1}),
    ("bedrock_pending_metadata", "bedrock-repeated-metadata", {"bedrock_pending_metadata": 1}),
    ("gemini_repeated_finish", "gemini-repeated-finish", {"gemini_repeated_finish": 1}),
    ("mistral_repeated_finish", "mistral-repeated-finish", {"mistral_repeated_finish": 1}),
    ("openai_chat_response_observer", "openai-chat-response-observer", {"openai_chat_response_observer": 1}),
    ("openai_choice_usage", "openai-choice-usage", {"openai_choice_usage": 3}),
    ("pi_messages_terminal", "pi-messages-terminal", {"pi_messages_terminal": 2}),
    ("responses_repeated_terminal", "responses-repeated-terminal", {"responses_repeated_terminal": 1}),
)


class PackagedContracts(unittest.TestCase):
    def run_case(self, case, fault=None):
        name, fixture, targets = case
        runner = nested if name == "anthropic_nested" else provider
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            scratch, output = root / "scratch", root / "result.json"
            package = root / "archive"
            paths = [f"tests/{target}.rs" for target in targets] + [f"tests/data/{fixture}.json"]
            (package / "tests/data").mkdir(parents=True)
            hashes = {}
            for path in paths:
                source = runner.REPO / "crates/opi-ai" / path
                shutil.copyfile(source, package / path)
                hashes[path] = hashlib.sha256(source.read_bytes()).hexdigest()
            if fault == "source":
                (package / paths[-1]).write_bytes(b"changed")
            telemetry = root / "telemetry"
            telemetry.mkdir()
            (telemetry / "Cargo.toml").write_text('[package]\nversion="0.0.9"\n', encoding="utf-8")
            candidate = Mock(package=telemetry)
            candidate.command.side_effect = lambda command: command
            candidate.verify_graph.return_value = "telemetry"
            executed = []

            def run(command, **kwargs):
                defaults = "caller-defaults" in command
                stdout = ""
                if command[1] == "metadata":
                    sdk_features = ["builtins"]
                    if defaults != (fault == "profile"):
                        sdk_features.append("telemetry-tracing")
                    tracing = ["tracing"] if defaults != (fault == "telemetry") else []
                    stdout = json.dumps({
                        "packages": [
                            {"name": "opi-ai", "id": "sdk", "manifest_path": str(package / "Cargo.toml"), "version": "0.0.9"},
                            {"name": "opi-telemetry"}, {"name": "opi-anthropic-consumer"},
                        ],
                        "resolve": {"nodes": [{"id": "sdk", "features": sdk_features},
                                              {"id": "telemetry", "features": tracing}]},
                    })
                elif command[1] == "test":
                    target = command[command.index("--test") + 1]
                    executed.append((defaults, target))
                    count = targets[target]
                    if fault == target:
                        count = 0
                    elif target == "anthropic_usage_updates":
                        stdout = "".join(f"test {test} ... ok\n" for test in sorted(runner.EXPECTED_TESTS))
                    stdout += f"test result: ok. {count} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;\n"
                return subprocess.CompletedProcess(command, 0, stdout.encode(), b"")

            args = [runner.__file__, "--scratch", str(scratch), "--evidence-output", str(output),
                    "--target-dir", str(root / "target")]
            if runner is provider:
                args.extend(["--case", name])
            with (
                patch.object(sys, "argv", args),
                patch.object(runner.shared, "validate_paths"),
                patch.object(runner, "check_cargo_configs", return_value=[]),
                patch.object(runner.shared, "package_sdk", return_value=(package, {}, candidate)),
                patch.object(subprocess, "run", side_effect=run),
                redirect_stdout(io.StringIO()),
            ):
                if fault:
                    with self.assertRaises(ValueError):
                        runner.main()
                    self.assertEqual(json.loads(output.read_bytes())["verdict"], "FAIL")
                    return
                runner.main()
            result = json.loads(output.read_bytes())
            self.assertEqual(result["verdict"], "PASS")
            self.assertEqual(result["executed_sources"], hashes)
            if runner is provider:
                self.assertEqual(result["case"], name)
            self.assertEqual([r["name"] for r in result["profiles"]], ["builtins-no-tracing", "defaults"])
            self.assertEqual(executed, [(default, target) for default in (False, True) for target in targets])
            if name == "anthropic_nested":
                self.assertIn('version="=0.0.9"', (scratch / "consumer/Cargo.toml").read_text(encoding="utf-8"))

    def test_selected_targets_and_both_feature_profiles(self):
        for case in CASES:
            with self.subTest(runner=case[0]):
                self.run_case(case)

    def test_zero_tests_cannot_pass(self):
        for case in CASES:
            for target in case[2]:
                with self.subTest(target=target):
                    self.run_case(case, target)

    def test_feature_or_source_drift_cannot_pass(self):
        for fault in ("profile", "telemetry", "source"):
            with self.subTest(fault=fault):
                self.run_case(CASES[0], fault)
        for fault in ("profile", "source"):
            with self.subTest(fault=fault):
                self.run_case(CASES[1], fault)

    def test_consumer_dependencies_stay_specific_to_the_contract(self):
        for name, _, _ in CASES[1:]:
            with self.subTest(name=name):
                manifest = tomllib.loads(provider.consumer_manifest(name, Path("sdk")))
                required = {"opi-ai", "serde_json"}
                if name != "openai_choice_usage":
                    required.update(("futures-util", "tokio", "tokio-util"))
                if name in {"mistral_repeated_finish", "gemini_repeated_finish",
                            "pi_messages_terminal", "openai_chat_response_observer"}:
                    required.add("wiremock")
                self.assertEqual(set(manifest["dependencies"]), required)
                self.assertEqual(manifest["dependencies"]["opi-ai"],
                                 {"path": "sdk", "default-features": False, "features": ["builtins"]})
                self.assertEqual(manifest["features"]["caller-defaults"], ["opi-ai/default"])

    def test_provider_contract_counts(self):
        def checked(case, count):
            provider.check_execution(case, f"test result: ok. {count} passed; 0 failed; 0 ignored; 0 measured;")

        checked("gemini_repeated_finish", 3)
        checked("mistral_repeated_finish", 4)
        for case, count in (("pi_messages_terminal", 1), ("bedrock_pending_metadata", 2),
                            ("responses_repeated_terminal", 2), ("openai_choice_usage", 2)):
            with self.subTest(case=case), self.assertRaises(ValueError):
                checked(case, count)


if __name__ == "__main__":
    unittest.main()
