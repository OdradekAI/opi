use opi_ai::schema::{builders, compile, standard_formats};
use opi_telemetry::memory::Recorder;
use opi_telemetry::render::render_trace;
use opi_telemetry::store::{StoredSpan, TraceQuery};
use opi_telemetry::testing::adapter_conformance;
use opi_telemetry::{Attributes, SpanOptions, telemetry_now};
use serde_json::{Value, json};

fn main() {
    #[cfg(check_tracing)]
    let _ = opi_telemetry::TelemetryContext::from_span;
    let path = std::env::args_os().nth(1).expect("fixture path");
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let validator = compile(builders::int(Default::default())).unwrap();
    let checked: Vec<bool> = fixture["integers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| validator.check(value).unwrap())
        .collect();
    let formats = standard_formats();
    let email: Vec<bool> = fixture["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| formats["email"](value.as_str().unwrap()))
        .collect();
    let stored: StoredSpan = serde_json::from_value(fixture["span"].clone()).unwrap();
    let memory = Recorder::default();
    let owner = memory
        .context()
        .start_span(SpanOptions::new(&stored.name))
        .unwrap();
    owner
        .span()
        .add_event(&stored.events[0].name, &Attributes::new())
        .unwrap();
    owner.finish(None).unwrap();
    let page = memory.find_traces(&TraceQuery {
        name: Some(stored.name.clone()),
        ..TraceQuery::default()
    });
    let spans: Vec<Value> = page
        .traces
        .into_iter()
        .flat_map(|trace| trace.spans)
        .map(|span| {
            let names: Vec<_> = span.events.into_iter().map(|event| event.name).collect();
            json!([span.name, names])
        })
        .collect();
    let cases = adapter_conformance();
    let first = &cases[0];
    println!(
        "{}",
        json!({
            "@earendil-works/pi-schema": checked,
            "@earendil-works/pi-schema/formats": {"count": formats.len(), "email": email},
            "@earendil-works/pi-telemetry": {"finite_clock": telemetry_now().is_finite(), "spans": spans},
            "@earendil-works/pi-telemetry/render": render_trace(&[stored]),
            "@earendil-works/pi-telemetry/testing": {
                "count": cases.len(), "first": [first.group(), first.name()],
            },
        })
    );
}

// Compile this branch separately to test effective types on each public path.
#[cfg(reject_types)]
fn reject_types() {
    let _: bool = compile(builders::int(Default::default())); // reject
    let _ = standard_formats()["email"](7); // reject
    let _: String = telemetry_now(); // reject
    let _ = render_trace(&TraceQuery::default()); // reject
    let _: bool = adapter_conformance()[0].group(); // reject
}
