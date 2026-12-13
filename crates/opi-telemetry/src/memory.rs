//! In-memory snapshots, queries, and propagation for tests and small diagnostic sessions.
//! The recorder retains its observations until it is dropped.

use crate::backend::{ContextBackend, InstrumentBackend, MetricsBackend, SpanBackend};
use crate::clock::{round_ms, wall_time_ms};
use crate::store::{
    MetricQuery, StoredEvent, StoredLink, StoredMetric, StoredSpan, StoredTrace, TraceCursor,
    TracePage, TraceQuery, attributes_match, in_range,
};
use crate::{
    Attributes, ErrorStatus, InstrumentDefinition, Result, SpanLink, SpanOptions, SpanStatus,
    TelemetryCarrier, TelemetryContext, telemetry_now,
};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const SCOPE: &str = "pi-memory-scope";
const SPAN: &str = "pi-memory-span";
const TRACE: &str = "pi-memory-trace";

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedEvent {
    pub name: String,
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedSpan {
    /// Local to one recorder, in start order.
    pub id: usize,
    pub parent_id: Option<usize>,
    pub name: String,
    pub attributes: Attributes,
    pub events: Vec<RecordedEvent>,
    pub status: SpanStatus,
    /// Completion order, independent of start order. None means unfinished.
    pub end_sequence: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedMeasurement {
    pub definition: InstrumentDefinition,
    pub value: f64,
    pub attributes: Attributes,
    /// A histogram's explicit context, only when owned by this recorder.
    pub span_id: Option<usize>,
}

/// A detached span record with adapter identities. Open spans are included
/// and have no completion sequence in their record.
#[derive(Clone, Debug, PartialEq)]
pub struct SpanSnapshot {
    pub record: RecordedSpan,
    pub context: TelemetryCarrier,
    pub parent_context: Option<TelemetryCarrier>,
    pub links: Vec<RecordedLink>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedLink {
    pub context: TelemetryCarrier,
    pub attributes: Attributes,
}

/// A detached measurement with its explicit histogram context, when known.
/// The carrier can refer to a span in another recorder.
#[derive(Clone, Debug, PartialEq)]
pub struct MeasurementSnapshot {
    pub record: RecordedMeasurement,
    pub context: Option<TelemetryCarrier>,
}

#[derive(Debug)]
struct Entry {
    identity: MemoryIdentity,
    parent: Option<MemoryIdentity>,
    name: String,
    started_ms: f64,
    ended_ms: f64,
    attributes: Attributes,
    events: Vec<StoredEvent>,
    links: Vec<MemoryLink>,
    status: SpanStatus,
    clock: Instant,
    end_sequence: Option<usize>,
    explicit_status: bool,
}

impl Entry {
    fn recorded(&self, id: usize) -> RecordedSpan {
        RecordedSpan {
            id,
            parent_id: self
                .parent
                .as_ref()
                .and_then(|parent| parent.local_id(&self.identity.scope)),
            name: self.name.clone(),
            attributes: self.attributes.clone(),
            events: self
                .events
                .iter()
                .map(|event| RecordedEvent {
                    name: event.name.clone(),
                    attributes: event.attributes.clone(),
                })
                .collect(),
            status: self.status.clone(),
            end_sequence: self.end_sequence,
        }
    }

    fn stored(&self) -> StoredSpan {
        StoredSpan {
            id: self.identity.span_id(),
            trace_id: self.identity.trace.clone(),
            parent_id: self.parent.as_ref().map(MemoryIdentity::span_id),
            name: self.name.clone(),
            started_ms: self.started_ms,
            ended_ms: self.ended_ms,
            attributes: self.attributes.clone(),
            events: self.events.clone(),
            links: self
                .links
                .iter()
                .map(|link| StoredLink {
                    trace_id: link.identity.trace.clone(),
                    span_id: link.identity.span_id(),
                    attributes: link.attributes.clone(),
                })
                .collect(),
            status: self.status.clone(),
        }
    }
}

#[derive(Debug)]
struct TimedMeasurement {
    interval_ms: f64,
    measurement: MeasurementSnapshot,
}

#[derive(Debug, Default)]
struct State {
    spans: Vec<Entry>,
    measurements: Vec<TimedMeasurement>,
    next_end: usize,
}

#[derive(Debug)]
struct Recording {
    scope: String,
    state: Mutex<State>,
}

/// Cloneable recorder handle. All getters copy data; editing a returned snapshot
/// cannot change a live observation. Independent instances never share state.
#[derive(Clone, Debug)]
pub struct Recorder {
    recording: Arc<Recording>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            recording: Arc::new(Recording {
                scope: uuid::Uuid::new_v4().to_string(),
                state: Mutex::default(),
            }),
        }
    }
}

impl Recorder {
    pub fn context(&self) -> TelemetryContext {
        TelemetryContext::new(Arc::new(MemoryContext {
            recorder: self.clone(),
            identity: None,
            live_id: None,
        }))
    }

    /// Create an explicit parent in this recorder using an owned copy of the
    /// carrier's identity. Missing or unrecognized carriers use the root.
    pub fn extract(&self, carrier: Option<&TelemetryCarrier>) -> TelemetryContext {
        TelemetryContext::new(Arc::new(MemoryContext {
            recorder: self.clone(),
            identity: carrier.and_then(MemoryIdentity::from_carrier),
            live_id: None,
        }))
    }

    pub fn spans(&self) -> Vec<RecordedSpan> {
        self.state()
            .spans
            .iter()
            .enumerate()
            .map(|(id, entry)| entry.recorded(id))
            .collect()
    }

    /// Read spans in start order, including opaque parent and link identities.
    pub fn span_snapshots(&self) -> Vec<SpanSnapshot> {
        self.state()
            .spans
            .iter()
            .enumerate()
            .map(|(id, entry)| SpanSnapshot {
                record: entry.recorded(id),
                context: entry.identity.carrier(),
                parent_context: entry.parent.as_ref().map(MemoryIdentity::carrier),
                links: entry
                    .links
                    .iter()
                    .map(|link| RecordedLink {
                        context: link.identity.carrier(),
                        attributes: link.attributes.clone(),
                    })
                    .collect(),
            })
            .collect()
    }

    pub fn measurements(&self) -> Vec<RecordedMeasurement> {
        self.state()
            .measurements
            .iter()
            .map(|sample| sample.measurement.record.clone())
            .collect()
    }

    /// Read measurements in recording order with their explicit contexts.
    pub fn measurement_snapshots(&self) -> Vec<MeasurementSnapshot> {
        self.state()
            .measurements
            .iter()
            .map(|sample| sample.measurement.clone())
            .collect()
    }

    /// Read the settled spans of this trace recorded by this recorder.
    pub fn get_trace(&self, trace_id: &str) -> Option<StoredTrace> {
        let spans = self.settled_spans(Some(trace_id));
        (!spans.is_empty()).then(|| StoredTrace {
            trace_id: trace_id.to_owned(),
            spans,
        })
    }

    /// Query complete settled snapshots, newest trace first.
    pub fn find_traces(&self, query: &TraceQuery) -> TracePage {
        let mut groups: BTreeMap<String, Vec<StoredSpan>> = BTreeMap::new();
        for span in self.settled_spans(None) {
            groups.entry(span.trace_id.clone()).or_default().push(span);
        }
        let mut traces: Vec<_> = groups
            .into_iter()
            .filter_map(|(trace_id, spans)| {
                let first = &spans[0];
                let start = first.started_ms;
                let matches = query.name.as_ref().is_none_or(|name| name == &first.name)
                    && in_range(start, query.start_min, query.start_max)
                    && query.cursor.as_ref().is_none_or(|TraceCursor(time, id)| {
                        start < *time || (start == *time && compare_ids(&trace_id, id).is_gt())
                    })
                    && (!query.errors
                        || spans
                            .iter()
                            .any(|span| matches!(span.status, SpanStatus::Error { .. })))
                    && spans
                        .iter()
                        .any(|span| attributes_match(&span.attributes, &query.attributes));
                matches.then_some(StoredTrace { trace_id, spans })
            })
            .collect();
        traces.sort_by(|left, right| {
            right.spans[0]
                .started_ms
                .total_cmp(&left.spans[0].started_ms)
                .then_with(|| compare_ids(&left.trace_id, &right.trace_id))
        });
        let limit = query.limit.unwrap_or(20);
        let cursor = if limit > 0 && traces.len() > limit {
            let last = &traces[limit - 1];
            Some(TraceCursor(last.spans[0].started_ms, last.trace_id.clone()))
        } else {
            None
        };
        traces.truncate(limit);
        TracePage { traces, cursor }
    }

    /// Query raw measurements in recording order as count-one interval rows.
    pub fn find_metrics(&self, query: &MetricQuery) -> Vec<StoredMetric> {
        self.state()
            .measurements
            .iter()
            .filter(|sample| {
                sample.measurement.record.definition.name == query.name
                    && in_range(sample.interval_ms, query.start_min, query.start_max)
                    && attributes_match(&sample.measurement.record.attributes, &query.attributes)
            })
            .map(|sample| {
                let measurement = &sample.measurement.record;
                StoredMetric {
                    interval_ms: sample.interval_ms,
                    name: measurement.definition.name.clone(),
                    kind: measurement.definition.kind,
                    unit: measurement.definition.unit.clone(),
                    attributes: measurement.attributes.clone(),
                    count: 1,
                    sum: measurement.value,
                    min: measurement.value,
                    max: measurement.value,
                }
            })
            .collect()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.recording.state.lock().expect("recorder poisoned")
    }

    fn settled_spans(&self, trace_id: Option<&str>) -> Vec<StoredSpan> {
        let mut spans: Vec<_> = self
            .state()
            .spans
            .iter()
            .filter(|entry| {
                entry.end_sequence.is_some()
                    && trace_id.is_none_or(|trace_id| entry.identity.trace == trace_id)
            })
            .map(Entry::stored)
            .collect();
        spans.sort_by(|a, b| {
            a.started_ms
                .total_cmp(&b.started_ms)
                .then_with(|| compare_ids(&a.id, &b.id))
        });
        spans
    }
}

// Carrier IDs are opaque. Match the UTF-16 ordering used by Pi and its cursors.
fn compare_ids(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

#[derive(Clone, Debug)]
struct MemoryIdentity {
    scope: String,
    span: String,
    trace: String,
}

impl MemoryIdentity {
    fn from_carrier(carrier: &TelemetryCarrier) -> Option<Self> {
        Some(Self {
            scope: carrier.get(SCOPE)?.clone(),
            span: carrier.get(SPAN)?.clone(),
            trace: carrier.get(TRACE)?.clone(),
        })
    }

    fn carrier(&self) -> TelemetryCarrier {
        TelemetryCarrier::from([
            (SCOPE.into(), self.scope.clone()),
            (SPAN.into(), self.span.clone()),
            (TRACE.into(), self.trace.clone()),
        ])
    }

    fn span_id(&self) -> String {
        format!("{}:{}", self.scope, self.span)
    }

    fn local_id(&self, scope: &str) -> Option<usize> {
        if self.scope == scope {
            self.span.parse().ok()
        } else {
            None
        }
    }
}

#[derive(Debug)]
struct MemoryLink {
    identity: MemoryIdentity,
    attributes: Attributes,
}

impl MemoryLink {
    fn from_link(link: &SpanLink) -> Option<Self> {
        let target = link
            .context
            .backend()
            .as_any()
            .downcast_ref::<MemoryContext>()?;
        Some(Self {
            identity: target.identity.clone()?,
            attributes: link.attributes.clone(),
        })
    }
}

#[derive(Debug)]
struct MemoryContext {
    recorder: Recorder,
    identity: Option<MemoryIdentity>,
    live_id: Option<usize>,
}

impl ContextBackend for MemoryContext {
    fn start_span(&self, options: &SpanOptions) -> Result<Arc<dyn SpanBackend>> {
        self.start_span_with_links(options, &[])
    }

    fn start_span_with_links(
        &self,
        options: &SpanOptions,
        links: &[SpanLink],
    ) -> Result<Arc<dyn SpanBackend>> {
        let links = links.iter().filter_map(MemoryLink::from_link).collect();
        let mut state = self.recorder.state();
        if self
            .live_id
            .is_some_and(|id| state.spans[id].end_sequence.is_some())
        {
            return Ok(crate::noop::Noop::with_metrics(self.metrics()));
        }
        let id = state.spans.len();
        let scope = &self.recorder.recording.scope;
        let parent = self.identity.as_ref();
        let identity = MemoryIdentity {
            scope: scope.clone(),
            span: id.to_string(),
            trace: parent.map_or_else(|| format!("{scope}:{id}"), |parent| parent.trace.clone()),
        };
        let started_ms = telemetry_now();
        state.spans.push(Entry {
            identity: identity.clone(),
            parent: parent.cloned(),
            name: options.name.clone(),
            started_ms,
            ended_ms: started_ms,
            attributes: options.attributes.clone(),
            events: Vec::new(),
            links,
            status: SpanStatus::Ok,
            clock: Instant::now(),
            end_sequence: None,
            explicit_status: false,
        });
        Ok(Arc::new(Self {
            recorder: self.recorder.clone(),
            identity: Some(identity),
            live_id: Some(id),
        }))
    }

    fn inject(&self) -> Result<Option<TelemetryCarrier>> {
        Ok(self.identity.as_ref().map(MemoryIdentity::carrier))
    }

    fn metrics(&self) -> Arc<dyn MetricsBackend> {
        Arc::new(self.recorder.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl MemoryContext {
    fn local_id(&self) -> Option<usize> {
        self.identity
            .as_ref()?
            .local_id(&self.recorder.recording.scope)
    }

    fn update(&self, f: impl FnOnce(&mut Entry)) {
        let mut state = self.recorder.state();
        if let Some(id) = self.live_id {
            let entry = &mut state.spans[id];
            if entry.end_sequence.is_none() {
                f(entry);
            }
        }
    }
}

impl SpanBackend for MemoryContext {
    fn add_link(&self, link: &SpanLink) -> Result<()> {
        if let Some(link) = MemoryLink::from_link(link) {
            self.update(|entry| entry.links.push(link));
        }
        Ok(())
    }

    fn set_attributes(&self, attributes: &Attributes) -> Result<()> {
        self.update(|entry| entry.attributes.extend(attributes.clone()));
        Ok(())
    }
    fn add_event(&self, name: &str, attributes: &Attributes) -> Result<()> {
        self.update(|entry| {
            entry.events.push(StoredEvent {
                name: name.into(),
                time_ms: round_ms(entry.clock.elapsed().as_secs_f64() * 1_000.0),
                attributes: attributes.clone(),
            })
        });
        Ok(())
    }
    fn set_status(&self, status: SpanStatus) -> Result<()> {
        self.update(|entry| {
            entry.status = status;
            entry.explicit_status = true;
        });
        Ok(())
    }
    fn finish(&self, error: Option<ErrorStatus>) -> Result<()> {
        let mut state = self.recorder.state();
        if let Some(id) = self.live_id {
            let sequence = state.next_end;
            let entry = &mut state.spans[id];
            if entry.end_sequence.is_none() {
                if !entry.explicit_status
                    && let Some(error) = error
                {
                    entry.status = SpanStatus::Error { error: Some(error) };
                }
                entry.ended_ms =
                    round_ms(entry.started_ms + entry.clock.elapsed().as_secs_f64() * 1_000.0);
                entry.end_sequence = Some(sequence);
                state.next_end += 1;
            }
        }
        Ok(())
    }
}

impl MetricsBackend for Recorder {
    fn instrument(&self, definition: &InstrumentDefinition) -> Result<Arc<dyn InstrumentBackend>> {
        Ok(Arc::new(MemoryInstrument {
            recorder: self.clone(),
            definition: definition.clone(),
        }))
    }
}

#[derive(Debug)]
struct MemoryInstrument {
    recorder: Recorder,
    definition: InstrumentDefinition,
}
impl InstrumentBackend for MemoryInstrument {
    fn record(
        &self,
        value: f64,
        attributes: &Attributes,
        context: Option<&TelemetryContext>,
    ) -> Result<()> {
        let context =
            context.and_then(|ctx| ctx.backend().as_any().downcast_ref::<MemoryContext>());
        let span_id = context
            .filter(|ctx| Arc::ptr_eq(&ctx.recorder.recording, &self.recorder.recording))
            .and_then(MemoryContext::local_id);
        self.recorder.state().measurements.push(TimedMeasurement {
            interval_ms: (wall_time_ms() / 10_000.0).floor() * 10_000.0,
            measurement: MeasurementSnapshot {
                record: RecordedMeasurement {
                    definition: self.definition.clone(),
                    value,
                    attributes: attributes.clone(),
                    span_id,
                },
                context: context
                    .and_then(|ctx| ctx.identity.as_ref())
                    .map(MemoryIdentity::carrier),
            },
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_cursor_uses_id_to_page_tied_starts() {
        let recorder = Recorder::default();
        for name in ["first", "second", "third"] {
            recorder
                .context()
                .start_span(SpanOptions::new(name))
                .unwrap()
                .finish(None)
                .unwrap();
        }
        for entry in &mut recorder.state().spans {
            entry.started_ms = 1000.0;
            entry.ended_ms = 1001.0;
        }
        let mut query = TraceQuery {
            limit: Some(1),
            ..Default::default()
        };
        for name in ["first", "second", "third"] {
            let page = recorder.find_traces(&query);
            assert_eq!(page.traces.len(), 1);
            assert_eq!(page.traces[0].spans[0].name, name);
            query.cursor = page.cursor;
        }
        assert!(query.cursor.is_none());
    }

    #[test]
    fn tied_trace_ids_and_cursors_use_utf16_order() {
        let recorder = Recorder::default();
        for id in ["\u{e000}", "a", "\u{10000}"] {
            let carrier = TelemetryCarrier::from([
                (SCOPE.into(), "external".into()),
                (SPAN.into(), "parent".into()),
                (TRACE.into(), id.into()),
            ]);
            recorder
                .extract(Some(&carrier))
                .start_span(SpanOptions::new(id))
                .unwrap()
                .finish(None)
                .unwrap();
        }
        for entry in &mut recorder.state().spans {
            entry.started_ms = 1_700_000_000_001.125;
            entry.ended_ms = 1_700_000_000_002.125;
        }
        let mut query = TraceQuery {
            limit: Some(1),
            ..Default::default()
        };
        for id in ["a", "\u{10000}", "\u{e000}"] {
            let page = recorder.find_traces(&query);
            assert_eq!(page.traces.len(), 1);
            assert_eq!(page.traces[0].trace_id, id);
            query.cursor = page.cursor.map(|cursor| {
                let serialized = serde_json::to_string(&cursor).unwrap();
                assert_eq!(
                    serde_json::from_str::<(f64, String)>(&serialized).unwrap(),
                    (page.traces[0].spans[0].started_ms, id.into())
                );
                serde_json::from_str(&serialized).unwrap()
            });
        }
        assert!(query.cursor.is_none());
    }
}
