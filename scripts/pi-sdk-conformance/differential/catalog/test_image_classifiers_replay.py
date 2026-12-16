import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_image_classifiers import canonical_requests, canonical_result, check_retention, close


def request(path, body):
    return {"method": "POST", "path": path, "headers": {"authorization": "Bearer fixture-key"}, "body": body}


class ImageAndClassifierReplayTests(unittest.TestCase):
    def test_classifier_question_and_criteria_order_are_checked(self):
        body = {"input": {"questions": {"z": {"criteria": {"good": "ok", "bad": "fail"}}, "a": {}}}}
        expected = canonical_requests({"requests": [request("/run", body)]})
        reordered = copy.deepcopy(body)
        reordered["input"]["questions"]["z"]["criteria"] = {"bad": "fail", "good": "ok"}
        self.assertEqual(body, reordered)
        self.assertNotEqual(expected, canonical_requests({"requests": [request("/run", reordered)]}))

    def test_llama_setup_may_reorder_only_before_the_same_completion(self):
        token = request("/tokenize", {"content": "\nA"})
        prompt = request("/apply-template", {"messages": []})
        complete = request("/completion", {"n_probs": 256})
        expected = canonical_requests({"requests": [token, prompt, complete]})
        self.assertEqual(expected, canonical_requests({"requests": [prompt, token, complete]}))
        self.assertNotEqual(expected, canonical_requests({"requests": [prompt, complete, token]}))

    def test_usage_defaults_match_but_billing_differences_fail(self):
        left = canonical_result({"usage": {"input": 20, "cost": {"total": 0.046}}})
        right = canonical_result({"usage": {"reported": True, "input": 20,
                                            "cost": {"total": 0.046 + 1e-17}}})
        self.assertTrue(close(left, right))
        right["usage"]["cost"]["totalFromProvider"] = True
        self.assertFalse(close(left, right))
        right["usage"]["cost"]["totalFromProvider"] = False
        right["usage"]["input"] = 21
        self.assertFalse(close(left, right))

    def test_retained_observer_failure_cannot_hide_corrupt_response_facts(self):
        upstream = canonical_result({"output": []})
        candidate = canonical_result({"output": ["bad"], "responseId": "gen"})
        baseline = canonical_result({"output": ["expected"], "responseId": "gen"})
        failures = []
        check_retention("image-reject-on-success", upstream, candidate, baseline,
                        lambda valid, label: failures.append(label) if not valid else None)
        self.assertEqual(failures, ["Rust retained output"])


if __name__ == "__main__":
    unittest.main()
