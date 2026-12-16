"""Make sure the OpenRouter product grader rejects corrupted observations."""

import base64
from copy import deepcopy
from hashlib import sha256
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_openrouter_product import (
    ACCOUNT, CHAT, CODE, FAST, PROMPT, PUBLIC, TOKEN, Reply, compare_case, grade_exchange, grade_wire, key,
)


class OpenRouterProductGrader(unittest.TestCase):
    def setUp(self):
        self.replies = [Reply(PUBLIC), Reply(ACCOUNT, account="a"), Reply(CHAT, account="a", model=FAST, cap=1024)]
        self.rows = [
            {"path": f"{PUBLIC}?types=chat,image,classifier&pi-version=1.6.1", "method": "GET", "status": 200,
             "headers": {"accept": "application/json", "user-agent": "opi/0.8.4"}, "body": None, "hold": None},
            {"path": ACCOUNT, "method": "GET", "status": 200,
             "headers": {"accept": "application/json", "authorization": f"Bearer {key('a')}"}, "body": None, "hold": None},
            {"path": CHAT, "method": "POST", "status": 200,
             "headers": {"authorization": f"Bearer {key('a')}"}, "hold": None,
             "body": {"model": FAST, "stream": True, "max_tokens": 1024,
                      "messages": [{"role": "user", "content": PROMPT}]}},
        ]

    def test_wire_count_order_keys_and_cap(self):
        grade_wire("rust", self.rows, self.replies)
        mutations = {
            "extra retry": lambda rows: rows.append(rows[-1]),
            "wrong order": lambda rows: rows.reverse(),
            "key on public shard": lambda rows: rows[0]["headers"].update(authorization=f"Bearer {key('a')}"),
            "account key swapped": lambda rows: rows[1]["headers"].update(authorization=f"Bearer {key('b')}"),
            "model key swapped": lambda rows: rows[2]["headers"].update(authorization=f"Bearer {key('b')}"),
            "old cached cap": lambda rows: rows[2]["body"].update(max_tokens=700),
            "bad history": lambda rows: rows[2]["body"]["messages"][0].update(content="wrong"),
        }
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                rows = deepcopy(self.rows)
                mutate(rows)
                with self.assertRaises(ValueError):
                    grade_wire("rust", rows, self.replies)

    def test_exchange_verifier_and_decoded_code(self):
        verifier = "synthetic-proof-verifier"
        challenge = base64.urlsafe_b64encode(sha256(verifier.encode()).digest()).decode().rstrip("=")
        row = {"method": "POST", "path": TOKEN,
               "body": {"code": CODE, "code_challenge_method": "S256", "code_verifier": verifier}}
        grade_exchange(row, challenge)
        with self.assertRaises(ValueError):
            grade_exchange(row, challenge[::-1])
        row["body"]["code"] = "fixture%2Bopenrouter%2Fcode"
        with self.assertRaises(ValueError):
            grade_exchange(row, challenge)

    def test_socket_release_and_paired_request_must_match(self):
        pair = {side: {"wire": deepcopy(self.rows), "released": ["held-catalog"]} for side in ("pi", "rust")}
        compare_case("cancel-catalog", pair)
        pair["rust"]["released"] = []
        with self.assertRaises(ValueError):
            compare_case("cancel-catalog", pair)
        pair["rust"]["released"] = ["held-catalog"]
        pair["rust"]["wire"][-1]["body"]["model"] = "different-model"
        with self.assertRaises(ValueError):
            compare_case("cancel-catalog", pair)


if __name__ == "__main__":
    unittest.main()
