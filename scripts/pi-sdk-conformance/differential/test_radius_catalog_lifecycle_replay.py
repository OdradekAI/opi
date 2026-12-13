import copy
import json
import unittest

from common import REPO_ROOT
from replay_radius_catalog_lifecycle import validate_legacy, validate_overlap


RECEIPT = (
    REPO_ROOT / "docs/iterations/opi-agent-pi-1-6-1/evidence/radius-catalog-lifecycle-paired.json"
)


class RadiusCatalogLifecycleReplay(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.traces = json.loads(RECEIPT.read_bytes())["observations"]

    def test_rejects_duplicate_rotation_and_catalog_before_commit(self):
        rows = copy.deepcopy(self.traces["paired"]["overlap"])
        validate_overlap(rows)
        wire = rows[2]["rust"]["wire"]
        wire.insert(1, copy.deepcopy(wire[0]))
        with self.assertRaisesRegex(ValueError, "rust parallel-rotation"):
            validate_overlap(rows)
        del wire[1]
        rows[0]["pi"]["wire"][1]["credential"] = "issued"
        with self.assertRaisesRegex(ValueError, "pi cancel-response"):
            validate_overlap(rows)

    def test_rejects_stale_rust_catalog_after_the_newer_commit(self):
        rows = copy.deepcopy(self.traces["paired"]["overlap"])
        rows[-1]["rust"]["observed"]["final"]["saved"] = ["stale"]
        rows[-1]["rust"]["observed"]["restored"] = ["stale"]
        with self.assertRaisesRegex(ValueError, "rust late-catalog"):
            validate_overlap(rows)

    def test_rejects_a_missing_import_or_cross_origin_catalog(self):
        rows = copy.deepcopy(self.traces["paired"]["legacy"])
        validate_legacy(rows)
        validate_legacy(self.traces["pre_fix"]["legacy"], pre_fix=True)
        wire = rows[0]["rust"]["wire"][0]
        wire["saved"] = None
        with self.assertRaisesRegex(ValueError, "rust legacy-missing-cache"):
            validate_legacy(rows)
        wire["saved"] = ["legacy"]
        rows[-1]["rust"] = copy.deepcopy(rows[-1]["pi"])
        with self.assertRaisesRegex(ValueError, "rust legacy-wrong-origin"):
            validate_legacy(rows)


if __name__ == "__main__":
    unittest.main()
