from http.client import HTTPConnection, RemoteDisconnected
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_public_catalog_startup import ETAG, PREFIX, Peer, Shard, projection


class StartupCatalogReplay(unittest.TestCase):
    def test_public_request_rejects_account_headers(self):
        for name in ("Authorization", "Cookie", "x-api-key", "Proxy-Authorization"):
            with self.subTest(header=name), Peer("rust") as peer:
                peer.expect(Shard(304, ETAG))
                conn = HTTPConnection("127.0.0.1", peer.server_port, timeout=2)
                try:
                    conn.request("GET", PREFIX + "openai?types=chat%2Cimage%2Cclassifier&pi-version=1.6.1",
                                 headers={name: "synthetic", "User-Agent": "opi/fixture",
                                          "If-None-Match": ETAG, "Accept": "application/json"})
                    peer.handle_request()
                    with self.assertRaises(RemoteDisconnected):
                        conn.getresponse()
                    self.assertIn(name, peer.errors[0])
                    self.assertEqual(peer.rows, [])
                finally:
                    conn.close()

    def test_projection_keeps_history_limit_and_conditional_status(self):
        self.assertEqual(
            projection({"wire": [
                {"path": PREFIX + "openai?types=chat", "method": "GET", "status": 304, "etagSent": ETAG},
                {"path": "/v1/responses", "method": "POST", "body": {
                    "model": "fixture", "input": [
                        {"role": "developer", "content": "product policy"},
                        {"role": "user", "content": "first prompt"},
                        {"role": "assistant", "content": [{"type": "output_text", "text": "first reply"}]},
                    ],
                    "max_output_tokens": 1536,
                }},
            ]}),
            [(PREFIX + "openai", 304, ETAG),
             ("/v1/responses", "fixture", [("user", "first prompt"), ("assistant", "first reply")], 1536)],
        )


if __name__ == "__main__":
    unittest.main()
