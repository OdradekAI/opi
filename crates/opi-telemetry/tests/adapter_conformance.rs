use futures_util::FutureExt;
use opi_telemetry::memory::Recorder;
use opi_telemetry::testing::{CaseOutcome, adapter_conformance};

#[path = "adapter_conformance/mod.rs"]
mod paired;

#[test]
fn public_suite_runs_all_memory_cases() {
    let cases = adapter_conformance();
    assert_eq!(cases.len(), 14);
    for case in cases {
        assert_eq!(
            case.run(async || Ok(Recorder::default()))
                .now_or_never()
                .unwrap()
                .unwrap(),
            CaseOutcome::Passed,
            "{}: {}",
            case.group(),
            case.name()
        );
    }
}
