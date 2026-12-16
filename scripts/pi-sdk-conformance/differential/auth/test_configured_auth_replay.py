import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_configured_auth import HEADER_TEST, KEY_TEST, WIRES, parse_pairing


CASE = [{"id": "fixture", "expected": {"requests": 1}}]
LABEL = "CONFIGURED_PAIR "


def trace(api, test):
    request = {"path": "/fixture"}
    if test == KEY_TEST:
        projection = [{"id": "fixture", "requests": [request]}]
    else:
        projection = {"calls": [{"id": "fixture"}], "wire": [request]}
    return {"api": api, "rust": projection, "pi": projection}


def stdout(test, traces, count=1):
    return "\n".join([
        f"test {test} ...",
        *(LABEL + json.dumps(row) for row in traces),
        f"test result: ok. {count} passed; 0 failed; 0 ignored;",
    ])


class ConfiguredAuthReplayTest(unittest.TestCase):
    def test_accepts_both_configured_projections(self):
        for test in (KEY_TEST, HEADER_TEST):
            with self.subTest(test=test):
                traces = [trace(api, test) for api in WIRES]
                self.assertEqual(parse_pairing(stdout(test, traces), test, LABEL, CASE), (traces, 3))

    def test_rejects_skipped_test(self):
        with self.assertRaisesRegex(ValueError, "executed test"):
            parse_pairing(stdout(KEY_TEST, [], count=0), KEY_TEST, LABEL, CASE)

    def test_rejects_partial_wires(self):
        traces = [trace(api, KEY_TEST) for api in WIRES[:-1]]
        with self.assertRaisesRegex(ValueError, "paired wires"):
            parse_pairing(stdout(KEY_TEST, traces), KEY_TEST, LABEL, CASE)

    def test_rejects_difference_and_equal_undercount(self):
        traces = [trace(api, KEY_TEST) for api in WIRES]
        traces[0]["rust"] = [{"id": "fixture", "requests": []}]
        with self.assertRaisesRegex(ValueError, WIRES[0]):
            parse_pairing(stdout(KEY_TEST, traces), KEY_TEST, LABEL, CASE)
        traces[0]["pi"] = traces[0]["rust"]
        with self.assertRaisesRegex(ValueError, "peer requests per wire"):
            parse_pairing(stdout(KEY_TEST, traces), KEY_TEST, LABEL, CASE)
