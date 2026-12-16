import { deepStrictEqual, ok } from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [releaseSnapshot, fixturePath] = process.argv.slice(2);
const input = JSON.parse(readFileSync(fixturePath, "utf8"));
const consumer = pathToFileURL(join(dirname(resolve(releaseSnapshot)), "telemetry-testing-consumer.mjs"));
const rootUrl = import.meta.resolve("@earendil-works/pi-telemetry", consumer);
const testingUrl = import.meta.resolve("@earendil-works/pi-telemetry/testing", consumer);
const root = await import(rootUrl);
const testing = await import(testingUrl);
const { InMemoryTelemetryContext } = root;
const { createTelemetryAdapterConformance } = testing;
const testCases = createTelemetryAdapterConformance(() => {
	throw new Error("listing cases must not construct a fixture");
});
const cases = testCases.map(({ group, name }) => ({ group, name }));
deepStrictEqual(Object.keys(testing), ["createTelemetryAdapterConformance"]);
ok(!("createTelemetryAdapterConformance" in root));

async function observe(name, fault = {}) {
	const order = [];
	const fixtures = [];
	const errors = new Map();
	const factory = async () => {
		const id = order.filter((step) => step.startsWith("factory:")).length + 1;
		const errorAt = (phase) => {
			const error = new Error(phase + ":" + id);
			errors.set(error, error.message);
			throw error;
		};
		order.push("factory:" + id);
		if (fault.factory === id) errorAt("factory");
		const memory = new InMemoryTelemetryContext();
		const context = fault.event
			? {
				metrics: memory,
				propagation: memory,
				startSpan: (options, callback) => memory.startSpan(options, (span) => callback({
					...span,
					addEvent(eventName) {
						order.push("event:" + eventName);
						errorAt("event");
					},
				})),
			}
			: memory;
		return {
			context,
			propagation: fault.noPropagation ? undefined : memory,
			metrics: fault.noMetrics ? undefined : memory,
			async getSpans() {
				order.push("spans:" + id);
				if (fault.spanRead === id) errorAt("spans");
				return fault.emptySpans ? [] : memory.getSpans();
			},
			async getMetrics() {
				order.push("metrics:" + id);
				if (fault.metricRead === id) errorAt("metrics");
				return memory.getMetrics();
			},
			async [Symbol.asyncDispose]() {
				order.push("close:" + id);
				await Promise.resolve();
				fixtures.push({ id, spans: memory.getSpans(), measurements: memory.getMetrics() });
				if (fault.close?.includes(id)) errorAt("close");
			},
		};
	};
	const result = (error) => {
		if (errors.has(error)) return { failure: errors.get(error) };
		if (error?.name === "SuppressedError") {
			ok(errors.has(error.error), "cleanup error must retain its object identity");
			return { cleanup: errors.get(error.error), body: result(error.suppressed) };
		}
		throw error;
	};
	const testCase = createTelemetryAdapterConformance(factory).find((entry) => entry.name === name);
	ok(testCase);
	let outcome = "passed";
	try {
		await testCase.run();
	} catch (error) {
		outcome = result(error);
	}
	return { outcome, order, fixtures };
}

async function snapshot(opaqueCarrier) {
	const foreign = new InMemoryTelemetryContext();
	const memory = new InMemoryTelemetryContext();
	let target;
	await foreign.startSpan({ name: "target" }, (span) => { target = span; });
	const parent = memory.extract(opaqueCarrier);
	const tags = { tags: ["initial"] };
	const histogram = memory.histogram("samples", { unit: "ms", boundaries: [1, 10] });
	let open;
	await parent.startSpan({ name: "snapshot", attributes: tags, links: [{ context: parent, attributes: tags }] }, (span) => {
		span.addEvent("first", tags);
		span.addEvent("second", { index: 2 });
		span.addLink({ context: target, attributes: { reason: "remote-link" } });
		histogram.record(5, tags, span);
		histogram.record(6, tags, target);
		histogram.record(7, tags, parent);
		histogram.record(-1);
		tags.tags.push("mutated input");
		open = memory.getSpans();
		const [copy] = memory.getSpans();
		copy.attributes.tags.push("mutated snapshot");
		copy.events[0].attributes.tags.push("mutated snapshot");
		copy.parentContext["pi-memory-span"] = "mutated";
		copy.links[0].context["pi-memory-span"] = "mutated";
		memory.getMetrics()[0].context["pi-memory-span"] = "mutated";
	});
	return {
		open,
		fixtures: [
			{ id: 1, spans: memory.getSpans(), measurements: memory.getMetrics() },
			{ id: 2, spans: foreign.getSpans(), measurements: foreign.getMetrics() },
		],
	};
}

const normal = [];
for (const { name } of cases) normal.push(await observe(name));
const faults = {};
for (const { id, case: name, fault } of input.faults) faults[id] = await observe(name, fault);
console.log(JSON.stringify({
	schema: 1, runtime: "pi", modules: { root: rootUrl, testing: testingUrl }, cases, normal, faults,
	snapshot: await snapshot(input.opaqueCarrier),
}));
