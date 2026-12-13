import assert from "node:assert/strict";
import { getEventListeners, once } from "node:events";
import { createServer } from "node:http";
import { dirname, join } from "node:path";
import { hrtime, stdin, stdout } from "node:process";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";

const importer = pathToFileURL(join(dirname(process.argv[2]), "package.json")).href;
const packageName = "@earendil-works/pi-ai";
const entry = import.meta.resolve(packageName, importer);
const { createModels, createProvider, fauxProvider, fauxAssistantMessage } = await import(entry);
const chat = await import(import.meta.resolve(`${packageName}/api/openai-completions`, importer));

const fetch = globalThis.fetch;
globalThis.fetch = (input, options) => {
	const url = new URL(input instanceof Request ? input.url : input);
	assert.equal(url.hostname, "127.0.0.1", "only the loopback SSE peer is admitted");
	return fetch(input, options);
};

function responseStatus() {
	let status;
	return {
		get status() { return status; },
		onResponse(response) {
			assert.equal(status, undefined, "duplicate response callback");
			status = response.status;
		},
	};
}

async function terminal(stream, iter, events, prefix) {
	if (prefix) {
		const end = (await iter.next()).value;
		assert.equal(end.type, "text_end");
		assert.equal(end.contentIndex, 0);
		assert.equal(end.content, prefix);
		events.push(["text_end", 0, end.content]);
	}
	const next = await iter.next();
	const terminalObserved = hrtime.bigint();
	assert.equal(next.done, false);
	const event = next.value;
	assert.equal(event.type, "error");
	assert.equal(event.reason, "aborted");
	assert.equal((await iter.next()).done, true, "event after the cancellation terminal");
	const message = await stream.result();
	const resultObserved = hrtime.bigint();
	assert.deepEqual(event.error, message);
	const { input, output, cacheRead, cacheWrite, totalTokens, cost } = message.usage;
	assert.equal(message.stopReason, "aborted");
	assert.deepEqual([input, output, cacheRead, cacheWrite, cost.total], [0, 0, 0, 0, 0]);
	assert.deepEqual(message.content.map((item) => {
		assert.equal(item.type, "text");
		return item.text;
	}), prefix ? [prefix] : []);
	events.push(["error", event.reason]);
	return { message, events, terminalObserved, resultObserved, text: prefix ? [prefix] : [] };
}

function sample(began, freed, outcome, wire, trace) {
	assert.ok(began <= freed, "resource closed before cancellation");
	const { message, events, text, terminalObserved, resultObserved } = outcome;
	const { input, output, cacheRead, cacheWrite, totalTokens, cost } = message.usage;
	return {
		latency: Number(freed - began),
		releaseBeforeTerminal: freed <= terminalObserved,
		releaseBeforeResult: freed <= resultObserved,
		trace: trace && {
			response_status: 200, events, eof: true,
			delivery: "fulfilled-message", stop: message.stopReason,
			api: message.api, provider: message.provider, model: message.model, text,
			response_id: message.responseId ?? null,
			usage: [input, output, cacheRead, cacheWrite, totalTokens ?? 0],
			raw_total_tokens: totalTokens ?? null,
			cost: [cost.input, cost.output, cost.cacheRead, cost.cacheWrite, cost.total],
			error: message.errorMessage ?? null, wire,
		},
	};
}

async function fauxLane(fixture, count, trace) {
	const faux = fauxProvider({ api: "faux:q05-cancel" });
	const models = createModels();
	models.setProvider(faux.provider);
	const model = faux.getModel();
	const context = { messages: [] };
	const timers = new Set();
	const reply = fauxAssistantMessage([]);
	const samples = [];
	for (let i = 0; i < count; i++) {
		const controller = new AbortController();
		const entered = Promise.withResolvers();
		const released = Promise.withResolvers();
		const response = responseStatus();
		faux.setResponses([(_context, options) => new Promise((resolve, reject) => {
			const signal = options.signal;
			assert.ok(signal && !signal.aborted);
			const timer = setTimeout(() => reject(new Error("the watchdog timer fired")), fixture.factory_timer_ms);
			timers.add(timer);
			const onAbort = () => {
				clearTimeout(timer);
				signal.removeEventListener("abort", onAbort);
				assert.ok(timers.delete(timer));
				released.resolve(hrtime.bigint());
				assert.ok(!getEventListeners(signal, "abort").includes(onAbort));
				resolve(reply);
			};
			signal.addEventListener("abort", onAbort);
			entered.resolve();
		})]);
		const stream = models.streamSimple(model, context, {
			signal: controller.signal, cacheRetention: "none", onResponse: response.onResponse,
		});
		await entered.promise;
		assert.equal(response.status, 200);
		const iter = stream[Symbol.asyncIterator]();
		const began = hrtime.bigint();
		controller.abort();
		const outcome = await terminal(stream, iter, [], "");
		const freed = await released.promise;
		assert.ok(freed <= outcome.terminalObserved);
		assert.equal(faux.getPendingResponseCount(), 0);
		assert.equal(timers.size, 0);
		samples.push(sample(began, freed, outcome, null, trace));
	}
	assert.equal(faux.state.callCount, count);
	return samples;
}

