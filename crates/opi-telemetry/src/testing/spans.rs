use super::{AdapterFixture, CaseOutcome, CaseResult, check, equal, find_span};
use crate::memory::{RecordedEvent, RecordedLink};
use crate::{
    AttributeValue, Attributes, ErrorStatus, SpanLink, SpanOptions, SpanStatus, TelemetryContext,
};
use std::sync::Arc;

pub(super) async fn links(fixture: &impl AdapterFixture) -> CaseResult {
    let root = fixture.context();
    let target = root.start_span(SpanOptions::new("target"))?;
    let context = target.context();
    target.finish(None)?;
    let initial = Attributes::from([(
        "reason".into(),
        AttributeValue::Strings(vec!["initial".into()]),
    )]);
    let late = Attributes::from([("reason".into(), "late".into())]);
    let mut link = SpanLink {
        context: context.clone(),
        attributes: initial.clone(),
    };
    let linked =
        root.start_span_with_links(SpanOptions::new("linked"), std::slice::from_ref(&link))?;
    link.attributes.clear();
    linked.span().add_link(&SpanLink {
        context,
        attributes: late.clone(),
    })?;
    linked.span().add_link(&SpanLink {
        context: TelemetryContext::noop(),
        attributes: Attributes::new(),
    })?;
    linked.finish(None)?;

    let spans = fixture.read_spans().await?;
    let linked = find_span(&spans, "linked")?;
    let target = find_span(&spans, "target")?;
    equal(
        linked.record.parent_id,
        None,
        "link does not set a local parent",
    )?;
    equal(
        linked.parent_context.as_ref(),
        None,
        "link does not set a parent carrier",
    )?;
    equal(
        linked.links.as_slice(),
        &[
            RecordedLink {
                context: target.context.clone(),
                attributes: initial,
            },
            RecordedLink {
                context: target.context.clone(),
                attributes: late,
            },
        ][..],
        "ordered links",
    )?;
    Ok(CaseOutcome::Passed)
}

pub(super) async fn settled_links(fixture: &impl AdapterFixture) -> CaseResult {
    let source = fixture
        .context()
        .start_span(SpanOptions::new("link-source"))?;
    let span = source.span();
    source.finish(None)?;
    span.add_link(&SpanLink {
        context: span.context(),
        attributes: Attributes::new(),
    })?;
    let spans = fixture.read_spans().await?;
    check(
        find_span(&spans, "link-source")?.links.is_empty(),
        "settled span accepted a link",
    )?;
    Ok(CaseOutcome::Passed)
}

pub(super) async fn admission(fixture: &impl AdapterFixture) -> CaseResult {
    let owner = fixture.context().start_span(SpanOptions::new("success"))?;
    let mut calls = 0;
    let expected = Arc::new(42);
    let result = owner.context().in_scope(|| {
        calls += 1;
        expected.clone()
    });
    equal(calls, 1, "synchronous scope calls")?;
    check(
        Arc::ptr_eq(&expected, &result),
        "scope replaced the callback result",
    )?;
    owner.finish(None)?;
    let spans = fixture.read_spans().await?;
    let span = &find_span(&spans, "success")?.record;
    equal(&span.status, &SpanStatus::Ok, "success status")?;
    check(span.end_sequence.is_some(), "success span did not settle")?;
    Ok(CaseOutcome::Passed)
}

fn error(name: &str, message: &str) -> ErrorStatus {
    ErrorStatus {
        name: name.into(),
        message: message.into(),
    }
}

pub(super) async fn rejection(fixture: &impl AdapterFixture) -> CaseResult {
    let context = fixture.context();
    let expected = Arc::new(error("Error", "sync"));
    let synchronous = context.start_span(SpanOptions::new("sync-error"))?;
    let returned = synchronous
        .context()
        .in_scope(|| Err::<(), _>(expected.clone()));
    check(
        returned.is_err_and(|value| Arc::ptr_eq(&value, &expected)),
        "scope replaced a synchronous error",
    )?;
    synchronous.finish(Some(expected.as_ref().clone()))?;

    let expected = Arc::new("async");
    let asynchronous = context.start_span(SpanOptions::new("async-error"))?;
    let returned = asynchronous
        .context()
        .instrument(async { Err::<(), _>(expected.clone()) })
        .await;
    check(
        returned.is_err_and(|value| Arc::ptr_eq(&value, &expected)),
        "instrumentation replaced an asynchronous error",
    )?;
    asynchronous
        .span()
        .set_status(SpanStatus::Error { error: None })?;
    asynchronous.finish(None)?;

    let without_detail = context.start_span(SpanOptions::new("undefined-error"))?;
    let returned = without_detail
        .context()
        .instrument(async { Err::<(), _>(None::<&str>) })
        .await;
    equal(returned, Err(None), "error without a detail value")?;
    without_detail
        .span()
        .set_status(SpanStatus::Error { error: None })?;
    without_detail.finish(None)?;
    let spans = fixture.read_spans().await?;
    for (name, detail) in [
        ("sync-error", Some(error("Error", "sync"))),
        ("async-error", None),
        ("undefined-error", None),
    ] {
        let span = &find_span(&spans, name)?.record;
        equal(
            &span.status,
            &SpanStatus::Error { error: detail },
            "failure status",
        )?;
        check(span.end_sequence.is_some(), "failed work did not settle")?;
    }
    Ok(CaseOutcome::Passed)
}

