import copy
import unittest
from unittest.mock import patch

from replay_agent_public import CASES, compare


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
