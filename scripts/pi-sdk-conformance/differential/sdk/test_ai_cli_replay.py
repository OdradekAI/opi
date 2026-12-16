import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from sdk.replay_ai_cli import CASES, LIST, compare, normalize_stdout


class AiCliComparatorTests(unittest.TestCase):
    def test_preserves_list_row_order_and_supports_the_two_help_launchers(self):
        self.assertEqual(normalize_stdout(LIST), LIST)
        self.assertEqual(
            normalize_stdout("Usage: npx @earendil-works/pi-ai <command> [provider]\n"),
            normalize_stdout("Usage: opi-ai <command> [provider]\n"),
        )
        self.assertEqual(normalize_stdout("Usage: wrong-tool <command> [provider]\n"),
                         "Usage: wrong-tool <command> [provider]\n")

    def test_ignores_ephemeral_browser_values_and_query_order_only(self):
        left = "Open this URL in your browser:\nhttps://example.test/auth?state=" + "a" * 43 + "&client_id=expected"
        right = "Open this URL in your browser:\nhttps://example.test/auth?client_id=expected&state=" + "b" * 43
        self.assertEqual(normalize_stdout(left), normalize_stdout(right))
        self.assertNotEqual(normalize_stdout(left), normalize_stdout(right.replace("expected", "changed")))
        with self.assertRaisesRegex(ValueError, "generated OAuth state"):
            normalize_stdout(right.replace("b" * 43, ""))

    def test_wrong_stream_status_credential_side_effect_and_secret_are_detected(self):
        case = next(case for case in CASES if case.name == "list")
        valid = {"code": 0, "stdout": LIST, "stderr": "", "authUnchanged": True, "extraFiles": []}
        self.assertFalse(compare(case, valid, valid)["differences"])
        invalid = {**valid, "code": 1, "stdout": "", "stderr": "synthetic-refresh", "authUnchanged": False}
        self.assertEqual(compare(case, valid, invalid)["differences"],
                         ["rust.exit", "rust.stderr", "rust.stdout", "rust.fileChanged",
                          "rust.redaction:synthetic-refresh", "pair.stdout"])


if __name__ == "__main__":
    unittest.main()
