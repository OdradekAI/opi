import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT
from lifecycle.replay_telemetry import FIRST_CHUNK, RESULT_ATTRIBUTES, compare_memory, validate_model_error


def model_error(case, runtime):
    # Synthetic contracts for two injection points. No historical run is required.
    first = case == FIRST_CHUNK
    pi = runtime == "pi"
    replaced = first and pi
    marker = "controlled-first-chunk-event-write-failure" if first else "controlled-result-attribute-write-failure"
    error = "authentication failed: controlled model failure"
    attempt = {"event": "pi.ai.first_chunk"} if first else {"stop": "error"}
    attempt["observed"] = {"terminal_count": int(not first), "source_dropped": not first}
    warning = "AI telemetry observer failed while recording an event" if first else "AI telemetry observer failed to finish"
    after = {"source_started": True, "dispatch_calls": 1, "terminal_count": int(not replaced),
             "source_eof": pi and not first, "source_dropped": True, "source_finally_calls": 1,
             "source_return_calls": int(first), "source_return_completions": int(first),
             "source_result_calls": int(not first)}
    route = {"provider": "lifecycle-differential", "model": "mock-model"}
    status = {"status": "error", "error": {"name": "provider_error", "message": marker}} if replaced else {"status": "ok"}
    return {
        **route, "schemaVersion": 1, "scenario": case, "runtime": runtime, "model_error": error,
        "fault": {"marker": marker, "attempts": [attempt], "host_errors": [] if pi else [
            {"channel": "tracing", "level": "WARN", "target": "opi_ai::telemetry",
             "fields": {"message": warning, "error": marker}}]},
        "public": {"events": ["start", "error"] if replaced else ["start", "text_delta", "error"],
                   "text_deltas": [] if replaced else ["controlled partial"], "eof": True,
                   "result_delivery": "fulfilled-message" if pi else "typed-err", "cause": None if pi else "AuthFailed",
                   "stop": "error", "error": marker if replaced else error, "partial_text": "" if replaced else "controlled partial"},
        "source": {"held": {"terminal_count": 0}, "after": after},
        "span_backend_dropped": True, "span_finish_calls": int(first),
        "request_spans": [{**route, "name": "pi.ai.request", "settled": first, "stop": "error" if replaced else None,
                           "events": [] if first else ["pi.ai.first_chunk"], "status": status}],
    }


def memory(order):
    return {
        "propagation": {"foreign_parent": True, "local_parent": True, "links": [
            {"target": "cache", "attributes": {"reason": "reuse"}},
            {"target": "caller", "attributes": {"reason": "request"}}]},
        "query": {"while_parent_open": ["parse"], "matched_span_names": ["provider", "parse"],
                  "paginated": ["cache", "provider"], "page2_is_final": True, "metric_exact_interval": [2]},
        "render": {"actual_timing": True, "merged": "provider + parse", "receiver_only": "parse", "attribute_order": order},
    }


class TelemetryReplayTests(unittest.TestCase):
    def test_model_error_pairs(self):
        for case in (FIRST_CHUNK, RESULT_ATTRIBUTES):
            for runtime in ("pi", "rust"):
                trace = model_error(case, runtime)
                with self.subTest(case=case, runtime=runtime):
                    validate_model_error(trace, runtime, case)

    def test_rejects_lost_business_error_diagnostic_or_cleanup(self):
        for case in (FIRST_CHUNK, RESULT_ATTRIBUTES):
            trace = model_error(case, "rust")
            for key, value in (
                ("public", {**trace["public"], "partial_text": ""}),
                ("fault", {**trace["fault"], "host_errors": []}),
                ("span_backend_dropped", False),
            ):
                with self.subTest(case=case, key=key):
                    with self.assertRaises(ValueError):
                        validate_model_error({**trace, key: value}, "rust", case)

    def test_model_result_attribute_fault_reports_unsettled_span(self):
        trace = model_error(RESULT_ATTRIBUTES, "pi")
        trace["request_spans"][0]["settled"] = True
        with self.assertRaisesRegex(ValueError, "request span"):
            validate_model_error(trace, "pi", RESULT_ATTRIBUTES)

    def test_memory_compare_requires_retained_links_and_exact_text(self):
        pair = {"pi": memory("cache z=2 a=1 (1.125ms)"), "rust": memory("cache a=1 z=2 (1.125ms)")}
        compare_memory(pair["pi"], pair["rust"])
        for section, key, change in (("propagation", "links", []), ("render", "receiver_only", "")):
            with self.subTest(section=section, field=key):
                bad = {**pair["rust"], section: {**pair["rust"][section], key: change}}
                with self.assertRaises(ValueError):
                    compare_memory(pair["pi"], bad)

    def test_cli_rejects_the_legacy_snapshot(self):
        script = Path(__file__).with_name("replay_telemetry.py")
        with tempfile.TemporaryDirectory() as directory:
            snapshot = Path(directory) / "pi-1.5.0"
            snapshot.mkdir()
            output = Path(directory) / "receipt.json"
            completed = subprocess.run(
                [sys.executable, "-B", str(script), "model-error", "--snapshot", str(snapshot),
                 "--rust-driver", sys.executable, "--output", str(output)],
                cwd=REPO_ROOT, capture_output=True, text=True, timeout=15, check=False,
            )
            self.assertNotEqual(completed.returncode, 0)
            self.assertIn("snapshot directory", completed.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
