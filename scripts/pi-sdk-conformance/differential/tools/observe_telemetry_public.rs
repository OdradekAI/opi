//! External consumer linked against the Cargo-reported release libraries.

use opi_telemetry::backend::{ContextBackend, MetricsBackend, SpanBackend};
use opi_telemetry::memory::{Recorder, SpanSnapshot};
use opi_telemetry::render::render_trace;
use opi_telemetry::store::{MetricQuery, StoredEvent, StoredSpan, TraceCursor, TraceQuery};
use opi_telemetry::testing::{AdapterFixture, CaseError, CaseOutcome, adapter_conformance};
use opi_telemetry::{
    AttributeValue, Attributes, ErrorStatus, InstrumentDefinition, MetricKind, Result, SpanOptions,
    SpanStatus, TelemetryCarrier, TelemetryContext, TelemetryError, telemetry_now,
};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::future::{Future, poll_fn};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn render(input: &Value) -> Value {
    let mut results = serde_json::Map::new();
    for (name, data) in input.as_object().unwrap() {
        let spans: Vec<StoredSpan> = serde_json::from_value(data.clone()).unwrap();
        results.insert(name.clone(), render_trace(&spans).into());
    }
    let mut spans: Vec<StoredSpan> = serde_json::from_value(input["round"].clone()).unwrap();
    let span = &mut spans[0];
    span.name = "host-values".into();
    span.ended_ms = f64::INFINITY;
    let value = f64::from_bits(0x4314_f0f2_653b_3771);
    span.attributes = Attributes::from([
        ("value".into(), AttributeValue::Number(value)),
        (
            "list".into(),
            AttributeValue::Numbers(vec![value, f64::INFINITY, f64::NAN]),
        ),
    ]);
    span.events = vec![
        StoredEvent {
            name: "nan".into(),
            time_ms: f64::NAN,
            attributes: Attributes::new(),
        },
        StoredEvent {
            name: "min".into(),
            time_ms: f64::NEG_INFINITY,
            attributes: Attributes::new(),
        },
    ];
    results.insert("host_values".into(), render_trace(&spans).into());
    Value::Object(results)
}

fn carrier(id: &str) -> TelemetryCarrier {
    TelemetryCarrier::from([
        ("pi-memory-scope".into(), "external".into()),
        ("pi-memory-span".into(), "anchor".into()),
        ("pi-memory-trace".into(), id.into()),
    ])
}

fn query(ids: &[Value]) -> Value {
    let recorder = Recorder::default();
    for id in ids {
        let id = id.as_str().unwrap();
        recorder
            .extract(Some(&carrier(id)))
            .start_span(SpanOptions::new(id))
            .unwrap()
            .finish(None)
            .unwrap();
    }
    let first_page = recorder.find_traces(&TraceQuery::default());
    let default_len = first_page.traces.len();
    let mut token = first_page.cursor;
    let mut traces = first_page.traces;
    let mut cursor_shape = true;
    let mut cursor_roundtrip = true;
    let mut replays = 0;
    while let Some(cursor) = token {
        let raw = serde_json::to_string(&cursor).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        let tail = traces.last().unwrap();
        cursor_shape &= value.is_array() && value[1] == tail.trace_id;
        let cursor_copy: TraceCursor = serde_json::from_str(&raw).unwrap();
        cursor_roundtrip &= cursor_copy == cursor;
        let page = recorder.find_traces(&TraceQuery {
            limit: Some(1),
            cursor: Some(cursor_copy),
            ..Default::default()
        });
        traces.extend(page.traces);
        token = page.cursor;
        replays += 1;
        assert!(replays <= ids.len(), "cursor must advance");
    }
    let cursor_bounds: Vec<_> = [("𐀀", "\u{e000}"), ("\u{e000}", "𐀀")]
        .into_iter()
        .map(|(after, current)| {
            let trace = recorder.get_trace(current).unwrap();
            let raw = format!("[{},{}]", trace.spans[0].started_ms, json!(after));
            let cursor: TraceCursor = serde_json::from_str(&raw).unwrap();
            recorder
                .find_traces(&TraceQuery {
                    cursor: Some(cursor),
                    name: Some(current.into()),
                    ..Default::default()
                })
                .traces
                .len()
        })
        .collect();
    let zero = |name: Option<String>| {
        let page = recorder.find_traces(&TraceQuery {
            name,
            limit: Some(0),
            ..Default::default()
        });
        json!([page.traces.len(), page.cursor.is_some()])
    };
    json!({
        "default_length": default_len,
        "pages_cover_all": traces.len() == ids.len() && traces.iter().all(|trace| {
            trace.spans[0].name == trace.trace_id
                && traces.iter().filter(|other| other.trace_id == trace.trace_id).count() == 1
        }),
        "ordered": traces.windows(2).all(|pair| pair[0].spans[0].started_ms >= pair[1].spans[0].started_ms),
        "cursor_shape": cursor_shape, "cursor_roundtrip": cursor_roundtrip, "pages_after_default": replays,
        "cursor_bounds": cursor_bounds,
        "zero_matched": zero(None), "zero_empty": zero(Some("missing".into())),
        "invalid_cursor": (["!", "{}"].map(|raw| serde_json::from_str::<TraceCursor>(raw).is_err())),
    })
}

