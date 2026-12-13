import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const [input, specifier] = process.argv.slice(2);
const fixture = JSON.parse(readFileSync(input, "utf8"));
const phases = [];

function describe(error) {
	return { name: error.name, code: error.code ?? null, message: error.message };
}

try {
	const target = fileURLToPath(import.meta.resolve(specifier)).replaceAll("\\", "/");
	phases.push({ phase: "resolve", target, present: existsSync(target) });
} catch (error) {
	phases.push({ phase: "resolve", error: describe(error) });
}

let loaded;
try {
	loaded = await import(specifier);
	phases.push({ phase: "import", exports: Object.keys(loaded).sort() });
} catch (error) {
	phases.push({ phase: "import", error: describe(error) });
}

const calls = {
	"@earendil-works/pi-schema": ({ compile, int }) => {
		const validator = compile(int());
		return fixture.integers.map((value) => validator.check(value));
	},
	"@earendil-works/pi-schema/formats": ({ formats }) => ({
		count: Object.keys(formats).length,
		email: fixture.emails.map(formats.email),
	}),
	"@earendil-works/pi-telemetry": async ({ InMemoryTelemetryContext, telemetryNow }) => {
		const memory = new InMemoryTelemetryContext();
		const { name, events } = fixture.span;
		await memory.startSpan({ name }, (span) => span.addEvent(events[0].name));
		const page = await memory.findTraces({ name });
		return {
			finite_clock: Number.isFinite(telemetryNow()),
			spans: page.traces.flatMap((trace) =>
				trace.spans.map((span) => [span.name, span.events.map((event) => event.name)])),
		};
	},
	"@earendil-works/pi-telemetry/render": ({ renderTrace }) => renderTrace([fixture.span]),
	"@earendil-works/pi-telemetry/testing": ({ createTelemetryAdapterConformance }) => {
		const cases = createTelemetryAdapterConformance(async () => {
			throw new Error("listing conformance cases admitted a fixture");
		});
		return { count: cases.length, first: [cases[0].group, cases[0].name] };
	},
};

if (loaded) {
	try {
		phases.push({ phase: "first-call", value: await calls[specifier](loaded) });
	} catch (error) {
		phases.push({ phase: "first-call", error: describe(error) });
	}
}
console.log(JSON.stringify({ specifier, phases }));
