import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { reply } from "../tool_arguments_q05_frames.mjs";

const emit = (value) => process.stdout.write(`SOAK ${JSON.stringify(value)}\n`);
const frame = (value) => `data: ${typeof value === "string" ? value : JSON.stringify(value)}\n\n`;
const text = (key, index) => `${key}/${index};`;
let batch;
const sockets = new Set();

async function handle(req, res) {
	assert.ok(batch, "unexpected request outside the declared batch");
	assert.equal(req.method, "POST");
	assert.equal(req.url, "/v1/chat/completions");
	assert.equal(req.headers.authorization, `Bearer ${batch.synthetic_key}`);
	const payload = [];
	for await (const part of req) payload.push(part);
	const body = JSON.parse(Buffer.concat(payload));
	const content = body.messages.at(-1).content;
	const key = Array.isArray(content) ? content[0]?.text : content;
	assert.equal(typeof key, "string");
	assert.ok(key.startsWith(`${batch.key_prefix}/`), `unexpected input key ${key}`);
	assert.ok(!batch.keys.has(key), `duplicate request ${key}`);
	assert.equal(req.headers["x-opi-fixture-session"], key);
	assert.equal(body.model, "gpt-4o");
	assert.equal(body.stream, true);
	assert.equal(body.stream_options?.include_usage, true);
	assert.equal(body.max_completion_tokens ?? body.max_tokens, batch.max_tokens);
	assert.ok(!("prompt_cache_key" in body));
	batch.keys.add(key);
	if (key === `${batch.key_prefix}/0`) batch.wire = { path: req.url, method: req.method, body, session: key };
	batch.open++;
	batch.peak = Math.max(batch.peak, batch.open);
	const current = batch;
	res.once("close", () => {
		current.open--;
		current.released++;
		current.interrupted += Number(!res.writableFinished);
	});
	if (batch.mode === "error") {
		res.writeHead(418, { "content-type": "application/json", connection: "close" });
		res.end(JSON.stringify({ error: { message: "controlled resource soak rejection", type: "fixture" } }));
		return;
	}
	res.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
	if (batch.mode === "long") {
		res.end(batch.longBody);
		return;
	}
	const base = { id: key, object: "chat.completion.chunk", created: 1, model: body.model };
	const chunks = (count) => Array.from({ length: count }, (_, i) => frame({ ...base, choices: [
		{ index: 0, delta: { ...(i === 0 && { role: "assistant" }), content: text(key, i) }, finish_reason: null },
	] })).join("");
	if (batch.mode === "cancel") {
		res.write(chunks(1)); // The client must close this response after consuming the prefix.
		return;
	}
	res.end(chunks(batch.text_chunks) + frame({ ...base, choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
		usage: { prompt_tokens: 11, completion_tokens: 5, total_tokens: 16 } }) + frame("[DONE]"));
}

const server = createServer((req, res) => handle(req, res).catch((error) => {
	console.error(error.message);
	process.exitCode = 1;
	batch?.faults.push(error.message);
	res.destroy();
}));
server.on("connection", (socket) => {
	sockets.add(socket);
	socket.once("close", () => sockets.delete(socket));
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
emit({ origin: `http://127.0.0.1:${server.address().port}/v1` });
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
	const command = JSON.parse(line);
	if (command.op === "prepare") {
		assert.equal(batch, undefined);
		assert.equal(sockets.size, 0);
		batch = { ...command, keys: new Set(), open: 0, peak: 0, released: 0, interrupted: 0, faults: [] };
		if (command.mode === "long") {
			batch.longBody = reply({ family: "chat", model: "gpt-4o" }, command.args, command.slice_chars).body;
		}
		emit({ ready: true });
	} else if (command.op === "settle") {
		const deadline = Date.now() + batch.cleanup_deadline_seconds * 1000;
		while ((sockets.size || batch.open) && Date.now() < deadline) await delay(5);
		const expected = Array.from({ length: command.count }, (_, i) => `${batch.key_prefix}/${i}`);
		emit({ requests: batch.keys.size, exact_keys: expected.every((key) => batch.keys.has(key)), peak: batch.peak,
			open: batch.open, sockets: sockets.size, released: batch.released, interrupted: batch.interrupted,
			wire: batch.wire, faults: batch.faults });
		batch = undefined;
	} else {
		assert.equal(command.op, "finish");
		assert.equal(batch, undefined);
		assert.equal(sockets.size, 0);
		const closed = once(server, "close");
		server.close();
		await closed;
		emit({ finished: true });
		break;
	}
}
