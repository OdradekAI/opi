//! In-memory Telemetry observations through the public API.

use opi_telemetry::memory::Recorder;
use opi_telemetry::render::render_trace;
use opi_telemetry::store::{MetricQuery, StoredSpan, StoredTrace, TraceQuery};
use opi_telemetry::{
    AttributeValue, Attributes, ErrorStatus, InstrumentDefinition, MetricKind, SpanLink,
    SpanOptions, SpanOwner, SpanStatus, TelemetryCarrier, TelemetryContext,
};
use serde_json::{Value, json};

const SCOPE: &str = "pi-memory-scope";
const SPAN: &str = "pi-memory-span";
const TRACE: &str = "pi-memory-trace";

fn inject(owner: &SpanOwner) -> TelemetryCarrier {
    owner.context().inject().unwrap().unwrap()
}

fn span_id(carrier: &TelemetryCarrier) -> String {
    format!("{}:{}", carrier[SCOPE], carrier[SPAN])
}

fn name(trace: &StoredTrace) -> &str {
    &trace.spans[0].name
}

fn receiver_observation(carrier: &TelemetryCarrier) -> Value {
    let receiver = Recorder::default();
    let continuation = receiver.extract(Some(carrier));
    let echoed = continuation.inject().unwrap().unwrap();
    let owner = continuation
        .start_span(SpanOptions::new("receiver"))
        .unwrap();
    let child_carrier = inject(&owner);
    owner.finish(None).unwrap();
    let trace = receiver.get_trace(&carrier[TRACE]).unwrap();
    json!({
        "carrier_retained": echoed == *carrier,
        "trace_retained": trace.trace_id == carrier[TRACE],
        "parent_retained": trace.spans[0].parent_id.as_deref() == Some(span_id(carrier).as_str()),
        "foreign_parent_not_local": receiver.spans()[0].parent_id.is_none(),
        "child_scope_is_local": child_carrier[SCOPE] != carrier[SCOPE],
    })
}

