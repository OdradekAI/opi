import assert from "node:assert/strict";
import { dirname, join } from "node:path";
import { hrtime, stdin, stdout } from "node:process";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";

const importer = pathToFileURL(join(dirname(process.argv[2]), "package.json")).href;
const entry = import.meta.resolve("@earendil-works/pi-ai", importer);
const { createModels, fauxProvider, fauxAssistantMessage } = await import(entry);
globalThis.fetch = () => { throw new Error("Faux reached the network"); };

function messageTrace(message) {
	const { api, provider, model, stopReason, content, usage } = message;
	const { input, output, cacheRead, cacheWrite, totalTokens, cost } = usage;
	return {
		text: content[0].text, reason: stopReason, api, provider, model,
		usage: [input, output, cacheRead, cacheWrite, totalTokens],
		cost: [cost.input, cost.output, cost.cacheRead, cost.cacheWrite, cost.total],
	};
}

function eventTrace(event) {
	switch (event.type) {
		case "start": return ["start"];
		case "text_start": return ["text_start", event.contentIndex];
		case "text_delta": return ["text_delta", event.contentIndex, event.delta];
		case "text_end": return ["text_end", event.contentIndex, event.content];
		case "done": return ["done", event.reason, messageTrace(event.message)];
		default: throw new Error(`Unexpected Faux Q05 event ${event.type}`);
	}
}

function timerStepNs() {
	let earlier = hrtime.bigint();
	let minimum = Infinity;
	for (let i = 0; i < 4096; i++) {
		const later = hrtime.bigint();
		const elapsed = Number(later - earlier);
		if (elapsed > 0) minimum = Math.min(elapsed, minimum);
		earlier = later;
	}
	assert.ok(Number.isFinite(minimum));
	return minimum;
}

function consumer({ prompt, text, token_size }) {
	const faux = fauxProvider({ api: "faux:q05", tokenSize: { min: token_size, max: token_size } });
	const models = createModels();
	models.setProvider(faux.provider);
	const model = faux.getModel();
	const context = { messages: [{ role: "user", content: [{ type: "text", text: prompt }], timestamp: 0 }] };
	const options = { cacheRetention: "none" };

	async function one(mode, trace) {
		const events = [];
		let joined = "";
		const began = hrtime.bigint();
		let message;
		if (mode === "complete") {
			message = await models.completeSimple(model, context, options);
		} else {
			const stream = models.streamSimple(model, context, options);
			for await (const event of stream) {
				if (event.type === "text_delta") joined += event.delta;
				if (trace) events.push(eventTrace(event));
			}
			message = await stream.result();
		}
		const elapsed = Number(hrtime.bigint() - began);
		assert.equal(message.stopReason, "stop");
		assert.equal(message.content.length, 1);
		assert.equal(message.content[0].type, "text");
		assert.equal(message.content[0].text, text);
		if (mode === "stream") assert.equal(joined, text);
		return [elapsed, trace ? { events, result: messageTrace(message) } : null];
	}

	return {
		prepare(count) {
			assert.equal(faux.getPendingResponseCount(), 0);
			const template = fauxAssistantMessage(text);
			faux.setResponses(Array(count).fill(template));
		},
		async run({ mode, concurrency, requests, trace }) {
			assert.ok(concurrency > 0 && requests % concurrency === 0);
			assert.ok(mode === "complete" || mode === "stream");
			const count = requests / concurrency;
			const callsBefore = faux.state.callCount;
			const began = hrtime.bigint();
			const lanes = await Promise.all(Array.from({ length: concurrency }, async () => {
				const lane = [];
				for (let i = 0; i < count; i++) lane.push(await one(mode, trace));
				return lane;
			}));
			const wall_ns = Number(hrtime.bigint() - began);
			assert.equal(faux.state.callCount - callsBefore, requests);
			assert.equal(faux.getPendingResponseCount(), 0);
			const latencies_ns = [];
			const traces = [];
			for (const lane of lanes) for (const [elapsed, trace] of lane) {
				latencies_ns.push(elapsed);
				if (trace) traces.push(trace);
			}
			return { wall_ns, latencies_ns, traces };
		},
	};
}

const commands = createInterface({ input: stdin, crlfDelay: Infinity });
const emit = (value) => stdout.write(`FAUX_Q05 ${JSON.stringify(value)}\n`);
let client, prepared, finished;
let stopped = false;
for await (const line of commands) {
	const command = JSON.parse(line);
	if (!client) {
		client = consumer(command);
		emit({ ready: true, timer_step_ns: timerStepNs(), entry });
	} else if (command.op === "prepare") {
		assert.ok(!prepared && !finished);
		client.prepare(command.requests);
		prepared = command;
		emit({ prepared: true });
	} else if (command.op === "run") {
		assert.ok(prepared && !finished);
		finished = await client.run(prepared);
		prepared = undefined;
		emit({ wall_ns: finished.wall_ns });
	} else if (command.op === "samples") {
		assert.ok(finished);
		emit({ latencies_ns: finished.latencies_ns, traces: finished.traces });
		finished = undefined;
	} else if (command.op === "finish") {
		assert.ok(!prepared && !finished);
		emit({ finished: true });
		stopped = true;
		commands.close();
		break;
	} else {
		throw new Error(`Unexpected command ${command.op}`);
	}
}
assert.ok(stopped, "Q05 controller exited before finish");
