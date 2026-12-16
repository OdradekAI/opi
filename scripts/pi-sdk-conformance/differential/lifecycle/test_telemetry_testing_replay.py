import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lifecycle.replay_telemetry_testing import SCOPE, SPAN, TRACE, normalize


class NormalizationTests(unittest.TestCase):
    def observation(self, offset, exemplar_id):
        scope = "49d4a2a2-d0ef-4a23-b944-65db7d45b619"
        context = {SCOPE: scope, SPAN: str(offset), TRACE: f"{scope}:{offset}"}
        foreign = {SCOPE: "opaque:scope", SPAN: "foreign:span", TRACE: "opaque:trace"}
        measurement = {"context": foreign, "name": "exemplar", "value": 5}
        if offset == 0:
            measurement["localSpanId"] = exemplar_id
        return {
            "fixtures": [{
                "id": 1,
                "spans": [{
                    "id": offset, "parentId": None, "context": context, "parentContext": foreign,
                    "links": [{"context": foreign, "attributes": {}}], "status": {"status": "ok"},
                    "settled": True, "endSequence": offset,
                }],
                "measurements": [measurement],
            }],
        }

    def test_opaque_carrier_is_preserved_and_id_bases_are_aligned(self):
        rust = self.observation(0, None)
        pi = self.observation(1, None)
        normalized = normalize(rust, 0)
        self.assertEqual(normalized, normalize(pi, 1))
        spans = normalized["fixtures"][0]["spans"]
        self.assertEqual(spans[0]["parentContext"][SPAN], "foreign:span")
        self.assertEqual(spans[0]["context"][TRACE], "fixture-1:0")
        self.assertEqual(rust["fixtures"][0]["spans"][0]["context"][SPAN], "0")

    def test_foreign_exemplar_cannot_alias_a_local_numeric_id(self):
        with self.assertRaisesRegex(ValueError, "local exemplar"):
            normalize(self.observation(0, 0), 0)

    def test_fabricated_end_sequence_is_rejected(self):
        observation = self.observation(1, None)
        observation["fixtures"][0]["spans"][0]["endSequence"] = 3
        with self.assertRaisesRegex(ValueError, "settlement sequence"):
            normalize(observation, 1)


if __name__ == "__main__":
    unittest.main()