fn observations() -> Value {
    let sender = Recorder::default();
    let caller = sender
        .context()
        .start_span(SpanOptions::new("caller"))
        .unwrap();
    let caller_carrier = inject(&caller);
    let caller_context = caller.context();
    caller.finish(None).unwrap();

    let receiver = Recorder::default();
    let root = receiver.context();
    let cache = root.start_span(SpanOptions::new("cache")).unwrap();
    let cache_carrier = inject(&cache);
    let cache_context = cache.context();
    cache.finish(None).unwrap();
    let mut wire: TelemetryCarrier =
        serde_json::from_slice(&serde_json::to_vec(&caller_carrier).unwrap()).unwrap();
    let remote_parent = receiver.extract(Some(&wire));
    wire.insert(SPAN.into(), "changed-after-extract".into());
    assert_eq!(
        remote_parent.inject().unwrap(),
        Some(caller_carrier.clone())
    );
    let unknown = receiver.extract(Some(&TelemetryCarrier::from([(
        "unknown".into(),
        "format".into(),
    )])));

    let mut options = SpanOptions::new("provider");
    options.attributes.insert("route".into(), "fixture".into());
    let owner = remote_parent
        .start_span_with_links(
            options,
            &[
                SpanLink {
                    context: cache_context,
                    attributes: Attributes::from([("reason".into(), "reuse".into())]),
                },
                SpanLink {
                    context: unknown.clone(),
                    attributes: Attributes::new(),
                },
            ],
        )
        .unwrap();
    let provider_carrier = inject(&owner);
    let span = owner.span();
    span.add_link(&SpanLink {
        context: remote_parent,
        attributes: Attributes::from([("reason".into(), "request".into())]),
    })
    .unwrap();
    span.add_event(
        "payload\nready",
        &Attributes::from([("key\u{7f}".into(), "a\nb".into())]),
    )
    .unwrap();
    span.set_status(SpanStatus::Error {
        error: Some(ErrorStatus {
            name: "HTTP\u{1b}".into(),
            message: "503\nthrottled".into(),
        }),
    })
    .unwrap();
    let context = owner.context();
    let mut options = SpanOptions::new("parse");
    options
        .attributes
        .insert("parsed".into(), AttributeValue::Boolean(true));
    context.start_span(options).unwrap().finish(None).unwrap();
    let id = &caller_carrier[TRACE];
    let while_open = receiver.get_trace(id).unwrap();
    let while_open_names: Vec<_> = while_open.spans.iter().map(|span| &span.name).collect();
    owner.finish(None).unwrap();
    span.add_link(&SpanLink {
        context,
        attributes: Attributes::new(),
    })
    .unwrap();
    span.add_event("late", &Attributes::new()).unwrap();
    let trace = receiver.get_trace(id).unwrap();
    let provider = trace
        .spans
        .iter()
        .find(|span| span.name == "provider")
        .unwrap();
    let parser = trace
        .spans
        .iter()
        .find(|span| span.name == "parse")
        .unwrap();
    let records = receiver.spans();
    let link_targets: Vec<_> = provider
        .links
        .iter()
        .map(|link| {
            let target = if link.span_id == span_id(&cache_carrier)
                && link.trace_id == cache_carrier[TRACE]
            {
                "cache"
            } else if link.span_id == span_id(&caller_carrier)
                && link.trace_id == caller_carrier[TRACE]
            {
                "caller"
            } else {
                panic!("unexpected link identity {link:?}");
            };
            json!({"target": target, "attributes": link.attributes})
        })
        .collect();
    let propagation = json!({
        "carrier_keys": caller_carrier.keys().collect::<Vec<_>>(),
        "settled_target_injection": caller_context.inject().unwrap().as_ref() == Some(&caller_carrier),
        "detached_extraction": true,
        "unknown_is_root": unknown.inject().unwrap().is_none(),
        "noop_is_root": TelemetryContext::noop().inject().unwrap().is_none(),
        "trace_inherited": trace.trace_id == *id && provider_carrier[TRACE] == *id,
        "foreign_parent": provider.parent_id.as_deref() == Some(span_id(&caller_carrier).as_str())
            && records[1].parent_id.is_none(),
        "local_parent": parser.parent_id.as_deref() == Some(span_id(&provider_carrier).as_str())
            && records[2].parent_id == Some(records[1].id),
        "links": link_targets,
    });

    let query = query_observations(&receiver, &trace, while_open_names);
    let render = render_observations(
        trace,
        sender.get_trace(id).unwrap(),
        receiver.get_trace(&cache_carrier[TRACE]).unwrap(),
    );
    json!({"propagation": propagation, "query": query, "render": render})
}