fn wall() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64
}

fn clock() -> Value {
    let recorder = Recorder::default();
    let before = wall();
    let anchored_before = telemetry_now();
    let owner = recorder
        .context()
        .start_span(SpanOptions::new("clock"))
        .unwrap();
    std::thread::sleep(Duration::from_millis(3));
    owner
        .span()
        .add_event("elapsed", &Attributes::new())
        .unwrap();
    let counter = recorder
        .context()
        .metrics()
        .counter(InstrumentDefinition::new(
            "clock-count",
            MetricKind::Counter,
        ))
        .unwrap();
    counter.add(1.0, &Attributes::new()).unwrap();
    owner.finish(None).unwrap();
    let anchored_after = telemetry_now();
    let after = wall();
    let trace = &recorder.find_traces(&TraceQuery::default()).traces[0];
    let span = &trace.spans[0];
    let interval = recorder.find_metrics(&MetricQuery {
        name: "clock-count".into(),
        ..Default::default()
    })[0]
        .interval_ms;
    json!({"before": before, "after": after, "start": span.started_ms, "end": span.ended_ms,
        "event": span.events[0].time_ms, "interval": interval,
        "anchoredBefore": anchored_before, "anchoredAfter": anchored_after})
}

#[derive(Debug, Clone)]
struct Fault {
    phase: String,
    inner: Recorder,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Fault {
    fn check(&self, name: &str) -> Result<()> {
        self.calls.lock().unwrap().push(name.into());
        if self.phase == name {
            return Err(TelemetryError::new(io::Error::other(format!(
                "host-{name}"
            ))));
        }
        Ok(())
    }
}

impl ContextBackend for Fault {
    fn start_span(&self, opts: &SpanOptions) -> Result<Arc<dyn SpanBackend>> {
        self.check("start")?;
        Ok(Arc::new(WriteFault {
            inner: self.inner.context().backend().start_span(opts)?,
            fault: self.clone(),
        }))
    }
    fn metrics(&self) -> Arc<dyn MetricsBackend> {
        self.inner.context().backend().metrics()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Debug)]
struct WriteFault {
    inner: Arc<dyn SpanBackend>,
    fault: Fault,
}

impl ContextBackend for WriteFault {
    fn start_span(&self, opts: &SpanOptions) -> Result<Arc<dyn SpanBackend>> {
        self.inner.start_span(opts)
    }
    fn metrics(&self) -> Arc<dyn MetricsBackend> {
        self.inner.metrics()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SpanBackend for WriteFault {
    fn set_attributes(&self, attributes: &Attributes) -> Result<()> {
        self.fault.check("attributes")?;
        self.inner.set_attributes(attributes)
    }
    fn add_event(&self, name: &str, attrs: &Attributes) -> Result<()> {
        self.fault.check("event")?;
        self.inner.add_event(name, attrs)
    }
    fn set_status(&self, status: SpanStatus) -> Result<()> {
        self.fault.check("status")?;
        self.inner.set_status(status)
    }
    fn finish(&self, error: Option<ErrorStatus>) -> Result<()> {
        self.fault.check("finish")?;
        self.inner.finish(error)
    }
}

fn direct() -> Value {
    let rows: Vec<_> = ["none", "start", "attributes", "event", "status", "finish"].into_iter().map(|phase| {
        let memory = Recorder::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let context = TelemetryContext::new(Arc::new(Fault { phase: phase.into(), inner: memory.clone(), calls: calls.clone() }));
        let run = || {
            let owner = context.start_span(SpanOptions::new("direct"))?;
            calls.lock().unwrap().push("body".into());
            owner.span().set_attributes(&Attributes::from([("visible".into(), AttributeValue::Boolean(true))]))?;
            owner.span().add_event("ready", &Attributes::new())?;
            owner.span().set_status(SpanStatus::Ok)?;
            owner.finish(None)
        };
        let (error, source) = match run() {
            Ok(()) => (None, true),
            Err(error) => (Some(error.to_string()), std::error::Error::source(&error).unwrap().is::<io::Error>()),
        };
        let spans = memory.spans();
        json!({ "phase": phase, "order": *calls.lock().unwrap(), "error": error, "source": source,
            "records": spans.iter().map(|record| json!({
                "settled": record.end_sequence.is_some(), "status": status_name(&record.status),
                "attributes": record.attributes.len(), "events": record.events.len()
            })).collect::<Vec<_>>() })
    }).collect();
    json!(rows)
}

struct FileFixture {
    recorder: Recorder,
    path: PathBuf,
    file: Mutex<Option<File>>,
    order: Arc<Mutex<Vec<String>>>,
    fault: &'static str,
}

impl AdapterFixture for FileFixture {
    fn context(&self) -> TelemetryContext {
        self.recorder.context()
    }

    async fn read_spans(&self) -> Result<Vec<SpanSnapshot>> {
        let reached = self.recorder.span_snapshots();
        self.order.lock().unwrap().push("flush:begin".into());
        yield_once().await;
        if matches!(self.fault, "flush" | "both") {
            self.order.lock().unwrap().push("flush:error".into());
            return Err(TelemetryError::new(io::Error::other("flush-marker")));
        }
        let rows: Vec<_> = reached
            .iter()
            .filter(|record| record.record.end_sequence.is_some())
            .map(|record| {
                json!({ "name": record.record.name, "status": status_name(&record.record.status),
                "events": record.record.events.iter().map(|e| &e.name).collect::<Vec<_>>() })
            })
            .collect();
        let output = serde_json::to_vec(&rows).unwrap();
        if std::fs::read(&self.path).is_ok_and(|data| data == output) {
            self.order.lock().unwrap().push("flush:unchanged".into());
        } else {
            let mut writer = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&self.path)
                .map_err(TelemetryError::new)?;
            writer
                .write_all(&output)
                .and_then(|()| writer.sync_all())
                .map_err(TelemetryError::new)?;
            *self.file.lock().unwrap() = Some(writer);
            self.order.lock().unwrap().push("flush:commit".into());
        }
        Ok(reached)
    }

    async fn close(self) -> Result<()> {
        self.order.lock().unwrap().push("close:begin".into());
        yield_once().await;
        if matches!(self.fault, "close" | "both") {
            Err(TelemetryError::new(io::Error::other("close-marker")))
        } else {
            Ok(())
        }
    }
}

impl Drop for FileFixture {
    fn drop(&mut self) {
        drop(self.file.get_mut().unwrap().take());
        self.order.lock().unwrap().push("release".into());
    }
}

async fn yield_once() {
    let mut first = true;
    poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
}

fn status_name(status: &SpanStatus) -> &'static str {
    match status {
        SpanStatus::Ok => "ok",
        SpanStatus::Error { .. } => "error",
    }
}

fn failure(error: &CaseError, causes: &mut Vec<String>) {
    match error {
        CaseError::Operation(err) | CaseError::Cleanup(err) => {
            assert!(std::error::Error::source(err).unwrap().is::<io::Error>());
            causes.push(err.to_string());
        }
        CaseError::BodyAndCleanup { body, cleanup } => {
            failure(body, causes);
            assert!(
                std::error::Error::source(cleanup)
                    .unwrap()
                    .is::<io::Error>()
            );
            causes.push(cleanup.to_string());
        }
        _ => panic!("unexpected conformance failure: {error}"),
    }
}

fn output_file(path: &Path) -> Value {
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).unwrap(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => json!([]),
        Err(error) => panic!("{error}"),
    }
}

