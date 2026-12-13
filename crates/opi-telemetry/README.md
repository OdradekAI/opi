# opi-telemetry

[简体中文](README.zh.md)

Record spans, events and metrics from Rust code. Pass a `TelemetryContext` into the operation you want to observe. Start with an in-memory recorder to see the result locally, pass `TelemetryContext::noop()` to disable recording, or connect the same instrumentation to your application's tracing subscriber.

## Record your first trace

For a binary project next to the `opi` checkout, add the local `0.8.4` crate to `Cargo.toml`. The in-memory example runs offline with the default features.

```toml
[dependencies]
opi-telemetry = { path = "../opi/crates/opi-telemetry" }
```

Save this as `src/main.rs` and run `cargo run`. The output shows a `search` operation with a nested `index.lookup` and a `cache.hit` event. A **span** measures an operation from start to finish. An **event** marks a point inside it.

```rust
use opi_telemetry::{Attributes, SpanOptions};
use opi_telemetry::memory::Recorder;
use opi_telemetry::render::render_trace;
use opi_telemetry::store::TraceQuery;

fn main() -> opi_telemetry::Result<()> {
    let recorder = Recorder::default();
    let request = recorder.context().start_span(SpanOptions::new("search"))?;
    let lookup = request.context().start_span(SpanOptions::new("index.lookup"))?;
    lookup.span().add_event("cache.hit", &Attributes::new())?;
    lookup.finish(None)?;
    request.finish(None)?;

    for trace in recorder.find_traces(&TraceQuery::default()).traces {
        println!("{}", render_trace(&trace.spans));
    }
    Ok(())
}
```

For a smaller example that adds an attribute and checks completion, run `cargo run -p opi-telemetry --example record_request` from the repository root. [Example source](examples/record_request.rs)

## Pass context and finish spans

- Keep the `SpanOwner` returned by `start_span` with the task doing the work. Pass `owner.context()` to create a child, or clone `owner.span()` to let another component add events and attributes.
- Call `finish(None)` on success. Call `finish(Some(ErrorStatus { name, message }))` to record an error. An explicitly set span status takes precedence. Dropping the owner leaves the span unfinished.
- Use `context.in_scope(|| ...)` around synchronous work and `context.instrument(future).await` for asynchronous work. Finish the logical operation when its work ends.
- To carry a trace across a process boundary with the memory adapter, send the map from `owner.context().inject()?` with the request. On the receiving side use `recorder.extract(carrier.as_ref())` as the parent for a new span. Use `SpanLink` to record a relationship that does not change the parent.

## Record metrics and query traces

Use a counter for totals (cache hits), an up/down counter for quantities that can decrease (active searches), and a histogram for a distribution (latency). The context supplies all three.

```rust
use opi_telemetry::{Attributes, InstrumentDefinition, MetricKind, TelemetryContext};

fn record_hit(context: &TelemetryContext) -> opi_telemetry::Result<()> {
    let hits = context.metrics().counter(
        InstrumentDefinition::new("search.cache_hits", MetricKind::Counter),
    )?;
    hits.add(1.0, &Attributes::new())
}
```

`Recorder::find_traces` returns finished spans. Filter with `TraceQuery` or look up a known trace ID with `get_trace`. Pass the page's cursor with the same filters to read the next page. Use `find_metrics` to query recorded measurements. The recorder keeps its data in memory for its lifetime, which makes it suitable for tests and bounded diagnostic runs.

## Observe model requests

Set `request.telemetry_context = Some(recorder.context())` before sending an `opi-ai` request. To make the model request a child of a larger operation, supply the parent's `context()` instead.

Look for a `pi.ai.request` span for a `Models` chat call and a `pi.ai.poll` span when fetching a deferred result. If you drive a raw `ChatStream` or a prepared raw attempt yourself, add your own span. For the fields recorded on a model request and how to interpret token counts and costs, see the [model SDK](../opi-ai/README.md) and [usage and pricing](../opi-ai/docs/cost-pricing.md).

## Use an application backend

Enable `features = ["tracing"]` on the dependency and call `TelemetryContext::from_span(host_span)` to attach work to an existing `tracing` span. The application configures the subscriber, filtering and export, and flushes the exporter before shutdown. Choose event names and attributes that can be safely exported. Keep credentials and raw prompts out of attributes.

To implement your own backend, start with the [backend traits](src/backend.rs). Use the [adapter conformance cases](src/testing.rs) to exercise span completion, events and any propagation or metrics your adapter supports. For the API reference matching this checkout, run `cargo doc -p opi-telemetry --no-deps --open`.

[MIT license](LICENSE)
