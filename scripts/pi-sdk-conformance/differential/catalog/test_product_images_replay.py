import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_openrouter_image_catalog import REFERENCE, TEXT, catalog_steps, model_turn
from catalog.replay_product_images import (
    API, BUCKETS, GENERATE, OUTPUT, PROVIDER, PUBLIC_ROW, REMOTE, SHARED, WIRE_INPUT,
    generate, verify_results, verify_wire,
)


class ProductImagesReplayTest(unittest.TestCase):
    def wire(self, step):
        return {
            "requests": [{
                "path": GENERATE, "query": {}, "method": "POST", "status": 200,
                "headers": {
                    "authorization": "Bearer synthetic-openrouter-a",
                    "http-referer": "https://fixture.invalid/opi", "x-title": "opi",
                    "x-fixture-option": "product-sdk",
                },
                "body": {"model": SHARED, "stream": False, "modalities": ["image", "text"],
                         "messages": [{"role": "user", "content": WIRE_INPUT}], "fixture_hook": "applied"},
            }],
            "release": [[step["name"], "disconnected"]] if step["mode"].startswith("cancel-") else [],
        }

    def result(self):
        return {"results": [{"name": "success", "output": {
            "events": [["payload"], ["response", 200, "success"], ["result", "stop"]],
            "result": {"model": SHARED, "provider": PROVIDER, "api": API, "output": OUTPUT,
                       "responseId": "response-success", "usage": BUCKETS,
                       "cost": [.0008, .00048, .0003, .0000375, .0016175], "error": None},
        }}]}

    def test_request_checks_current_bearer_and_modalities(self):
        step = generate("success")
        trace = self.wire(step)
        verify_wire("rust", trace, [step])
        trace["requests"][0]["headers"]["authorization"] = "Bearer synthetic-openrouter-b"
        with self.assertRaisesRegex(ValueError, "success auth"):
            verify_wire("rust", trace, [step])
        trace = self.wire(step)
        trace["requests"][0]["body"]["modalities"].reverse()
        with self.assertRaisesRegex(ValueError, "actual transformed request"):
            verify_wire("rust", trace, [step])

    def test_cancellation_requires_socket_release(self):
        step = generate("abort-body", mode="cancel-body", outcome="aborted")
        trace = self.wire(step)
        verify_wire("rust", trace, [step])
        trace["release"].clear()
        with self.assertRaisesRegex(ValueError, "cancellation socket release"):
            verify_wire("rust", trace, [step])

    def test_pi_body_timeout_requires_a_terminal_before_the_peer_fires(self):
        step = generate("abort-body", mode="cancel-body", outcome="aborted")
        trace = self.wire(step)
        trace["release"] = [[step["name"], "peer-timeout-after-result"]]
        verify_wire("pi", trace, [step], permit_pi_body_timeout=True)
        with self.assertRaisesRegex(ValueError, "cancellation socket release"):
            verify_wire("rust", trace, [step], permit_pi_body_timeout=True)
        trace["release"][0][1] = "peer-timeout"
        with self.assertRaisesRegex(ValueError, "cancellation socket release"):
            verify_wire("pi", trace, [step], permit_pi_body_timeout=True)

    def test_result_cannot_precede_response_observer(self):
        step = generate("success")
        trace = self.result()
        verify_results("rust", trace, [step], {})
        trace["results"][0]["output"]["events"][1:] = [["result", "stop"], ["response", 200, "success"]]
        with self.assertRaisesRegex(ValueError, "event sequence"):
            verify_results("rust", trace, [step], {})

    def test_cost_and_output_order_are_checked(self):
        step = generate("success")
        trace = self.result()
        trace["results"][0]["output"]["result"]["cost"][-1] = .002
        with self.assertRaisesRegex(ValueError, "base pricing"):
            verify_results("rust", trace, [step], {})
        trace = self.result()
        trace["results"][0]["output"]["result"]["output"] = list(reversed(OUTPUT))
        with self.assertRaisesRegex(ValueError, "first-choice ordered output"):
            verify_results("rust", trace, [step], {})

    def test_text_only_models_have_success_rejection_cancel_and_reopen(self):
        text_id = "recraft/recraft-v4.1-flash"
        shared = PUBLIC_ROW | {"id": SHARED}
        text = PUBLIC_ROW | {"id": text_id, "input": ["text"], "output": ["image"]}
        steps = {step["name"]: step for step in catalog_steps({SHARED: shared, text_id: text}, "product")}
        self.assertEqual(steps["m02-success"]["input"], TEXT)
        self.assertEqual(steps["m02-rejected"]["input"], REFERENCE)
        self.assertEqual(steps["m02-rejected"]["status"], 400)
        self.assertEqual(steps["m02-cancel"]["outcome"], "aborted")
        self.assertEqual(steps["m02-reopened"]["input"], TEXT)
        self.assertEqual(steps["m02-reopened"]["key"], "b")

    def test_empty_success_requires_status_observation_before_error(self):
        step = generate("empty-body", mode="empty-body", outcome="error")
        trace = self.result()
        value = trace["results"][0]
        value["name"] = "empty-body"
        value["output"]["events"] = [["payload"], ["response", 200, "empty-body"], ["result", "error"]]
        value["output"]["result"].update(responseId=None, usage=None, cost=None, output=[], error="invalid shape")
        verify_results("rust", trace, [step], {})
        del value["output"]["events"][1]
        with self.assertRaisesRegex(ValueError, "empty-body event sequence"):
            verify_results("rust", trace, [step], {})

    def test_malformed_image_checks_partial_output_and_accounting(self):
        row = PUBLIC_ROW | {"id": SHARED, "cost": dict(input=2, output=12, cacheRead=.2, cacheWrite=.375)}
        step = model_turn("success", row, mode="null-image", outcome="error")
        trace = self.result()
        value = trace["results"][0]["output"]
        value["events"][-1] = ["result", "error"]
        value["result"].update(output=step["output"][:2], error="invalid image entry")
        verify_results("rust", trace, [step], {SHARED: row})
        value["result"]["output"] = []
        with self.assertRaisesRegex(ValueError, "first-choice ordered output"):
            verify_results("rust", trace, [step], {SHARED: row})

    def test_signed_out_restored_public_item_is_known_but_not_available(self):
        step = {"name": "logout", "action": "list", "view": "pi-public-hidden"}
        origin = "http://127.0.0.1:8611"
        model = PUBLIC_ROW | {"baseUrl": f"{origin}/region/v1", "inputLimits": None,
                              "rates": list(PUBLIC_ROW["cost"].values()), "headers": list(PUBLIC_ROW["headers"].items())}
        value = {"available": [], "known": [model]}
        trace = {"origin": origin, "results": [{"name": "logout", "output": value}]}
        verify_results("pi", trace, [step], {}, [REMOTE])
        value["available"].append(REMOTE)
        with self.assertRaisesRegex(ValueError, "visible image IDs"):
            verify_results("pi", trace, [step], {}, [REMOTE])


if __name__ == "__main__":
    unittest.main()
