mod records;

use futures_util::FutureExt;
use opi_telemetry::backend::{ContextBackend, MetricsBackend, SpanBackend};
use opi_telemetry::memory::{MeasurementSnapshot, Recorder, SpanSnapshot};
use opi_telemetry::testing::{AdapterFixture, CaseError, CaseOutcome, adapter_conformance};
use opi_telemetry::{
    Attributes, ErrorStatus, Result, SpanOptions, SpanStatus, TelemetryCarrier, TelemetryContext,
    TelemetryError,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::{Future, poll_fn};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct Fault {
    factory: Option<usize>,
    span_read: Option<usize>,
    metric_read: Option<usize>,
    close: Vec<usize>,
    no_metrics: bool,
    no_propagation: bool,
    empty_spans: bool,
    event: bool,
}

#[derive(Deserialize)]
struct Scenario {
    id: String,
    case: String,
    fault: Fault,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    faults: Vec<Scenario>,
    opaque_carrier: TelemetryCarrier,
}

#[derive(Default)]
struct Trace {
    next: usize,
    order: Vec<String>,
    fixtures: Vec<Value>,
    errors: BTreeMap<String, Arc<str>>,
}

#[derive(Debug)]
struct Marker(Arc<str>);

impl fmt::Display for Marker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Error for Marker {}

impl Trace {
    fn fault(&mut self, phase: &str, id: usize) -> TelemetryError {
        let marker: Arc<str> = format!("{phase}:{id}").into();
        assert!(
            self.errors
                .insert(marker.to_string(), marker.clone())
                .is_none()
        );
        TelemetryError::new(Marker(marker))
    }

    fn outcome(&self, error: &CaseError) -> Value {
        let marker = |error: &TelemetryError| {
            let cause = error.source().unwrap().downcast_ref::<Marker>().unwrap();
            let id = cause.0.as_ref();
            assert!(Arc::ptr_eq(&cause.0, &self.errors[id]));
            id.to_owned()
        };
        match error {
            CaseError::Factory(error) | CaseError::Operation(error) | CaseError::Cleanup(error) => {
                json!({"failure": marker(error)})
            }
            CaseError::BodyAndCleanup { body, cleanup } => {
                json!({"body": self.outcome(body), "cleanup": marker(cleanup)})
            }
            CaseError::Check(message) => json!({"check": message}),
        }
    }
}

struct Fixture<'a> {
    id: usize,
    memory: Recorder,
    fault: &'a Fault,
    trace: Arc<Mutex<Trace>>,
}

impl AdapterFixture for Fixture<'_> {
    fn context(&self) -> TelemetryContext {
        let context = self.memory.context();
        if self.fault.event {
            return TelemetryContext::new(Arc::new(EventFault {
                context,
                id: self.id,
                trace: self.trace.clone(),
            }));
        }
        context
    }

    async fn read_spans(&self) -> Result<Vec<SpanSnapshot>> {
        let mut state = self.trace.lock().unwrap();
        state.order.push(format!("spans:{}", self.id));
        if self.fault.span_read == Some(self.id) {
            return Err(state.fault("spans", self.id));
        }
        Ok(if self.fault.empty_spans {
            Vec::new()
        } else {
            self.memory.span_snapshots()
        })
    }

    fn measurement_reader(&self) -> Option<impl AsyncFnOnce() -> Result<Vec<MeasurementSnapshot>>> {
        (!self.fault.no_metrics).then_some(async || {
            let mut state = self.trace.lock().unwrap();
            state.order.push(format!("metrics:{}", self.id));
            if self.fault.metric_read == Some(self.id) {
                return Err(state.fault("metrics", self.id));
            }
            Ok(self.memory.measurement_snapshots())
        })
    }

    fn propagation(
        &self,
    ) -> Option<impl Fn(Option<&TelemetryCarrier>) -> Result<TelemetryContext>> {
        (!self.fault.no_propagation)
            .then_some(|carrier: Option<&TelemetryCarrier>| Ok(self.memory.extract(carrier)))
    }

    async fn close(self) -> Result<()> {
        let mut state = self.trace.lock().unwrap();
        state.order.push(format!("close:{}", self.id));
        state.fixtures.push(records::fixture(self.id, &self.memory));
        if self.fault.close.contains(&self.id) {
            return Err(state.fault("close", self.id));
        }
        Ok(())
    }
}

