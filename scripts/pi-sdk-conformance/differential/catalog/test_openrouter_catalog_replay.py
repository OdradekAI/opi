import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_openrouter_catalog import FAST, PUBLIC, PROMPT, shard, turn, user, validate_wire


class OpenRouterReplayTest(unittest.TestCase):
    def request(self, path, *, status=200, headers=None, method="GET", body=None):
        return {"method": method, "path": path, "status": status, "body": body,
                "headers": {"accept": "application/json", "user-agent": "opi/fixture", **(headers or {})}}

    def test_public_shard_rejects_key_and_etag(self):
        path = PUBLIC + "?types=chat%2Cimage%2Cclassifier&pi-version=1.6.1"
        reply = shard([])
        clean = {"requests": [self.request(path)], "released": []}
        validate_wire("rust", clean, [reply])
        for header in ("authorization", "x-api-key", "if-none-match", "http-referer"):
            with self.subTest(header=header), self.assertRaises(ValueError):
                validate_wire("rust", {**clean, "requests": [self.request(path, headers={header: "unexpected"})]}, [reply])

    def test_user_request_rejects_different_key_and_unobserved_cancellation(self):
        reply = user("b", status="hold-body", marker="cancel")
        record = self.request(reply.path, status=reply.status, headers={"authorization": "Bearer synthetic-openrouter-b"})
        validate_wire("rust", {"requests": [record], "released": ["cancel"]}, [reply])
        with self.assertRaisesRegex(ValueError, "held socket"):
            validate_wire("rust", {"requests": [record], "released": []}, [reply])
        record["headers"]["authorization"] = "Bearer synthetic-openrouter-a"
        with self.assertRaisesRegex(ValueError, "effective account bearer"):
            validate_wire("rust", {"requests": [record], "released": ["cancel"]}, [reply])

    def test_chat_request_uses_saved_account_cap_and_current_message(self):
        reply = turn(FAST, 1024)
        body = {"model": FAST, "stream": True, "max_completion_tokens": 1024,
                "messages": [{"role": "user", "content": PROMPT}]}
        record = self.request(reply.path, method="POST", body=body, headers={"authorization": "Bearer synthetic-openrouter-a"})
        validate_wire("rust", {"requests": [record], "released": []}, [reply])
        body["max_completion_tokens"] = 1536
        with self.assertRaisesRegex(ValueError, "account output cap"):
            validate_wire("rust", {"requests": [record], "released": []}, [reply])
