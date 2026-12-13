use opi_telemetry::memory::{Recorder, SpanSnapshot};
use opi_telemetry::{
    AttributeValue, Attributes, InstrumentDefinition, MetricKind, SpanLink, SpanOptions,
    TelemetryCarrier,
};
use serde_json::{Value, json};

fn spans(spans: &[SpanSnapshot]) -> Vec<Value> {
    spans.iter().map(|span| {
        let record = &span.record;
        let events: Vec<_> = record.events.iter().map(|e| json!({
            "name": e.name, "attributes": e.attributes,
        })).collect();
        let links: Vec<_> = span.links.iter().map(|link| json!({
            "context": link.context, "attributes": link.attributes,
        })).collect();
        json!({
            "id": record.id, "parentId": record.parent_id, "context": span.context,
            "parentContext": span.parent_context, "name": record.name, "attributes": record.attributes,
            "events": events, "links": links, "status": record.status,
            "settled": record.end_sequence.is_some(), "endSequence": record.end_sequence,
        })
    }).collect()
}

pub(super) fn fixture(id: usize, recorder: &Recorder) -> Value {
    let measurements: Vec<_> = recorder.measurement_snapshots().iter().map(|sample| {
        let record = &sample.record;
        json!({
            "kind": record.definition.kind, "name": record.definition.name,
            "description": record.definition.description, "unit": record.definition.unit,
            "boundaries": record.definition.boundaries, "value": record.value,
            "attributes": record.attributes, "context": sample.context, "localSpanId": record.span_id,
        })
    }).collect();
    json!({"id": id, "spans": spans(&recorder.span_snapshots()), "measurements": measurements})
}

pub(super) fn snapshot(carrier: &TelemetryCarrier) -> Value {
    let foreign = Recorder::default();
    let memory = Recorder::default();
    let target = foreign
        .context()
        .start_span(SpanOptions::new("target"))
        .unwrap();
    let target_context = target.context();
    target.finish(None).unwrap();
    let parent = memory.extract(Some(carrier));
    let mut tags = Attributes::from([(
        "tags".into(),
        AttributeValue::Strings(vec!["initial".into()]),
    )]);
    let mut definition = InstrumentDefinition::new("samples", MetricKind::Histogram);
    definition.unit = Some("ms".into());
    definition.boundaries = Some(vec![1.0, 10.0]);
    let histogram = memory.context().metrics().histogram(definition).unwrap();
    let owner = parent
        .start_span_with_links(
            SpanOptions {
                name: "snapshot".into(),
                attributes: tags.clone(),
            },
            &[SpanLink {
                context: parent.clone(),
                attributes: tags.clone(),
            }],
        )
        .unwrap();
    owner.span().add_event("first", &tags).unwrap();
    owner
        .span()
        .add_event(
            "second",
            &[("index".into(), AttributeValue::Number(2.0))].into(),
        )
        .unwrap();
    owner
        .span()
        .add_link(&SpanLink {
            context: target_context.clone(),
            attributes: [("reason".into(), "remote-link".into())].into(),
        })
        .unwrap();
    histogram
        .record(5.0, &tags, Some(&owner.context()))
        .unwrap();
    histogram.record(6.0, &tags, Some(&target_context)).unwrap();
    histogram.record(7.0, &tags, Some(&parent)).unwrap();
    histogram.record(-1.0, &Attributes::new(), None).unwrap();
    tags.insert(
        "tags".into(),
        AttributeValue::Strings(vec!["initial".into(), "mutated input".into()]),
    );
    let open = spans(&memory.span_snapshots());

    let mut copy = memory.span_snapshots().remove(0);
    copy.record.attributes.clear();
    copy.record.events[0].attributes.clear();
    copy.parent_context.as_mut().unwrap().clear();
    copy.links[0].context.clear();
    memory.measurement_snapshots()[0]
        .context
        .as_mut()
        .unwrap()
        .clear();
    owner.finish(None).unwrap();
    json!({"open": open, "fixtures": [fixture(1, &memory), fixture(2, &foreign)]})
}
