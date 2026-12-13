use super::{
    AdapterFixture, CaseError, CaseOutcome, CaseResult, check, equal, find_span, with_fixture,
};
use crate::{
    AttributeValue, Attributes, InstrumentDefinition, MetricKind, Result, SpanOptions,
    TelemetryCarrier, TelemetryContext, TelemetryError,
};

pub(super) async fn contexts(fixture: &impl AdapterFixture) -> CaseResult {
    let reader = fixture.measurement_reader();
    let mut roles = Vec::new();
    let mut measure = |context: &TelemetryContext, role: &str| -> Result<()> {
        if reader.is_some() {
            let attributes = Attributes::from([("scope".into(), role.into())]);
            context
                .metrics()
                .counter(InstrumentDefinition::new(
                    "capabilities",
                    MetricKind::Counter,
                ))?
                .add(1.0, &attributes)?;
            roles.push(attributes);
        }
        Ok(())
    };
    let root = fixture.context();
    measure(&root, "root")?;
    let owner = root.start_span(SpanOptions::new("capabilities"))?;
    let span = owner.context();
    measure(&span, "span")?;
    let child = span.start_span(SpanOptions::new("capabilities.child"))?;
    measure(&child.context(), "child")?;
    child.finish(None)?;
    if let Some(extract) = fixture.propagation() {
        let carrier = span.inject()?;
        let parent = extract(carrier.as_ref())?;
        check(
            carrier.is_some(),
            "active span is missing a propagation carrier",
        )?;
        equal(parent.inject()?, carrier, "extracted capability carrier")?;
        let child = parent.start_span(SpanOptions::new("capabilities.extracted"))?;
        measure(&child.context(), "extracted")?;
        child.finish(None)?;
    }
    owner.finish(None)?;
    let inert = span.start_span(SpanOptions::new("capabilities.inert"))?;
    measure(&inert.context(), "inert")?;
    inert.finish(None)?;
    if let Some(read) = reader {
        let measurements = read().await?;
        equal(measurements.len(), roles.len(), "shared metric sink")?;
        check(
            measurements
                .iter()
                .all(|sample| sample.record.definition.name == "capabilities"),
            "metrics from each context must reach the fixture",
        )?;
        let recorded: Vec<_> = measurements
            .iter()
            .map(|sample| &sample.record.attributes)
            .collect();
        equal(
            recorded,
            roles.iter().collect(),
            "scope of each measurement",
        )?;
    }
    Ok(CaseOutcome::Passed)
}

pub(super) async fn measurements(fixture: &impl AdapterFixture) -> CaseResult {
    let Some(read) = fixture.measurement_reader() else {
        return Ok(CaseOutcome::Skipped);
    };
    let root = fixture.context();
    let metrics = root.metrics();
    let direction = Attributes::from([("direction".into(), "out".into())]);
    let mut definition = InstrumentDefinition::new("bytes", MetricKind::Counter);
    definition.description = Some("Encoded bytes".into());
    definition.unit = Some("By".into());
    metrics.counter(definition)?.add(12.0, &direction)?;
    let active = metrics.up_down_counter(InstrumentDefinition::new(
        "active",
        MetricKind::UpDownCounter,
    ))?;
    active.add(1.0, &Attributes::new())?;
    active.add(-1.0, &Attributes::new())?;
    let mut definition = InstrumentDefinition::new("duration", MetricKind::Histogram);
    definition.unit = Some("ms".into());
    definition.boundaries = Some(vec![1.0, 10.0]);
    let histogram = metrics.histogram(definition)?;
    let span = root.start_span(SpanOptions::new("measured"))?;
    histogram.record(
        5.0,
        &[("method".into(), "read".into())].into(),
        Some(&span.context()),
    )?;
    span.finish(None)?;

    let measurements = read().await?;
    let observed: Vec<_> = measurements
        .iter()
        .map(|sample| {
            let record = &sample.record;
            (
                record.definition.kind,
                record.definition.name.as_str(),
                record.value,
            )
        })
        .collect();
    equal(
        observed.as_slice(),
        &[
            (MetricKind::Counter, "bytes", 12.0),
            (MetricKind::UpDownCounter, "active", 1.0),
            (MetricKind::UpDownCounter, "active", -1.0),
            (MetricKind::Histogram, "duration", 5.0),
        ][..],
        "ordered measurements",
    )?;
    let counter = &measurements[0].record;
    let histogram = &measurements[3];
    equal(&counter.attributes, &direction, "counter attributes")?;
    equal(
        counter.definition.description.as_deref(),
        Some("Encoded bytes"),
        "description",
    )?;
    equal(counter.definition.unit.as_deref(), Some("By"), "unit")?;
    equal(
        histogram.record.definition.boundaries.as_deref(),
        Some(&[1.0, 10.0][..]),
        "boundaries",
    )?;
    let spans = fixture.read_spans().await?;
    equal(
        histogram.context.as_ref(),
        Some(&find_span(&spans, "measured")?.context),
        "histogram context",
    )?;
    Ok(CaseOutcome::Passed)
}