pub(super) async fn explicit_status(fixture: &impl AdapterFixture) -> CaseResult {
    let context = fixture.context();
    let last = context.start_span(SpanOptions::new("last-status"))?;
    last.span().set_status(SpanStatus::Error {
        error: Some(error("Expected", "first")),
    })?;
    last.span().set_status(SpanStatus::Ok)?;
    last.finish(None)?;

    let before_throw = context.start_span(SpanOptions::new("explicit-before-throw"))?;
    before_throw.span().set_status(SpanStatus::Ok)?;
    before_throw.finish(Some(error("Error", "after explicit status")))?;

    let async_error = SpanStatus::Error {
        error: Some(error("Expected", "async failure")),
    };
    let before_rejection = context.start_span(SpanOptions::new("explicit-before-rejection"))?;
    before_rejection.span().set_status(async_error.clone())?;
    before_rejection.finish(Some(error("Error", "after async explicit status")))?;

    let returned_error = SpanStatus::Error {
        error: Some(error("Expected", "returned failure")),
    };
    let expected_failure = context.start_span(SpanOptions::new("expected-failure"))?;
    expected_failure.span().set_status(returned_error.clone())?;
    expected_failure.finish(None)?;

    let spans = fixture.read_spans().await?;
    for (name, status) in [
        ("last-status", SpanStatus::Ok),
        ("explicit-before-throw", SpanStatus::Ok),
        ("explicit-before-rejection", async_error),
        ("expected-failure", returned_error),
    ] {
        equal(&find_span(&spans, name)?.record.status, &status, name)?;
    }
    Ok(CaseOutcome::Passed)
}

pub(super) async fn recording(fixture: &impl AdapterFixture) -> CaseResult {
    let owner = fixture.context().start_span(SpanOptions {
        name: "recording".into(),
        attributes: [
            ("start".into(), "value".into()),
            ("overwrite".into(), "start".into()),
        ]
        .into(),
    })?;
    let span = owner.span();
    span.set_attributes(
        &[
            ("count".into(), AttributeValue::Number(1.0)),
            ("overwrite".into(), "middle".into()),
        ]
        .into(),
    )?;
    span.set_attributes(&[("overwrite".into(), "end".into())].into())?;
    let expected = [("first", 1.0), ("second", 2.0)].map(|(name, index)| RecordedEvent {
        name: name.into(),
        attributes: [("index".into(), AttributeValue::Number(index))].into(),
    });
    for event in &expected {
        span.add_event(&event.name, &event.attributes)?;
    }
    owner.finish(None)?;
    let spans = fixture.read_spans().await?;
    let span = &find_span(&spans, "recording")?.record;
    equal(
        &span.attributes,
        &[
            ("start".into(), "value".into()),
            ("overwrite".into(), "end".into()),
            ("count".into(), AttributeValue::Number(1.0)),
        ]
        .into(),
        "merged attributes",
    )?;
    equal(span.events.as_slice(), &expected[..], "ordered events")?;
    Ok(CaseOutcome::Passed)
}

pub(super) async fn settled(fixture: &impl AdapterFixture) -> CaseResult {
    let initial = Attributes::from([("value".into(), "initial".into())]);
    let owner = fixture.context().start_span(SpanOptions {
        name: "settled".into(),
        attributes: initial.clone(),
    })?;
    let span = owner.span();
    owner.finish(None)?;
    span.set_attributes(&[("value".into(), "late".into())].into())?;
    span.add_event(
        "late",
        &[("value".into(), AttributeValue::Boolean(true))].into(),
    )?;
    span.set_status(SpanStatus::Error { error: None })?;
    let child = span.context().start_span(SpanOptions::new("late-child"))?;
    equal(child.context().in_scope(|| 7), 7, "inert child result")?;
    child.finish(None)?;

    let spans = fixture.read_spans().await?;
    equal(spans.len(), 1, "recordings after settlement")?;
    let span = &find_span(&spans, "settled")?.record;
    equal(&span.attributes, &initial, "settled attributes")?;
    check(span.events.is_empty(), "settled span accepted an event")?;
    equal(&span.status, &SpanStatus::Ok, "settled status")?;
    Ok(CaseOutcome::Passed)
}

pub(super) async fn parentage(fixture: &impl AdapterFixture) -> CaseResult {
    let parent = fixture.context().start_span(SpanOptions::new("parent"))?;
    let first = parent
        .context()
        .start_span(SpanOptions::new("first-child"))?;
    let second = parent
        .context()
        .start_span(SpanOptions::new("second-child"))?;
    equal(
        second.context().in_scope(|| "done"),
        "done",
        "overlapping child result",
    )?;
    second.finish(None)?;
    first.finish(None)?;
    parent.finish(None)?;
    let spans = fixture.read_spans().await?;
    let parent = &find_span(&spans, "parent")?.record;
    let first = &find_span(&spans, "first-child")?.record;
    let second = &find_span(&spans, "second-child")?.record;
    equal(parent.parent_id, None, "root local parent")?;
    equal(first.parent_id, Some(parent.id), "first local parent")?;
    equal(second.parent_id, Some(parent.id), "second local parent")?;
    check(
        matches!((second.end_sequence, first.end_sequence, parent.end_sequence),
            (Some(second), Some(first), Some(parent)) if second < first && first < parent),
        "expected settlement order second child, first child, parent",
    )?;
    Ok(CaseOutcome::Passed)
}