fn query_observations(receiver: &Recorder, trace: &StoredTrace, while_open: Vec<&String>) -> Value {
    let first = &trace.spans[0];
    let mut filtered = TraceQuery {
        name: Some("provider".into()),
        attributes: Attributes::from([("parsed".into(), AttributeValue::Boolean(true))]),
        errors: true,
        start_min: Some(first.started_ms),
        start_max: Some(first.started_ms),
        ..Default::default()
    };
    let matches = receiver.find_traces(&filtered).traces;
    let mut detached = matches[0].clone();
    detached.spans[0].attributes.clear();
    detached.spans[0].links.clear();
    filtered.attributes.insert("route".into(), "fixture".into());
    let split_attributes_excluded = receiver.find_traces(&filtered).traces.is_empty();
    filtered.attributes = Attributes::from([("parsed".into(), "true".into())]);
    let wrong_type_excluded = receiver.find_traces(&filtered).traces.is_empty();
    filtered.attributes.clear();
    filtered.start_min = Some(first.started_ms + 1.0);
    filtered.start_max = None;
    let exclusive_start_excluded = receiver.find_traces(&filtered).traces.is_empty();

    let page1 = receiver.find_traces(&TraceQuery {
        limit: Some(1),
        ..Default::default()
    });
    let page2 = receiver.find_traces(&TraceQuery {
        limit: Some(1),
        cursor: page1.cursor.clone(),
        ..Default::default()
    });
    let mut pages = vec![name(&page1.traces[0]), name(&page2.traces[0])];
    pages.sort();

    let mut def = InstrumentDefinition::new("calls", MetricKind::Counter);
    def.unit = Some("call".into());
    let metrics = receiver.context().metrics();
    let counter = metrics.counter(def).unwrap();
    let retry = Attributes::from([("retry".into(), AttributeValue::Boolean(true))]);
    counter.add(2.0, &retry).unwrap();
    counter.add(3.0, &Attributes::new()).unwrap();
    metrics
        .counter(InstrumentDefinition::new("other", MetricKind::Counter))
        .unwrap()
        .add(9.0, &retry)
        .unwrap();
    let mut metric_query = MetricQuery {
        name: "calls".into(),
        ..Default::default()
    };
    let measurements = receiver.find_metrics(&metric_query);
    metric_query.start_min = Some(measurements[0].interval_ms);
    metric_query.start_max = metric_query.start_min;
    metric_query.attributes = retry;
    let exact = receiver.find_metrics(&metric_query);
    let interval = measurements[0].interval_ms;
    metric_query.start_min = Some(interval + 1.0);
    metric_query.start_max = None;
    json!({
        "while_parent_open": while_open,
        "matched_span_names": matches[0].spans.iter().map(|row| &row.name).collect::<Vec<_>>(),
        "error_count": receiver.find_traces(&TraceQuery { errors: true, ..Default::default() }).traces.len(),
        "split_attributes_excluded": split_attributes_excluded,
        "wrong_type_excluded": wrong_type_excluded,
        "exclusive_start_excluded": exclusive_start_excluded,
        "snapshot_detached": receiver.get_trace(&trace.trace_id).as_ref() == Some(trace),
        "missing_trace": receiver.get_trace("does-not-exist").is_none(),
        "paginated": pages,
        "page2_is_final": page1.cursor.is_some() && page2.cursor.is_none(),
        "metric_rows": measurements.iter().map(|row| json!({
            "name": row.name, "kind": row.kind, "unit": row.unit, "attributes": row.attributes,
            "count": row.count, "sum": row.sum, "min": row.min, "max": row.max,
            "epoch_interval": row.interval_ms > 0.0 && row.interval_ms % 10_000.0 == 0.0,
        })).collect::<Vec<_>>(),
        "metric_exact_interval": exact.iter().map(|row| row.sum).collect::<Vec<_>>(),
        "metric_outside_interval": receiver.find_metrics(&metric_query).is_empty(),
    })
}

fn render_observations(receiver: StoredTrace, sender: StoredTrace, cache: StoredTrace) -> Value {
    let mut spans: Vec<_> = receiver
        .spans
        .into_iter()
        .chain(sender.spans)
        .chain(cache.spans)
        .collect();
    let actual_timing = spans.iter().all(|span| {
        span.started_ms > 0.0
            && span.ended_ms >= span.started_ms
            && span.events.iter().all(|event| {
                event.time_ms >= 0.0 && event.time_ms <= span.ended_ms - span.started_ms + 0.001
            })
    });
    let labels: std::collections::BTreeMap<_, _> = spans
        .iter()
        .map(|span| (span.id.clone(), span.name.clone()))
        .collect();
    let trace_labels = [(receiver.trace_id, "request"), (cache.trace_id, "cache")];
    for span in &mut spans {
        span.id = labels[&span.id].clone();
        span.parent_id = span.parent_id.as_ref().map(|id| labels[id].clone());
        let start = match span.name.as_str() {
            "caller" => 1_000.0,
            "cache" => 1_001.0,
            "provider" => 1_002.0,
            "parse" => 1_003.0,
            name => panic!("unexpected span {name}"),
        };
        span.started_ms = start;
        span.ended_ms = start + 1.125;
        for event in &mut span.events {
            event.time_ms = 0.25;
        }
        for link in &mut span.links {
            link.span_id = labels[&link.span_id].clone();
            link.trace_id = trace_labels
                .iter()
                .find(|(id, _)| id == &link.trace_id)
                .unwrap()
                .1
                .into();
        }
    }
    let receiver_spans: Vec<StoredSpan> = spans
        .iter()
        .filter(|span| matches!(span.name.as_str(), "provider" | "parse"))
        .cloned()
        .collect();
    let mut ordered = spans
        .iter()
        .find(|span| span.name == "cache")
        .unwrap()
        .clone();
    ordered
        .attributes
        .insert("z".into(), AttributeValue::Number(2.0));
    ordered
        .attributes
        .insert("a".into(), AttributeValue::Number(1.0));
    spans.reverse();
    json!({
        "actual_timing": actual_timing,
        "merged": render_trace(&spans),
        "receiver_only": render_trace(&receiver_spans),
        "attribute_order": render_trace(&[ordered]),
    })
}

