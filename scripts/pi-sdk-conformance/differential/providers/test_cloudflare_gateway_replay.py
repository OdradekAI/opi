import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers.compare_cloudflare_gateway import check_outcome, check_wire, expected_body, response_headers
from providers.replay_cloudflare_gateway import SOURCE, TOOLS, plan


class CloudflareGatewayComparison(unittest.TestCase):
    def setUp(self):
        self.cases = {case["id"]: case for case in plan()["cases"]}

    def test_worker_and_native_probe_sources_are_available_before_staging(self):
        for path in (SOURCE, TOOLS / "observe_cloudflare_gateway.rs"):
            with self.subTest(source=path):
                self.assertTrue(path.is_file(), path)

    def test_custom_scope_and_provider_auth_are_checked_on_the_wire(self):
        case = self.cases["gateway-messages-custom"]
        body = expected_body(case, "rust")
        request = {
            "method": "POST",
            "path": "/custom/fixture-account/again/fixture-account/via/fixture-gateway/anthropic/v1/messages?beta=true",
            "authority": "gateway.ai.cloudflare.com:443",
            "headers": {
                "host": "gateway.ai.cloudflare.com", "x-fixture-case": case["id"], "content-type": "application/json",
                "cf-aig-authorization": "Bearer fixture-key", "anthropic-version": "2023-06-01",
                "cf-aig-metadata": '{"test":"sdk-pair"}',
            },
            "body": body, "bodyBytes": json.dumps(body).encode().hex(), "status": 200,
        }
        check_wire(case, request, "rust")
        with self.assertRaisesRegex(ValueError, "URL and query"):
            check_wire(case, request | {"path": request["path"].replace("fixture-account", "%7BCLOUDFLARE_ACCOUNT_ID%7D")}, "rust")
        with self.assertRaisesRegex(ValueError, "provider headers"):
            check_wire(case, request | {"headers": request["headers"] | {"authorization": "Bearer placeholder"}}, "rust")

    def test_http_unauthorized_requires_response_before_terminal(self):
        case = self.cases["gateway-chat-http"]
        payload = ["payload", case["model"]]
        response = ["response", 401, response_headers(case["id"], "application/json")]
        row = {
            "api": case["api"], "catalogBase": "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/compat",
            "trace": [payload, response, "error"], "stop": "error", "text": "", "responseId": None,
            "usage": [0, 0, 0, 0, 0], "error": "authentication failed: provider rejected credentials",
        }
        check_outcome(case, row, "rust")
        for trace in ([payload, "error", response], [payload, response, "start", "error"]):
            with self.subTest(trace=trace), self.assertRaisesRegex(ValueError, "callback and event order"):
                check_outcome(case, row | {"trace": trace}, "rust")

    def test_precancel_payload_is_specific_to_direct_pi_openai(self):
        case = self.cases["binding-responses-pre-cancel"]
        row = {
            "api": case["api"], "catalogBase": "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/openai",
            "trace": [["payload", case["model"]], "error"], "stop": "aborted", "text": "", "responseId": None,
            "usage": [0, 0, 0, 0, 0], "error": "Request aborted",
        }
        check_outcome(case, row, "pi")
        with self.assertRaisesRegex(ValueError, "callback and event order"):
            check_outcome(case, row, "rust")
        check_outcome(case, row | {"trace": ["error"], "error": "aborted"}, "rust")


if __name__ == "__main__":
    unittest.main()
