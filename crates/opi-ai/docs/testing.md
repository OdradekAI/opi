# Test an SDK integration offline

[简体中文](testing.zh.md) · [SDK quick start](../README.md#quick-start)

## Generate a stream from a script

Register `test_support::faux::FauxProvider` with the same `Models` collection
your application calls. Faux is available with default features disabled. It
serves the `faux:faux-1` model by default and generates text, thinking and
incremental tool events from scripted assistant messages. The response callback
receives a synthetic 200 with empty headers before a factory runs. All work
stays in the process.

Use `FauxResponse::factory` when a reply depends on the selected model,
the request or earlier calls. `set_responses` replaces the queue and
`append_responses` adds to its end. Clones of the same provider share the
queue and counters. Calls consume a step at dispatch. An exhausted queue
returns a typed stream failure. Set both ends of `FauxOptions::token_size` to
the same value for repeatable ASCII chunk boundaries.

Faux estimates usage from the transcript and splits cache reads and writes by
nonempty session ID. The provider and its clones retain up to 1,024 prompts
and 8 MiB of UTF-8 prompt and session-key data. A write expires after five
minutes and refreshes the entry's position. When the cache fills, the oldest
writes leave first. A prompt and key that exceed the byte budget skip
retention. `CacheRetention::Disabled` bypasses both reads and writes.

Await `Models::cleanup_session_resources(Some(session_id))` to clear that
session's prompt, or use `None` to clear all prompts for registered Faux
providers. Cleanup covers the same provider handle registered in other
collections. It prevents factories already dispatched by Faux from writing
into the cleared session again. They can still return their replies.

Faux responses cost zero. Use `Models::submit_deferred` with any declared
model on the Faux API. Each handle binds the model and context of its
submission. Fetch once to check readiness. `pending_fetches` counts explicit
fetches whether the caller supplies a zero or positive wait budget. A factory
runs on the first ready fetch and shares its outcome with later fetches. That
execution uses the cache available at fetch time.

Use the exact job handle for remote cancellation. An edited handle that
names a sibling model cannot cancel the original job. Cancelling a local
fetch leaves the job and its prepared factory input available for another
fetch. Session cleanup preserves pending jobs and ready outcomes. A pending
factory keeps its prepared input until it settles or the job is cancelled.
Scripted messages retain their reply and usage inputs.

Removing the provider detaches its routes. Reattach the same live Faux
instance to redeem its saved handles. The final provider owner releases its
remaining jobs, results and cancellation history even if handle data survives.
Give different providers in one collection distinct deferred API IDs.
Registration reports a conflict before replacing either route.

## Script a response

Use `test_support::MockProvider` to run your application's real request and
response code with scripted events. `single_route_collection` sets up a
dispatchable `Models` collection with synthetic credentials and a
`mock-model` chat record.

Add this test to the quick start's `src/main.rs` and run `cargo test`.

```rust
#[cfg(test)]
mod tests {
    use opi_ai::message::assistant_content_text;
    use opi_ai::test_support::{MockProvider, single_route_collection, text_response};

    #[tokio::test]
    async fn reads_a_scripted_reply() {
        let provider = MockProvider::new("test", vec![text_response("ready")]);
        let models = single_route_collection(Box::new(provider));

        let reply = super::ask(&models, "test", "mock-model", "Is the build ready?")
            .await
            .expect("scripted reply");
        assert_eq!(assistant_content_text(&reply.content), "ready");
    }
}
```

Give the provider one response batch per expected attempt. To exercise
failures or cancellation, use `MockProvider::new_with_errors` and
`MockResponse::EventsThenError` or `HangingUntilCancelled`.
For a deferred flow, `ScriptedDeferredBackend` lets you script pending
and ready responses.

Use a controlled HTTP peer to verify wire details such as endpoint paths,
headers and payloads. The crate's test guide describes how to run those
fixtures and the external package checks. [Contributor test guide](../tests/README.md)
