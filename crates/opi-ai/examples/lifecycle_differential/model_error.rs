use super::*;
use opi_ai::message::assistant_content_text;

pub(super) const FIRST_CHUNK: &str = "models-error-first-chunk-event-write-failure";
pub(super) const RESULT_ATTRIBUTES: &str = "models-error-result-attribute-write-failure";

pub(super) enum Site {
    FirstChunk,
    ResultAttributes,
}

pub(super) async fn observe(site: Site) -> Value {
    let (scenario, fault_site, marker, warning) = match site {
        Site::FirstChunk => (
            FIRST_CHUNK,
            FaultSite::FirstChunkEvent,
            FIRST_CHUNK_WRITE_ERROR,
            "AI telemetry observer failed while recording an event",
        ),
        Site::ResultAttributes => (
            RESULT_ATTRIBUTES,
            FaultSite::ResultAttributes,
            RESULT_ATTRIBUTE_WRITE_ERROR,
            "AI telemetry observer failed to finish",
        ),
    };
    let cause =
        ProviderError::AuthFailed(ProviderErrorSummary::sanitized("controlled model failure"));
    let observations = Shared::default();
    let recorder = Recorder::default();
    let fault = Arc::new(TelemetryFault {
        site: fault_site,
        source: observations.clone(),
        ..Default::default()
    });
    let warnings = HostWarnings::default();
    let dispatch = Dispatch::new(warnings.clone());
    let _host = dispatcher::set_default(&dispatch);
    let mut request = request();
    request.telemetry_context = Some(faulting_context(&recorder, fault.clone()));
    let (terminal_gate, reached, release) = SourceGate::new();
    let (dropped, dropped_rx) = oneshot::channel();
    let source = ControlledSource {
        observations: observations.clone(),
        terminal_gate,
        eof_gate: None,
        dropped: Some(dropped),
        message: AssistantMessage {
            provider: "lifecycle-differential".into(),
            ..base_assistant()
        },
        terminal_error: Some(cause.clone()),
        state: SourceState::Start,
    };
    let mut call = start_controlled_call(request, source);
    assert!(matches!(
        bounded(call.next()).await,
        Some(Ok(AssistantStreamEvent::Start { .. }))
    ));
    bounded(reached).await.unwrap();
    let held = snapshot(&observations);
    assert_eq!(held.terminal_count, 0);
    assert!(!held.source_dropped);
    release.send(()).unwrap();
    let delta = match bounded(call.next()).await {
        Some(Ok(AssistantStreamEvent::TextDelta { delta, .. })) => delta,
        item => panic!("expected public TextDelta, got {item:?}"),
    };
    assert_eq!(delta, "controlled partial");
    let terminal = bounded(call.next()).await.unwrap().unwrap_err();
    assert_eq!(terminal.cause(), &cause);
    assert_eq!(
        terminal.message().content,
        [AssistantContent::Text {
            text: delta.clone(),
            signature: None,
        }]
    );
    let eof = bounded(call.next()).await.is_none();
    assert!(eof);
    let result = bounded(call.result()).await;
    assert_eq!(result, Err(terminal.clone()));
    bounded(dropped_rx).await.unwrap();
    let attempts = fault.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    let host_errors = warnings.0.lock().unwrap();
    assert_eq!(
        *host_errors,
        [json!({
            "channel": "tracing", "level": "WARN", "target": "opi_ai::telemetry",
            "fields": {"message": warning, "error": marker},
        })]
    );
    let after = snapshot(&observations);
    assert_eq!(after.dispatch_calls, 1);
    assert_eq!(after.terminal_count, 1);
    assert!(after.source_dropped);
    let span_backend_dropped = fault.span_backend_dropped.load(Ordering::Relaxed);
    assert!(span_backend_dropped);
    let span_finish_calls = fault.finish_calls.load(Ordering::Relaxed);
    let spans = request_span_snapshots(&recorder, true);
    let message = terminal.message();
    json!({
        "schemaVersion": 1, "runtime": "rust", "scenario": scenario,
        "provider": message.provider, "model": message.model,
        "model_error": cause.to_string(),
        "fault": { "marker": marker, "attempts": *attempts, "host_errors": *host_errors },
        "public": {
            "events": ["start", "text_delta", "error"], "text_deltas": [delta], "eof": eof,
            "result_delivery": "typed-err", "cause": extract_diagnostic_error(&cause).name,
            "stop": message.stop_reason.as_str(), "error": message.error_message,
            "partial_text": assistant_content_text(&message.content),
        },
        "source": {"held": held, "after": after},
        "request_spans": spans, "span_finish_calls": span_finish_calls,
        "span_backend_dropped": span_backend_dropped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn first_chunk_write_fault_preserves_model_error_and_releases_source() {
        let trace = observe(Site::FirstChunk).await;
        assert_eq!(
            trace["fault"]["attempts"][0]["observed"]["terminal_count"],
            0
        );
        assert_eq!(trace["request_spans"][0]["settled"], true);
        assert_eq!(trace["request_spans"][0]["stop"], Value::Null);
        assert_eq!(trace["span_finish_calls"], 1);
    }

    #[tokio::test]
    async fn result_attribute_write_fault_preserves_model_error_and_releases_source() {
        let trace = observe(Site::ResultAttributes).await;
        assert_eq!(
            trace["fault"]["attempts"][0]["observed"]["terminal_count"],
            1
        );
        assert_eq!(trace["fault"]["attempts"][0]["stop"], "error");
        assert_eq!(trace["request_spans"][0]["settled"], false);
        assert_eq!(trace["request_spans"][0]["stop"], Value::Null);
        assert_eq!(trace["span_finish_calls"], 0);
    }
}
