"""Exercise rejection of incomplete or changed host and OAuth observations."""

import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from hosts.replay_lazy_bedrock_oauth import expected_wire
from hosts.replay_lazy_hosts import FLOWS, HOSTS_TEST, OAUTH_WIRE, bedrock_rows, observe_log, validate_hosts, validate_oauth


class LazyHostsReplay(unittest.TestCase):
    def setUp(self):
        wire = [{"method": method, "path": path, "valid": True} for method, path in OAUTH_WIRE]
        self.oauth = {"rust_wire": wire.copy(), "pi_wire": wire.copy()}
        for runtime in ("rust", "pi"):
            rows = []
            for provider, _, count in FLOWS:
                special = {"openai-codex": "fixture-account", "github-copilot": "https://api.individual.githubcopilot.com"}
                rows.append({"provider": provider, "sends": count, "stored": "rotated" if count else "reused",
                             "failure": {"retained": True, "body_detail": runtime == "pi"} if provider == "xai" else None,
                             "special": special.get(provider)})
            self.oauth[runtime] = {"cancelled": [{"provider": provider, "stop": "aborted", "prompts": 0, "notices": 0}
                                                 for provider, _, _ in FLOWS], "first_use": rows}
        self.oauth["pi"]["loaded"] = [module for _, module, _ in FLOWS]

    def test_rejects_zero_executed_tests(self):
        text = f"test {HOSTS_TEST} ...\ntest result: ok. 0 passed; 0 failed; 0 ignored;"
        with self.assertRaisesRegex(ValueError, "executed test count"):
            observe_log(text, HOSTS_TEST, "BEDROCK_HOSTS_PAIR")

    def test_rejects_missing_host_and_an_extra_model_attempt(self):
        trace = {"rust": {"bedrock": bedrock_rows(), "wire": expected_wire(False)[:5]}, "pi": {}}
        with self.assertRaisesRegex(ValueError, "required hosts"):
            validate_hosts(trace)
        trace["rust"]["wire"].append(trace["rust"]["wire"][0])
        with self.assertRaisesRegex(ValueError, "Rust Bedrock cases and requests"):
            validate_hosts(trace)

    def test_rejects_precancel_prompt(self):
        validate_oauth(self.oauth, False)
        self.oauth["rust"]["cancelled"][0]["prompts"] = 1
        with self.assertRaisesRegex(ValueError, "Rust pre-cancel|rust pre-cancel"):
            validate_oauth(self.oauth, False)

    def test_rejects_reloading_an_oauth_flow(self):
        self.oauth["pi"]["loaded"].append("xai")
        with self.assertRaisesRegex(ValueError, "one selected module per first use"):
            validate_oauth(self.oauth, False)

    def test_rejects_discarding_credential_when_refresh_fails(self):
        self.oauth["rust"]["first_use"][-1]["failure"]["retained"] = False
        with self.assertRaisesRegex(ValueError, "credential reuse and failure"):
            validate_oauth(self.oauth, False)

    def test_rejects_exposing_response_detail(self):
        self.oauth["rust"]["first_use"][-1]["failure"]["body_detail"] = True
        with self.assertRaisesRegex(ValueError, "credential reuse and failure"):
            validate_oauth(self.oauth, False)


if __name__ == "__main__":
    unittest.main()