struct EventFault<B> {
    context: B,
    id: usize,
    trace: Arc<Mutex<Trace>>,
}

impl<B: fmt::Debug> fmt::Debug for EventFault<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventFault")
            .field("context", &self.context)
            .field("id", &self.id)
            .finish()
    }
}

impl ContextBackend for EventFault<TelemetryContext> {
    fn start_span(&self, options: &SpanOptions) -> Result<Arc<dyn SpanBackend>> {
        Ok(Arc::new(EventFault {
            context: self.context.backend().start_span(options)?,
            id: self.id,
            trace: self.trace.clone(),
        }))
    }

    fn metrics(&self) -> Arc<dyn MetricsBackend> {
        self.context.backend().metrics()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ContextBackend for EventFault<Arc<dyn SpanBackend>> {
    fn start_span(&self, options: &SpanOptions) -> Result<Arc<dyn SpanBackend>> {
        self.context.start_span(options)
    }

    fn metrics(&self) -> Arc<dyn MetricsBackend> {
        self.context.metrics()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SpanBackend for EventFault<Arc<dyn SpanBackend>> {
    fn set_attributes(&self, attributes: &Attributes) -> Result<()> {
        self.context.set_attributes(attributes)
    }

    fn add_event(&self, name: &str, _: &Attributes) -> Result<()> {
        let mut state = self.trace.lock().unwrap();
        state.order.push(format!("event:{name}"));
        Err(state.fault("event", self.id))
    }

    fn set_status(&self, status: SpanStatus) -> Result<()> {
        self.context.set_status(status)
    }
    fn finish(&self, error: Option<ErrorStatus>) -> Result<()> {
        self.context.finish(error)
    }
}

async fn observe(name: &str, fault: &Fault) -> Value {
    let trace = Arc::new(Mutex::new(Trace::default()));
    let case = adapter_conformance()
        .iter()
        .find(|case| case.name() == name)
        .unwrap();
    let result = case
        .run(async || {
            let mut state = trace.lock().unwrap();
            state.next += 1;
            let id = state.next;
            state.order.push(format!("factory:{id}"));
            if fault.factory == Some(id) {
                return Err(state.fault("factory", id));
            }
            Ok(Fixture {
                id,
                memory: Recorder::default(),
                fault,
                trace: trace.clone(),
            })
        })
        .await;
    let state = trace.lock().unwrap();
    let outcome = match result {
        Ok(CaseOutcome::Passed) => json!("passed"),
        Ok(CaseOutcome::Skipped) => json!("skipped"),
        Err(error) => state.outcome(&error),
    };
    json!({"outcome": outcome, "order": state.order, "fixtures": state.fixtures})
}

const RECORDS: &str = "merges attributes and records ordered events";
const MULTI_HOP: &str = "propagates across fresh adapters and multiple hops";
const FALLBACK: &str = "absent and unknown carriers produce recorded roots";

#[test]
fn fixture_errors_preserve_causes_and_close_in_reverse_acquisition_order() {
    let fault = Fault {
        span_read: Some(3),
        close: vec![3, 2, 1],
        ..Fault::default()
    };
    let result = observe(MULTI_HOP, &fault).now_or_never().unwrap();
    assert_eq!(
        result["outcome"],
        json!({
            "cleanup": "close:1", "body": {
                "cleanup": "close:2", "body": {
                    "cleanup": "close:3", "body": {"failure": "spans:3"}
                }
            }
        })
    );
    assert_eq!(
        result["order"],
        json!([
            "factory:1",
            "factory:2",
            "factory:3",
            "spans:2",
            "spans:3",
            "close:3",
            "close:2",
            "close:1"
        ])
    );
}

#[test]
fn omitted_fallback_records_fail_the_case_and_release_the_fixture() {
    let fault = Fault {
        empty_spans: true,
        ..Fault::default()
    };
    let result = observe(FALLBACK, &fault).now_or_never().unwrap();
    assert_eq!(
        result["outcome"],
        json!({"check": "fallback root count: expected 3, got 0"})
    );
    assert_eq!(result["order"], json!(["factory:1", "spans:1", "close:1"]));
}

#[test]
fn observe_fixture_waits_for_read_and_close_and_drops_on_cancellation() {
    use std::cell::{Cell, RefCell};

    struct Gated<'a> {
        log: &'a RefCell<Vec<&'static str>>,
        permit: &'a Cell<u8>,
        memory: Recorder,
    }

    impl AdapterFixture for Gated<'_> {
        fn context(&self) -> TelemetryContext {
            self.memory.context()
        }

        async fn read_spans(&self) -> Result<Vec<SpanSnapshot>> {
            self.log.borrow_mut().push("read");
            poll_fn(|_| {
                if self.permit.get() > 0 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
            Ok(self.memory.span_snapshots())
        }

        async fn close(self) -> Result<()> {
            self.log.borrow_mut().push("close");
            poll_fn(|_| {
                if self.permit.get() > 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
            self.log.borrow_mut().push("closed");
            Ok(())
        }
    }

    impl Drop for Gated<'_> {
        fn drop(&mut self) {
            self.log.borrow_mut().push("drop");
        }
    }

    let case = adapter_conformance()
        .iter()
        .find(|case| case.name() == RECORDS)
        .unwrap();
    for stop in 0..=2 {
        let permit = Cell::new(0);
        let log = RefCell::new(Vec::new());
        let mut future = Box::pin(case.run(async || {
            log.borrow_mut().push("factory");
            Ok(Gated {
                log: &log,
                permit: &permit,
                memory: Recorder::default(),
            })
        }));
        let mut context = Context::from_waker(Waker::noop());
        assert!(log.borrow().is_empty());
        assert!(future.as_mut().poll(&mut context).is_pending());
        assert_eq!(*log.borrow(), ["factory", "read"]);
        if stop >= 1 {
            permit.set(1);
            assert!(future.as_mut().poll(&mut context).is_pending());
            assert_eq!(*log.borrow(), ["factory", "read", "close"]);
        }
        if stop == 2 {
            permit.set(2);
            assert!(matches!(
                future.as_mut().poll(&mut context),
                Poll::Ready(Ok(CaseOutcome::Passed))
            ));
        }
        drop(future);
        let expected = [
            &["factory", "read", "drop"][..],
            &["factory", "read", "close", "drop"],
            &["factory", "read", "close", "closed", "drop"],
        ];
        assert_eq!(log.into_inner(), expected[stop]);
    }
}

#[test]
#[ignore = "replayed against the frozen Pi package by replay_telemetry_testing.py"]
fn observe_pi_1_6_1_telemetry_testing() {
    let Some(path) = std::env::var_os("OPI_TELEMETRY_TESTING_INPUT") else {
        panic!("set OPI_TELEMETRY_TESTING_INPUT to telemetry-testing.json");
    };
    let input: Input = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cases: Vec<_> = adapter_conformance()
        .iter()
        .map(|case| {
            json!({
                "group": case.group(), "name": case.name(),
            })
        })
        .collect();
    let normal: Vec<_> = adapter_conformance()
        .iter()
        .map(|case| {
            observe(case.name(), &Fault::default())
                .now_or_never()
                .unwrap()
        })
        .collect();
    let faults: Map<_, _> = input
        .faults
        .iter()
        .map(|scenario| {
            (
                scenario.id.clone(),
                observe(&scenario.case, &scenario.fault)
                    .now_or_never()
                    .unwrap(),
            )
        })
        .collect();
    println!(
        "OPI_TELEMETRY_TESTING {}",
        json!({
            "schema": 1, "runtime": "rust", "cases": cases, "normal": normal, "faults": faults,
            "snapshot": records::snapshot(&input.opaque_carrier),
        })
    );
}