fn export(dir: &Path) -> Value {
    let test = adapter_conformance()
        .into_iter()
        .find(|test| test.name().starts_with("admits once synchronously"))
        .unwrap();
    let rows: Vec<_> = [
        "none",
        "flush",
        "close",
        "both",
        "cancel-flush",
        "cancel-close",
    ]
    .into_iter()
    .map(|fault| {
        let path = dir.join(format!("rust-{fault}.json"));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut run = Box::pin(test.run(async || {
            Ok(FileFixture {
                recorder: Recorder::default(),
                path: path.clone(),
                file: Mutex::new(None),
                order: order.clone(),
                fault,
            })
        }));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(cx).is_pending());
        let pending_export = output_file(&path);
        let terminal = match fault {
            "cancel-flush" => None,
            "cancel-close" => {
                assert!(run.as_mut().poll(cx).is_pending());
                assert_eq!(order.lock().unwrap().last().unwrap(), "close:begin");
                None
            }
            _ => {
                assert!(run.as_mut().poll(cx).is_pending());
                match run.as_mut().poll(cx) {
                    Poll::Ready(output) => Some(output),
                    Poll::Pending => panic!("fixture left pending after close"),
                }
            }
        };
        drop(run);
        let mut causes = Vec::new();
        let outcome = match terminal {
            Some(Ok(CaseOutcome::Passed)) => "passed",
            Some(Err(error)) => {
                failure(&error, &mut causes);
                "failed"
            }
            Some(Ok(CaseOutcome::Skipped)) => panic!("fixture skipped"),
            None => "cancelled",
        };
        json!({"fault": fault, "outcome": outcome, "order": *order.lock().unwrap(),
            "before_commit": pending_export, "committed": output_file(&path), "causes": causes})
    })
    .collect();
    json!(rows)
}