pub(super) async fn metadata(fixture: &impl AdapterFixture) -> CaseResult {
    let Some(read) = fixture.measurement_reader() else {
        return Ok(CaseOutcome::Skipped);
    };
    let mut definition = InstrumentDefinition::new("snapshot", MetricKind::Histogram);
    definition.description = Some("Original".into());
    definition.boundaries = Some(vec![1.0, 10.0]);
    let histogram = fixture.context().metrics().histogram(definition.clone())?;
    definition.boundaries = Some(vec![1.0, 10.0, 100.0]);
    definition.description = Some("Changed".into());
    let changed_description = definition.description.as_deref();
    let original = Attributes::from([(
        "tags".into(),
        AttributeValue::Strings(vec!["original".into()]),
    )]);
    let mut attributes = original.clone();
    histogram.record(-1.0, &attributes, None)?;
    attributes.insert(
        "tags".into(),
        AttributeValue::Strings(vec!["changed".into()]),
    );
    let samples = read().await?;
    let [sample] = samples.as_slice() else {
        return Err(CaseError::Check(format!(
            "expected one measurement, got {}",
            samples.len()
        )));
    };
    check(
        sample.record.attributes != attributes,
        "snapshot reflects mutated attributes",
    )?;
    equal(&sample.record.attributes, &original, "copied attributes")?;
    check(
        sample.record.definition.boundaries != definition.boundaries,
        "snapshot reflects mutated boundaries",
    )?;
    equal(
        sample.record.definition.boundaries.as_deref(),
        Some(&[1.0, 10.0][..]),
        "copied boundaries",
    )?;
    check(
        sample.record.definition.description.as_deref() != changed_description,
        "snapshot reflects mutated description",
    )?;
    equal(
        sample.record.definition.description.as_deref(),
        Some("Original"),
        "copied description",
    )?;
    equal(sample.context.as_ref(), None, "unscoped measurement")?;
    Ok(CaseOutcome::Passed)
}

fn wire(carrier: &TelemetryCarrier) -> Result<TelemetryCarrier> {
    serde_json::to_vec(carrier)
        .and_then(|json| serde_json::from_slice(&json))
        .map_err(TelemetryError::new)
}

fn identity(context: &TelemetryContext) -> CaseResult<TelemetryCarrier> {
    context
        .inject()?
        .ok_or_else(|| CaseError::Check("expected a propagation carrier".into()))
}

pub(super) async fn carrier(fixture: &impl AdapterFixture) -> CaseResult {
    let Some(extract) = fixture.propagation() else {
        return Ok(CaseOutcome::Skipped);
    };
    let sender = fixture.context().start_span(SpanOptions::new("sender"))?;
    let carrier = identity(&sender.context())?;
    let mut received = wire(&carrier)?;
    let parent = extract(Some(&received))?;
    for value in received.values_mut() {
        *value = "mutated".into();
    }
    parent
        .start_span(SpanOptions::new("receiver"))?
        .finish(None)?;
    equal(
        identity(&sender.context())?,
        carrier,
        "unchanged sender carrier",
    )?;
    sender.finish(None)?;
    let spans = fixture.read_spans().await?;
    equal(
        find_span(&spans, "receiver")?.parent_context.as_ref(),
        Some(&find_span(&spans, "sender")?.context),
        "roundtrip parent",
    )?;
    Ok(CaseOutcome::Passed)
}

pub(super) async fn fallback_roots(fixture: &impl AdapterFixture) -> CaseResult {
    let Some(extract) = fixture.propagation() else {
        return Ok(CaseOutcome::Skipped);
    };
    equal(TelemetryContext::noop().inject()?, None, "no-op identity")?;
    let empty = TelemetryCarrier::new();
    let unknown = TelemetryCarrier::from([("unknown".into(), "format".into())]);
    let names = ["fallback-0", "fallback-1", "fallback-2"];
    for (name, carrier) in names.into_iter().zip([None, Some(&empty), Some(&unknown)]) {
        let owner = extract(carrier)?.start_span(SpanOptions::new(name))?;
        equal(owner.context().in_scope(|| 42), 42, "fallback result")?;
        owner.finish(None)?;
    }
    let spans = fixture.read_spans().await?;
    equal(spans.len(), names.len(), "fallback root count")?;
    for name in names {
        let span = find_span(&spans, name)?;
        equal(
            span.parent_context.as_ref(),
            None,
            "fallback parent identity",
        )?;
        equal(span.record.parent_id, None, "fallback local parent")?;
    }
    Ok(CaseOutcome::Passed)
}

pub(super) async fn hops<F: AdapterFixture>(
    sender: &F,
    factory: &impl AsyncFn() -> Result<F>,
) -> CaseResult {
    if sender.propagation().is_none() {
        return Ok(CaseOutcome::Skipped);
    }
    with_fixture(factory, async |receiver| {
        with_fixture(factory, async |worker| {
            let (Some(receive), Some(extract)) = (receiver.propagation(), worker.propagation())
            else {
                return Err(CaseError::Check(
                    "expected propagation on each fixture".into(),
                ));
            };
            let first = sender.context().start_span(SpanOptions::new("sender"))?;
            let first_carrier = identity(&first.context())?;
            first.finish(None)?;
            let second =
                receive(Some(&wire(&first_carrier)?))?.start_span(SpanOptions::new("receiver"))?;
            let second_carrier = identity(&second.context())?;
            second.finish(None)?;
            extract(Some(&wire(&second_carrier)?))?
                .start_span(SpanOptions::new("worker"))?
                .finish(None)?;
            let received = receiver.read_spans().await?;
            let worked = worker.read_spans().await?;
            for (spans, name, parent) in [
                (&received, "receiver", &first_carrier),
                (&worked, "worker", &second_carrier),
            ] {
                let span = find_span(spans, name)?;
                equal(span.parent_context.as_ref(), Some(parent), "remote parent")?;
                equal(
                    span.record.parent_id,
                    None,
                    "remote parent must not alias a local ID",
                )?;
            }
            Ok(CaseOutcome::Passed)
        })
        .await
    })
    .await
}