async function wireLane(fixture, count, trace) {
	let pending, requests = 0;
	const server = createServer(async (request, response) => {
		const { resolve } = pending;
		requests++;
		assert.equal(request.method, "POST");
		assert.equal(request.url, "/v1/chat/completions");
		assert.equal(request.headers.authorization, `Bearer ${fixture.api_key}`);
		const chunks = [];
		for await (const chunk of request) chunks.push(chunk);
		const body = JSON.parse(Buffer.concat(chunks));
		assert.equal(body.model, "gpt-4o");
		assert.equal(body.stream, true);
		const wire = { method: request.method, path: request.url, authorization: request.headers.authorization, body };
		response.socket.once("close", () => resolve({ freed: hrtime.bigint(), wire }));
		response.writeHead(200, { "content-type": "text/event-stream", "transfer-encoding": "chunked", connection: "close" });
		response.write(fixture.sse);
		// Leave the response body open for the SDK to disconnect.
	});
	server.listen(0, "127.0.0.1");
	await once(server, "listening");
	const model = {
		id: "gpt-4o", name: "Q05 OpenAI Chat", provider: "openai", api: "openai-completions",
		baseUrl: `http://127.0.0.1:${server.address().port}/v1`, reasoning: false, input: ["text"],
		contextWindow: 128000, maxTokens: 4096, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	};
	const models = createModels();
	models.setProvider(createProvider({
		id: "openai", models: [model], api: { stream: chat.stream, streamSimple: chat.streamSimple },
		auth: { apiKey: { name: "fixture", resolve: async () => ({ auth: { apiKey: fixture.api_key } }) } },
	}));
	const samples = [];
	try {
		for (let i = 0; i < count; i++) {
			pending = Promise.withResolvers();
			const controller = new AbortController();
			const response = responseStatus();
			const stream = models.streamSimple(model, { messages: [{
				role: "user", content: [{ type: "text", text: fixture.prompt }], timestamp: 0,
			}] }, {
				signal: controller.signal, cacheRetention: "none", onResponse: response.onResponse,
				maxTokens: fixture.max_tokens, apiKey: fixture.api_key, maxRetries: 0,
			});
			const iter = stream[Symbol.asyncIterator]();
			assert.equal((await iter.next()).value.type, "start");
			const start = (await iter.next()).value;
			assert.equal(start.type, "text_start");
			assert.equal(start.contentIndex, 0);
			const delta = (await iter.next()).value;
			assert.equal(delta.type, "text_delta");
			assert.equal(delta.contentIndex, 0);
			assert.equal(delta.delta, fixture.prefix);
			assert.equal(response.status, 200);
			const events = [["start"], ["text_start", 0], ["text_delta", 0, fixture.prefix]];
			const began = hrtime.bigint();
			controller.abort();
			const outcome = await terminal(stream, iter, events, fixture.prefix);
			const { freed, wire } = await pending.promise;
			assert.equal(requests, i + 1);
			samples.push(sample(began, freed, outcome, wire, trace));
		}
	} finally {
		server.close();
		await once(server, "close");
	}
	return samples;
}

async function run(fixture, command) {
	const { scenario, concurrency, requests, trace } = command;
	assert.ok(concurrency > 0 && requests % concurrency === 0);
	assert.ok(scenario === "faux_factory" || scenario === "openai_chat_sse");
	const lane = scenario === "faux_factory" ? fauxLane : wireLane;
	const samples = (await Promise.all(Array.from({ length: concurrency }, () => (
		lane(fixture, requests / concurrency, trace)
	)))).flat();
	return {
		latencies_ns: samples.map((item) => item.latency),
		release_before_terminal: samples.filter((item) => item.releaseBeforeTerminal).length,
		release_before_result: samples.filter((item) => item.releaseBeforeResult).length,
		traces: samples.map((item) => item.trace).filter(Boolean),
	};
}

const commands = createInterface({ input: stdin, crlfDelay: Infinity });
const emit = (value) => stdout.write(`CANCEL_Q05 ${JSON.stringify(value)}\n`);
let fixture, stopped = false;
for await (const line of commands) {
	const command = JSON.parse(line);
	if (!fixture) {
		fixture = command;
		emit({ ready: true, entry });
	} else if (command.op === "batch") {
		emit(await run(fixture, command));
	} else {
		assert.equal(command.op, "finish");
		emit({ finished: true });
		stopped = true;
		commands.close();
		break;
	}
}
assert.ok(stopped, "controller exited before finish");
