import { InMemoryTelemetryContext, telemetryNow, type StoredSpan } from "@earendil-works/pi-telemetry";
import { renderTrace } from "@earendil-works/pi-telemetry/render";
import { createTelemetryAdapterConformance } from "@earendil-works/pi-telemetry/testing";

const time: number = telemetryNow();
const memory = new InMemoryTelemetryContext();
const first = await memory.findTraces({ startMax: time, limit: 1 });
const cursor: string | undefined = first.cursor;
const next = await memory.findTraces(cursor === undefined ? {} : { cursor });
const readonlySpans: readonly StoredSpan[] = next.traces.flatMap(({ spans }) => spans);
const rendered: string = renderTrace(readonlySpans);
const tests = createTelemetryAdapterConformance(async () => ({
	context: memory,
	async getSpans() { return memory.getSpans(); },
	async [Symbol.asyncDispose]() {},
}));
void [rendered, tests];

// @ts-expect-error The renderer takes one span-list parameter.
renderTrace(readonlySpans, { sortKeys: true });
// @ts-expect-error Pass the span list rather than the store page.
renderTrace(next);
// @ts-expect-error The Pi query accepts a JSON cursor string.
await memory.findTraces({ cursor: [time, "trace"] });
// @ts-expect-error The memory backend does not own a host exporter.
await memory.flush();