fn status_wire() -> Value {
    let recorder = Recorder::default();
    let owner = recorder
        .context()
        .start_span(SpanOptions::new("status-only"))
        .unwrap();
    owner
        .span()
        .set_status(SpanStatus::Error { error: None })
        .unwrap();
    owner.finish(None).unwrap();
    let mut recorded = recorder
        .find_traces(&TraceQuery::default())
        .traces
        .remove(0)
        .spans
        .remove(0);
    recorded.id = "status-only".into();
    recorded.trace_id = "local".into();
    recorded.started_ms = 0.0;
    recorded.ended_ms = 1.0;
    json!(recorded)
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let input: Value =
        serde_json::from_slice(&std::fs::read(args.next().unwrap()).unwrap()).unwrap();
    let dir = PathBuf::from(args.next().unwrap());
    if let Some(path) = args.next() {
        let span = serde_json::from_slice::<StoredSpan>(&std::fs::read(path).unwrap()).unwrap();
        println!("{}", json!({ "text": render_trace(&[span]) }));
        return;
    }
    println!(
        "{}",
        json!({
            "render": render(&input["render"]), "query": query(input["ids"].as_array().unwrap()),
            "clock": clock(), "direct": direct(), "export": export(&dir), "status_wire": status_wire()
        })
    );
}
