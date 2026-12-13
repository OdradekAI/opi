import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { open, readFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixture, dir, mode, wire] = process.argv.slice(2);
const input = JSON.parse(readFileSync(fixture, "utf8"));
const consumer = pathToFileURL(join(dirname(resolve(snapshot)), "telemetry-public-consumer.mjs"));
const pkg = "@earendil-works/pi-telemetry";
const modules = Object.fromEntries(Object.entries({ root: pkg, render: pkg + "/render", testing: pkg + "/testing" })
	.map(([key, name]) => [key, import.meta.resolve(name, consumer)]));

if (mode === "resolve") {
	const outcomes = {};
	for (const [key, url] of Object.entries(modules)) {
		try {
			await import(url);
			outcomes[key] = "loaded";
		} catch (error) {
			outcomes[key] = error.code;
		}
	}
	console.log(JSON.stringify(outcomes));
} else if (mode === "clock-step") {
	const { epoch, samples } = input.clock;
	let mono = 0, wall = epoch;
	Object.defineProperty(globalThis, "performance", { value: { timeOrigin: epoch, now: () => mono } });
	Date.now = () => wall;
	const { InMemoryTelemetryContext, telemetryNow } = await import(modules.root);
	const anchored = samples.map(([time, step]) => {
		mono = time;
		wall = epoch + step;
		return telemetryNow() - epoch;
	});
	mono = 10;
	wall = epoch + 2;
	const root = new InMemoryTelemetryContext();
	await root.startSpan({ name: "parent" }, async (span) => {
		mono += 3;
		wall += 30_000;
		span.addEvent("after-step");
		await span.startSpan({ name: "child" }, () => {});
		mono += 4;
	});
	root.counter("step").add(1);
	const [trace] = (await root.findTraces()).traces;
	console.log(JSON.stringify({
		anchored,
		spans: trace.spans.map((span) => [span.name, span.startedMs - epoch, span.endedMs - span.startedMs]),
		event: trace.spans[0].events[0].timeMs,
		metric: (await root.findMetrics({ name: "step" }))[0].intervalMs - epoch,
	}));
} else if (mode === "wire") {
	const { renderTrace } = await import(modules.render);
	const span = JSON.parse(readFileSync(wire, "utf8"));
	try {
		console.log(JSON.stringify({ text: renderTrace([span]) }));
	} catch (error) {
		console.log(JSON.stringify({ error: error.name }));
	}
} else {
	const root = await import(modules.root);
	const renderer = await import(modules.render);
	const testing = await import(modules.testing);
	const { InMemoryTelemetryContext, telemetryNow } = root;
	const { renderTrace } = renderer;
	const { createTelemetryAdapterConformance } = testing;

	function render() {
		const rounded = input.render.round[0];
		const bits = new DataView(new ArrayBuffer(8));
		bits.setBigUint64(0, 0x4314f0f2653b3771n);
		const value = bits.getFloat64(0);
		const host = {
			...rounded, name: "host-values", endedMs: Infinity,
			attributes: { value, list: [value, Infinity, NaN] },
			events: [{ name: "nan", timeMs: NaN, attributes: {} }, { name: "min", timeMs: -Infinity, attributes: {} }],
		};
		return {
			...Object.fromEntries(Object.entries(input.render).map(([name, data]) => [name, renderTrace(data)])),
			host_values: renderTrace([host]),
		};
	}

	const carrier = (id) => ({
		"pi-memory-scope": "external", "pi-memory-span": "anchor", "pi-memory-trace": id,
	});
	async function query() {
		const recorder = new InMemoryTelemetryContext();
		for (const id of input.ids) await recorder.extract(carrier(id)).startSpan({ name: id }, () => {});
		const firstPage = await recorder.findTraces();
		const defaultLength = firstPage.traces.length;
		let token = firstPage.cursor;
		const traces = [...firstPage.traces];
		let cursorShape = true, cursorRoundtrip = true, replays = 0;
		while (token !== undefined) {
			const value = JSON.parse(token);
			const tail = traces.at(-1);
			cursorShape &&= Array.isArray(value) && value[1] === tail.traceId;
			cursorRoundtrip &&= value[0] === tail.spans[0].startedMs && JSON.stringify(value) === token;
			const page = await recorder.findTraces({ limit: 1, cursor: JSON.stringify(value) });
			traces.push(...page.traces);
			token = page.cursor;
			assert.ok(++replays <= input.ids.length, "cursor must advance");
		}
		const cursorBounds = [];
		for (const [after, current] of [["𐀀", "\ue000"], ["\ue000", "𐀀"]]) {
			const trace = await recorder.getTrace(current);
			const cursor = JSON.stringify([trace.spans[0].startedMs, after]);
			cursorBounds.push((await recorder.findTraces({ cursor, name: current })).traces.length);
		}
		const zero = async (name) => {
			try {
				const result = await recorder.findTraces({ limit: 0, name });
				return [result.traces.length, result.cursor !== undefined];
			} catch (error) {
				return error.name;
			}
		};
		const invalidCursor = [];
		for (const cursor of ["!", "{}"]) {
			try {
				const page = await recorder.findTraces({ cursor });
				invalidCursor.push(page.traces.length);
			} catch (error) {
				invalidCursor.push(error.name);
			}
		}
		return {
			default_length: defaultLength, cursor_shape: cursorShape, cursor_roundtrip: cursorRoundtrip,
			pages_cover_all: new Set(traces.map((trace) => trace.traceId)).size === input.ids.length
				&& traces.length === input.ids.length && traces.every((trace) => trace.spans[0].name === trace.traceId),
			ordered: traces.every((trace, i) => i === 0 || traces[i - 1].spans[0].startedMs >= trace.spans[0].startedMs),
			pages_after_default: replays, cursor_bounds: cursorBounds,
			zero_matched: await zero(undefined), zero_empty: await zero("missing"), invalid_cursor: invalidCursor,
		};
	}

	async function clock() {
		const recorder = new InMemoryTelemetryContext();
		const before = Date.now();
		const anchoredBefore = telemetryNow();
		await recorder.startSpan({ name: "clock" }, async (span) => {
			await new Promise((done) => setTimeout(done, 3));
			span.addEvent("elapsed");
			recorder.counter("clock-count").add(1);
		});
		const anchoredAfter = telemetryNow();
		const after = Date.now();
		const [{ spans: [span] }] = (await recorder.findTraces()).traces;
		const [metric] = await recorder.findMetrics({ name: "clock-count" });
		return { before, after, start: span.startedMs, end: span.endedMs,
			event: span.events[0].timeMs, interval: metric.intervalMs, anchoredBefore, anchoredAfter };
	}

	async function direct() {
		const rows = [];
		for (const phase of ["none", "start", "attributes", "event", "status", "finish"]) {
			const memory = new InMemoryTelemetryContext();
			const order = [];
			const marker = new Error("host-" + phase);
			const check = (name) => {
				order.push(name);
				if (name === phase) throw marker;
			};
			const host = {
				async startSpan(options, callback) {
					check("start");
					const result = await memory.startSpan(options, (span) => callback({
						setAttributes(attributes) { check("attributes"); span.setAttributes(attributes); },
						addEvent(name, attributes) { check("event"); span.addEvent(name, attributes); },
						setStatus(status) { check("status"); span.setStatus(status); },
					}));
					check("finish");
					return result;
				},
			};
			let error = null, source = true;
			try {
				await host.startSpan({ name: "direct" }, (span) => {
					order.push("body");
					span.setAttributes({ visible: true });
					span.addEvent("ready");
					span.setStatus({ status: "ok" });
				});
			} catch (caught) {
				error = caught.message;
				source = caught === marker;
			}
			const records = memory.getSpans().map(({ settled, status, attributes, events }) => ({
				settled, status: status.status, attributes: Object.keys(attributes).length, events: events.length,
			}));
			rows.push({ phase, order, error, source, records });
		}
		return rows;
	}

	async function outputFile(path) {
		try {
			return JSON.parse(await readFile(path, "utf8"));
		} catch (error) {
			if (error.code === "ENOENT") return [];
			throw error;
		}
	}

	async function exportCases() {
		const rows = [];
		for (const fault of ["none", "flush", "close", "both"]) {
			const path = join(dir, "pi-" + fault + ".json");
			const order = [];
			const memory = new InMemoryTelemetryContext();
			const flushError = new Error("flush-marker"), closeError = new Error("close-marker");
			let beforeCommit, file;
			const test = createTelemetryAdapterConformance(async () => ({
				context: memory,
				async getSpans() {
					order.push("flush:begin");
					const reached = memory.getSpans();
					assert.equal(reached[0]?.settled, true);
					beforeCommit ??= await outputFile(path);
					if (fault === "flush" || fault === "both") {
						order.push("flush:error");
						throw flushError;
					}
					const rows = reached.filter(({ settled }) => settled).map(({ name, status, events }) => ({
						name, status: status.status, events: events.map(({ name }) => name),
					}));
					if (file) {
						assert.deepEqual(await outputFile(path), rows);
						order.push("flush:unchanged");
					} else {
						file = await open(path, "wx");
						await file.writeFile(JSON.stringify(rows));
						await file.sync();
						order.push("flush:commit");
					}
					return reached;
				},
				async [Symbol.asyncDispose]() {
					order.push("close:begin");
					await new Promise((resolve) => setImmediate(resolve));
					if (file) {
						await file.close();
						assert.equal(file.fd, -1);
					}
					order.push("release");
					if (fault === "close" || fault === "both") throw closeError;
				},
			})).find((entry) => entry.name.startsWith("admits once synchronously"));
			let outcome = "passed";
			const causes = [];
			try {
				await test.run();
			} catch (error) {
				outcome = "failed";
				if (error === flushError || error === closeError) causes.push(error.message);
				else {
					assert.equal(error.suppressed, flushError);
					assert.equal(error.error, closeError);
					causes.push(flushError.message, closeError.message);
				}
			}
			rows.push({ fault, outcome, order, before_commit: beforeCommit, committed: await outputFile(path), causes });
		}
		return rows;
	}

	async function statusWire() {
		const memory = new InMemoryTelemetryContext();
		await memory.startSpan({ name: "status-only" }, (span) => span.setStatus({ status: "error" }));
		const [trace] = (await memory.findTraces()).traces;
		return { ...trace.spans[0], id: "status-only", traceId: "local", startedMs: 0, endedMs: 1 };
	}

	const memory = new InMemoryTelemetryContext();
	console.log(JSON.stringify({
		modules,
		exports: { root: Object.keys(root), render: Object.keys(renderer), testing: Object.keys(testing),
			memory_lifecycle: [typeof memory.flush, typeof memory.close, typeof memory[Symbol.asyncDispose]] },
		render: render(), query: await query(), clock: await clock(), direct: await direct(),
		export: await exportCases(), status_wire: await statusWire(),
	}));
}
