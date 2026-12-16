import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from hosts.compare_host_first_use import check_wire, row


class FirstUseComparatorTests(unittest.TestCase):
    def fixture(self):
        first = {
            "id": "anthropic/retry/0", "attempt": 1, "status": 503, "method": "POST",
            "path": "/v1/messages?beta=true",
            "headers": {"content-type": "application/json", "x-api-key": "fixture-anthropic-key",
                        "anthropic-version": "2023-06-01"},
            "body": {"model": "claude-sonnet-4-6", "max_tokens": 256, "stream": True,
                     "messages": [{"role": "user", "content": [{"type": "text", "text": "hello anthropic/retry/0"}]}]},
        }
        return [first, {**copy.deepcopy(first), "attempt": 2, "status": 200}]

    def test_full_request_and_status_sequence(self):
        check_wire(self.fixture(), {"anthropic/retry/0": [503, 200]}, "fixture")

    def test_rejects_changed_payload_auth_and_attempts(self):
        expected = {"anthropic/retry/0": [503, 200]}
        for key, value in (
            ("path", "/v1/messages"), ("method", "GET"), ("attempt", 3), ("status", 503),
            ("body", self.fixture()[1]["body"] | {"max_tokens": 255}),
            ("headers", self.fixture()[1]["headers"] | {"x-api-key": "wrong"}),
            ("headers", self.fixture()[1]["headers"] | {"authorization": "Bearer wrong"}),
        ):
            with self.subTest(key=key, value=value):
                changed = self.fixture()
                changed[1][key] = value
                with self.assertRaises(ValueError):
                    check_wire(changed, expected, "fixture")
        with self.assertRaises(ValueError):
            check_wire(self.fixture()[:1], expected, "fixture")

    def test_requested_retry_and_abort_have_distinct_terminals(self):
        recovered, statuses = row("anthropic", "retry", 0)
        self.assertEqual(statuses, [503, 200])
        self.assertEqual(recovered["trace"][:4], ["payload", ["response", 503], ["response", 200], "start"])
        aborted, statuses = row("anthropic", "setup-fail", 0)
        self.assertEqual((aborted["trace"], aborted["stop"], statuses), (["error"], "aborted", []))


if __name__ == "__main__":
    unittest.main()
