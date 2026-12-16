"""Guard the comparator against permissive wire normalization."""

import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_remote_catalog import ETAG, Reply, validate_wire


class RemoteCatalogReplay(unittest.TestCase):
    def setUp(self):
        self.request = {
            "provider": "openai", "method": "GET", "status": 304,
            "path": "/api/models/providers/openai?types=chat%2Cimage%2Cclassifier&pi-version=1.6.1",
            "headers": {"accept": "application/json", "if-none-match": ETAG, "user-agent": "opi/0.8.4"},
        }
        self.reply = Reply(304, ETAG)

    def test_accepts_versioned_typed_shard(self):
        validate_wire("rust", [self.request], [], [self.reply])

    def test_rejects_credential_or_cookie(self):
        for name in ("authorization", "x-api-key", "cookie"):
            with self.subTest(header=name):
                request = {**self.request, "headers": {**self.request["headers"], name: "synthetic"}}
                with self.assertRaises(ValueError):
                    validate_wire("rust", [request], [], [self.reply])

    def test_rejects_missing_version_or_etag(self):
        cases = [
            {**self.request, "path": self.request["path"].split("&")[0]},
            {**self.request, "headers": {**self.request["headers"], "if-none-match": None}},
        ]
        for request in cases:
            with self.subTest(request=request), self.assertRaises(ValueError):
                validate_wire("rust", [request], [], [self.reply])

    def test_rejects_unobserved_timeout_cleanup(self):
        request = {**self.request, "status": "hold-head"}
        with self.assertRaisesRegex(ValueError, "released held sockets"):
            validate_wire("rust", [request], [], [Reply("hold-head", ETAG)])


if __name__ == "__main__":
    unittest.main()