fn main() {
    let mut args = std::env::args().skip(1);
    let value = match args.next().as_deref() {
        Some("observations") => observations(),
        Some("carrier") => {
            let owner = Recorder::default()
                .context()
                .start_span(SpanOptions::new("sender"))
                .unwrap();
            let carrier = inject(&owner);
            owner.finish(None).unwrap();
            json!(carrier)
        }
        Some("extract") => receiver_observation(
            &serde_json::from_str(&args.next().expect("carrier JSON")).unwrap(),
        ),
        _ => panic!("expected observations, carrier or extract <carrier JSON>"),
    };
    println!("{value}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_parent_and_start_and_runtime_links_survive_settlement() {
        let view = observations()["propagation"].clone();
        for field in [
            "settled_target_injection",
            "detached_extraction",
            "unknown_is_root",
            "noop_is_root",
            "trace_inherited",
            "foreign_parent",
            "local_parent",
        ] {
            assert_eq!(view[field], true, "{field}");
        }
        assert_eq!(
            view["links"],
            json!([
                {"target": "cache", "attributes": {"reason": "reuse"}},
                {"target": "caller", "attributes": {"reason": "request"}},
            ])
        );
    }

    #[test]
    fn settled_store_filters_pages_and_returns_count_one_metrics() {
        let query = observations()["query"].clone();
        assert_eq!(query["while_parent_open"], json!(["parse"]));
        assert_eq!(query["matched_span_names"], json!(["provider", "parse"]));
        assert_eq!(query["error_count"], 1);
        assert_eq!(query["paginated"], json!(["cache", "provider"]));
        assert_eq!(query["metric_exact_interval"], json!([2.0]));
        for condition in [
            "split_attributes_excluded",
            "wrong_type_excluded",
            "exclusive_start_excluded",
            "snapshot_detached",
            "missing_trace",
            "page2_is_final",
            "metric_outside_interval",
        ] {
            assert_eq!(query[condition], true, "{condition}");
        }
    }

    #[test]
    fn stored_trace_rendering_preserves_forest_links_and_escapes_fields() {
        let view = observations()["render"].clone();
        assert_eq!(view["actual_timing"], true);
        let receiver = view["receiver_only"].as_str().unwrap();
        assert_eq!(
            receiver,
            concat!(
                "provider route=\"fixture\" (1.125ms) error HTTP\\u001b: 503\\u000athrottled\n",
                "  · payload\\u000aready key\\u007f=\"a\\nb\" (+0.25ms)\n",
                "  → link trace cache span cache reason=\"reuse\"\n",
                "  → link trace request span caller reason=\"request\"\n",
                "  parse parsed=true (1.125ms)",
            )
        );
        let merged = view["merged"].as_str().unwrap();
        assert!(merged.starts_with("caller (1.125ms)\n  provider"));
        assert!(merged.ends_with("\ncache (1.125ms)"));
        assert_eq!(view["attribute_order"], "cache a=1 z=2 (1.125ms)");
    }

    #[test]
    fn extracts_opaque_external_span_identifiers() {
        let external = TelemetryCarrier::from([
            (SCOPE.into(), "external-recorder".into()),
            (SPAN.into(), "an-opaque-span".into()),
            (TRACE.into(), "an-opaque-trace".into()),
        ]);
        assert_eq!(
            receiver_observation(&external),
            json!({
                "carrier_retained": true, "trace_retained": true, "parent_retained": true,
                "foreign_parent_not_local": true, "child_scope_is_local": true,
            })
        );
    }
}
