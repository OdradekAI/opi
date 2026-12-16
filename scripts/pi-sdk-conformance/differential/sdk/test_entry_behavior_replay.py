from copy import deepcopy
import json
import unittest
from pathlib import Path
import tempfile
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import check_exports

from sdk.replay_entry_behavior import compare, wire_path
from auth.replay_radius_callback import observe_pages, page_text


class EntryBehaviorReplay(unittest.TestCase):
    def setUp(self):
        self.case = {"id": "identity-openrouter"}
        self.result = dict(stop="stop", responseId="entry-response", rawStop="stop",
                           retry="valid", text="ok", reasoning="", tools=[], error=None)
        self.row = dict(id=self.case["id"], result=self.result, failureKind=None,
                        events=["start", "text_start", "text_delta", "text_end", "done"],
                        order=["payload", "response", "raw", "raw"])
        self.wire = {
            "method": "POST", "path": wire_path(self.case), "headers": {
                "authorization": ["Bearer synthetic-ambient"], "x-openrouter-title": ["fixture"],
            },
            "body": {"stream": True, "model": "gpt-4o-mini", "max_tokens": 256,
                     "stream_options": {"include_usage": True},
                     "messages": [{"role": "user", "content": "entry probe"}]},
        }
        self.pi = {
            "rows": [self.row], "exports": {}, "inventory": {}, "version": "1.6.1", "unicode": {},
            "identity": {"targets": {}},
            "sleep": {"completed": True, "preCancelled": True, "midCancelled": True},
        }
        self.rust = deepcopy(self.pi)
        self.requests = {"pi": [self.wire], "rust": [deepcopy(self.wire)]}

    def failures(self):
        differences, _ = compare([self.case], self.pi, self.rust, self.requests)
        return {item["field"] for item in differences if item["case"] == self.case["id"]}

    def test_export_inventory_is_optional_and_independent(self):
        observed = {"compat": ["complete", "stream"]}
        self.assertEqual(check_exports(observed, ("compat",))["scope"], "exercised entries only")
        with self.assertRaisesRegex(ValueError, "entry points"):
            check_exports({}, ("compat",))
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "exports.tsv"
            path.write_text("package\texport\tobserved_npm_runtime_symbols\n"
                            "@earendil-works/pi-ai\t./compat\tstream, complete\n", encoding="utf-8")
            self.assertIn("sha256", check_exports(observed, ("compat",), path))
            with self.assertRaisesRegex(ValueError, "named exports"):
                check_exports({"compat": ["complete"]}, ("compat",), path)
            path.write_text("not an inventory", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "inventory columns"):
                check_exports(observed, ("compat",), path)

    def test_detects_missing_identity_header(self):
        self.assertEqual(self.failures(), set())
        del self.requests["rust"][0]["headers"]["x-openrouter-title"]
        self.assertIn("actual client headers", self.failures())

    def test_detects_lost_terminal_reason_and_reordered_callback(self):
        self.rust["rows"][0]["result"]["rawStop"] = None
        self.rust["rows"][0]["order"][:2] = ["response", "payload"]
        self.assertTrue({"rawStop", "callbacks"}.issubset(self.failures()))

    def test_detects_payload_contract_drift(self):
        self.requests["rust"][0]["body"]["surplus_field"] = True
        self.assertIn("rust body", self.failures())

    def test_browser_content_is_decoded_without_passing_markup_through(self):
        semantic = page_text("<title>Authentication failed</title><h1>Authentication failed</h1>"
                             "<p>&lt;sample&gt; &amp; &#39;&#39;</p><pre class=\"details\">D\nE</pre>")
        self.assertEqual(semantic["message"], "<sample> & ''")
        self.assertEqual(semantic["details"], "D\nE")

    def test_browser_rejects_plaintext_callback(self):
        pages = [{"status": 502, "contentType": "text/plain", "cacheControl": None},
                 {"status": 200, "contentType": "text/plain", "cacheControl": None}]
        with self.assertRaisesRegex(ValueError, "page content type"):
            observe_pages("RADIUS_CALLBACK_PAGES " + json.dumps({"pi": pages, "rust": pages}))


if __name__ == "__main__":
    unittest.main()
