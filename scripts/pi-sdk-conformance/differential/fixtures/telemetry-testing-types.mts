import { InMemoryTelemetryContext } from "@earendil-works/pi-telemetry";
import {
	createTelemetryAdapterConformance,
	type TelemetryAdapterConformanceCase,
	type TelemetryAdapterFixture,
	type TelemetryAdapterFixtureFactory,
} from "@earendil-works/pi-telemetry/testing";

const factory: TelemetryAdapterFixtureFactory = async () => {
	const memory = new InMemoryTelemetryContext();
	return {
		context: memory,
		propagation: memory,
		metrics: memory,
		getSpans: async () => memory.getSpans(),
		getMetrics: async () => memory.getMetrics(),
		async [Symbol.asyncDispose]() {},
	} satisfies TelemetryAdapterFixture;
};
const cases: readonly TelemetryAdapterConformanceCase[] = createTelemetryAdapterConformance(factory);
const group: string | undefined = cases[0]?.group;
const name: string | undefined = cases[0]?.name;
const execution: Promise<void> | undefined = cases[0]?.run();
void [group, name, execution];

const memory = new InMemoryTelemetryContext();
// @ts-expect-error The declaration requires async disposal.
const missingDispose: TelemetryAdapterFixture = { context: memory, getSpans: async () => [] };
// @ts-expect-error Factory acquisition returns a promise.
createTelemetryAdapterConformance(() => ({ context: memory, getSpans: async () => [], async [Symbol.asyncDispose]() {} }));
// @ts-expect-error A metrics reader cannot return span snapshots.
const invalid: TelemetryAdapterFixture["getMetrics"] = async () => memory.getSpans();
// @ts-expect-error The conformance entry is a subpath export.
import { createTelemetryAdapterConformance as fromRoot } from "@earendil-works/pi-telemetry";
void [missingDispose, invalid, fromRoot];
