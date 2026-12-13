import { compile, int, type Static } from "@earendil-works/pi-schema";
import { formats } from "@earendil-works/pi-schema/formats";
import { InMemoryTelemetryContext, telemetryNow, type StoredSpan } from "@earendil-works/pi-telemetry";
import { renderTrace } from "@earendil-works/pi-telemetry/render";
import {
	createTelemetryAdapterConformance,
	type TelemetryAdapterConformanceCase,
	type TelemetryAdapterFixtureFactory,
} from "@earendil-works/pi-telemetry/testing";

const declaration = int();
const integer: Static<typeof declaration> = 7;
const checked: boolean = compile(declaration).check(integer);
const email: boolean = formats.email!("pi@example.org");
const clock: number = telemetryNow();
const memory = new InMemoryTelemetryContext();
const spans: readonly StoredSpan[] = (await memory.findTraces()).traces.flatMap((trace) => trace.spans);
const rendered: string = renderTrace(spans);
const factory: TelemetryAdapterFixtureFactory = async () => { throw new Error("unused"); };
const cases: readonly TelemetryAdapterConformanceCase[] = createTelemetryAdapterConformance(factory);

// @ts-expect-error A string is outside the integer schema's Static type.
const badInteger: Static<typeof declaration> = "7";
// @ts-expect-error The checker receives a string.
const badEmail = formats.email!(7);
// @ts-expect-error A clock reading is a number.
const badClock: string = telemetryNow();
// @ts-expect-error Render takes a list, not a single stored span.
const badRender = renderTrace(spans[0]!);
// @ts-expect-error A fixture factory must provide a promise of a fixture.
const badCases = createTelemetryAdapterConformance(() => undefined);
void [checked, email, clock, rendered, cases, badInteger, badEmail, badClock, badRender, badCases];
