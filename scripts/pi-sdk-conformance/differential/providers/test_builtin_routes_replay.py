from copy import deepcopy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers.replay_builtin_routes import FIXTURE, compare, scenarios


class BuiltinRoutesReplayTest(unittest.TestCase):
    def setUp(self):
        env = {"OPENAI_API_KEY": "fixture-openai-api-key"}
        route = {"operation": "chat", "api": "openai-responses", "baseUrl": "https://api.openai.com/v1",
                 "count": 1}
        self.case = {**route, "id": "openai-1", "provider": "openai", "model": "gpt-4.1", "env": env,
                     "token": None, "attempts": 1, "status": 200, "source": "OPENAI_API_KEY"}
        row = {
            "id": self.case["id"], "api": route["api"], "baseUrl": route["baseUrl"],
            "auth": {"configured": True, "source": "OPENAI_API_KEY"},
            "result": {"provider": "openai", "model": "gpt-4.1", "ok": True, "text": "fixture answer"},
            "trace": [["payload", {}], ["response", 200]],
        }
        request = {
            "id": self.case["id"], "authority": "api.openai.com:443", "path": "/v1/responses", "method": "POST",
            "headers": {"authorization": "Bearer fixture-openai-api-key", "host": "api.openai.com",
                        "content-type": "application/json"},
            "body": {"model": "gpt-4.1", "input": [{"role": "user", "content": "builtin route probe"}]},
        }
        profile = {"id": "openai", "baseUrl": route["baseUrl"], "name": "OpenAI", "oauth": True, "routes": [route]}
        inventory = {"providers": ["openai"], "registeredChat": ["openai"], "profiles": [profile],
                     "skippedChat": [["typesafe", "classifier-only provider"]]}
        discovery = [{"method": "GET", "authority": "radius.pi.dev:443", "path": "/v1/config",
                      "headers": {"authorization": "Bearer fixture-radius-api-key"}}]
        self.rust = {"rows": [row], "wire": [request], "inventory": inventory, "rejections": [],
                     "discovery": discovery}
        self.pi = deepcopy(self.rust)
        self.pi["wire"][0]["body"]["input"][0]["content"] = [
            {"type": "input_text", "text": "builtin route probe"},
        ]

    def compare(self):
        return compare([self.case], self.pi, self.rust)

    def test_only_exact_singleton_text_forms_are_equivalent(self):
        self.assertEqual(self.compare(), [])
        self.rust["wire"][0]["body"]["input"][0]["content"] = "incorrect text"
        self.assertTrue(any("single text wire encoding" in issue for issue in self.compare()))

    def test_different_route_or_extra_request_fails(self):
        hit = self.rust["wire"][0]
        hit["path"] = "/other/responses"
        self.assertTrue(any("pair openai-1 path" in issue for issue in self.compare()))
        self.rust["wire"].append(deepcopy(hit))
        self.assertTrue(any("request count" in issue for issue in self.compare()))

    def test_a_second_credential_header_never_matches(self):
        self.rust["wire"][0]["headers"]["x-api-key"] = "second-synthetic-credential"
        self.assertTrue(any("exact credential placement" in issue for issue in self.compare()))

    def test_auth_source_and_callback_order_are_observed(self):
        row = self.rust["rows"][0]
        row["auth"]["source"] = "WRONG_API_KEY"
        self.assertTrue(any("credential source" in issue for issue in self.compare()))
        row["auth"]["source"] = "OPENAI_API_KEY"
        row["trace"].reverse()
        self.assertTrue(any("callback order" in issue for issue in self.compare()))

    def test_scope_fixture_fails_if_a_provider_is_omitted(self):
        fixture = json.loads(FIXTURE.read_bytes())
        with self.assertRaisesRegex(ValueError, "43 published builtin ids"):
            scenarios(self.rust["inventory"], fixture)


if __name__ == "__main__":
    unittest.main()
