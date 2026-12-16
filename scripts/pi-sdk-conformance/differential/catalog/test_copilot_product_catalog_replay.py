import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_copilot_product_catalog import (
    PROMPT, PUBLIC, RESPONSES, send, shard, wire_observations,
)


class CopilotCatalogWireTest(unittest.TestCase):
    def test_rejects_public_catalog_with_account_authorization(self):
        observed = {
            "origin": "http://127.0.0.1:1234",
            "released": [],
            "requests": [{
                "method": "GET", "path": PUBLIC + "?types=chat%2Cimage%2Cclassifier&pi-version=1.6.1",
                "status": 200, "body": None, "headers": {},
            }],
        }
        wire_observations("rust", observed, [shard()])
        observed["requests"][0]["headers"]["authorization"] = "Bearer synthetic-test"
        with self.assertRaisesRegex(ValueError, "no account credential"):
            wire_observations("rust", observed, [shard()])

    def test_rejects_catalog_dispatch_with_incorrect_output_limit(self):
        reply = send(RESPONSES, "responses")
        observed = {
            "origin": "http://127.0.0.1:1234",
            "released": [],
            "requests": [{
                "method": "POST", "path": reply.path, "status": 200,
                "headers": {"authorization": "Bearer tid=catalog-a;proxy-ep=127.0.0.1:1234/account-a;",
                            "x-initiator": "user", "openai-intent": "conversation-edits",
                            "user-agent": "GitHubCopilotChat/0.35.0"},
                "body": {"model": RESPONSES, "max_output_tokens": 768,
                         "input": [{"role": "user", "content": [{"type": "input_text", "text": PROMPT}]}]},
            }],
        }
        wire_observations("rust", observed, [reply])
        observed["requests"][0]["body"]["max_output_tokens"] = 512
        with self.assertRaisesRegex(ValueError, "catalog output cap"):
            wire_observations("rust", observed, [reply])

    def test_requires_held_catalog_connection_to_close(self):
        with self.assertRaisesRegex(ValueError, "released connections"):
            wire_observations("rust", {"requests": [{}], "released": []}, [shard(marker="held")])


if __name__ == "__main__":
    unittest.main()
