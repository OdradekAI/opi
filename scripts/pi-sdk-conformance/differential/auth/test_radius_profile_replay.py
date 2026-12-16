"""Pin the request evidence required by the Radius profile replay."""

import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_radius_profile import MODEL, PROMPT, REFRESH, ROTATED, check_wire


class RadiusProfileReplayTest(unittest.TestCase):
    def setUp(self):
        self.token = {
            "kind": "token",
            "form": {"grant_type": ["refresh_token"], "client_id": ["pi-gateway"], "refresh_token": [REFRESH]},
        }
        self.catalog = {"kind": "catalog", "bearer": f"Bearer {ROTATED}"}
        self.message = {"kind": "message", "url": "/online/v1/messages", "bearer": f"Bearer {ROTATED}",
                        "body": {"model": MODEL, "context": {"messages": [
                            {"role": "system", "content": "fixture system"},
                            {"role": "user", "content": [{"type": "text", "text": PROMPT}]},
                        ]}}}

    def test_fresh_model_wire_after_account_rotation(self):
        check_wire([self.token, self.catalog, self.message], ["token", "catalog", "message"])

    def test_repeated_rotation_after_reopen_is_visible(self):
        with self.assertRaisesRegex(ValueError, "ordered Radius gateway requests"):
            check_wire([self.token, self.catalog, self.message], ["catalog", "message"])

    def test_request_rejects_stale_model_endpoint_and_input(self):
        stale = copy.deepcopy(self.message)
        stale["url"] = "/legacy/v1/messages"
        with self.assertRaisesRegex(ValueError, "selected model endpoint"):
            check_wire([stale], ["message"])
        stale["url"] = self.message["url"]
        stale["body"]["context"]["messages"].reverse()
        with self.assertRaisesRegex(ValueError, "selected model input"):
            check_wire([stale], ["message"])


if __name__ == "__main__":
    unittest.main()
