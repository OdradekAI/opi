import assert from "node:assert/strict";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { join } from "node:path";
import { mock } from "node:test";
import { setImmediate as tick, setTimeout as realDelay } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";

const [mode, install, argument, base] = process.argv.slice(2);
const root = pathToFileURL(join(install, "node_modules/@earendil-works/pi-ai/dist") + "/");
const load = (file) => import(new URL(file, root));
const account = "acct-1";
const claims = Buffer.from(JSON.stringify({
    "https://api.openai.com/auth": { chatgpt_account_id: account },
})).toString("base64url");
const bearer = `fixture.${claims}.fixture`;
const completion = (kind, turn) => ({
    type: "response.done",
    response: {
        id: `resp_${kind}_${turn}`, status: "completed", output: [],
        usage: { input_tokens: 2, output_tokens: 1, total_tokens: 3 },
    },
});

function describe(body, key) {
    assert.equal(body.model, "gpt-5.4");
    assert.equal(body.prompt_cache_key, key);
    assert.equal(body.stream, true);
    const texts = body.input.map(({ role, content }) => {
        if (role === "developer") return null;
        assert.equal(role, "user");
        if (typeof content === "string") return content;
        return content.map(({ type, text }) => {
            assert.equal(type, "input_text");
            return text;
        }).join("");
    }).filter((text) => text !== null);
    for (const text of texts) assert.match(text, /^turn-[1-3]$/);
    return { input: texts, previous: body.previous_response_id ?? null, store: body.store ?? null };
}

async function peer() {
    const { WebSocketServer } = await import(pathToFileURL(join(install, "node_modules/ws/wrapper.mjs")));
    const websocket = new WebSocketServer({ noServer: true });
    const entries = new Map();
    const sockets = new Map();
    const wire = [];
    let connection = 0;
    const session = (headers) => {
        assert.ok(headers.authorization.startsWith("Bearer "));
        assert.equal(headers["chatgpt-account-id"], account);
        const key = headers["session-id"];
        assert.match(key, /^(pool|fallback)-/);
        assert.equal(headers["x-client-request-id"], key);
        return key;
    };
    const server = createServer(async (request, response) => {
        if (request.url === "/observe") {
            response.setHeader("connection", "close");
            response.end(JSON.stringify([...sockets.values()].map(({ key }) => key).sort()));
            return;
        }
        if (request.url === "/wire") {
            response.setHeader("connection", "close");
            response.end(JSON.stringify(wire));
            return;
        }
        assert.equal(request.method, "POST");
        assert.equal(request.url, "/codex/responses");
        const key = session(request.headers);
        const chunks = [];
        for await (const chunk of request) chunks.push(chunk);
        const bytes = Buffer.concat(chunks);
        const data = request.headers["content-encoding"] === "zstd" ? zstdDecompressSync(bytes) : bytes;
        const body = describe(JSON.parse(data), key);
        wire.push(["sse", key, body]);
        const event = completion("sse", body.input.at(-1).at(-1));
        response.writeHead(200, { "content-type": "text/event-stream", connection: "close" })
            .end(`data: ${JSON.stringify(event)}\n\n`);
    });
    server.on("upgrade", (request, socket, head) => {
        assert.equal(request.url, "/codex/responses");
        const key = session(request.headers);
        const previous = entries.get(key) ?? 0;
        entries.set(key, previous + 1);
        if (key.startsWith("fallback-") && previous === 0) {
            wire.push(["reject", key]);
            socket.end("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return;
        }
        websocket.handleUpgrade(request, socket, head, (ws) => {
            const id = ++connection;
            wire.push(["open", key, id]);
            sockets.set(id, { key, ws });
            ws.on("close", (code, reason) => {
                wire.push(["close", key, id, code, reason.toString()]);
                sockets.delete(id);
            });
            ws.on("message", (value) => {
                const body = JSON.parse(value);
                assert.equal(body.type, "response.create");
                const fields = describe(body, key);
                wire.push(["ws", key, id, fields]);
                ws.send(JSON.stringify(completion("ws", fields.input.at(-1).at(-1))));
            });
        });
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    console.log(`http://127.0.0.1:${server.address().port}`);
    process.on("SIGTERM", () => {
        for (const { ws } of sockets.values()) ws.terminate();
        websocket.close();
        server.close();
    });
}

async function observe() {
    const [{ createModels, cleanupSessionResources }, { fauxProvider, fauxAssistantMessage },
        { openaiCodexProvider }, { getOpenAICodexWebSocketDebugStats, resetOpenAICodexWebSocketDebugStats }] =
        await Promise.all([load("index.js"), load("providers/faux.js"), load("providers/openai-codex.js"),
            load("api/openai-codex-responses.js")]);
    const plan = JSON.parse(await readFile(argument, "utf8"));
    const faux = fauxProvider({ api: "faux:retention", minTokensPerChunk: 5, maxTokensPerChunk: 5 });
    const fauxModels = createModels();
    fauxModels.setProvider(faux.provider);
    const fauxModel = faux.getModel();
    const codex = createModels();
    codex.setProvider({
        ...openaiCodexProvider(), baseUrl: base,
        auth: { apiKey: { name: "Loopback fixture", async resolve() { return { auth: { apiKey: bearer, baseUrl: base } }; } } },
    });
    const model = {
        id: "gpt-5.4", name: "GPT-5.4", api: "openai-codex-responses", provider: "openai-codex",
        baseUrl: base, reasoning: true, input: ["text", "image"], contextWindow: 272000, maxTokens: 128000,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    };
    const observed = [];
    const sessions = new Set();
    const debug = () => [...sessions].filter((key) => getOpenAICodexWebSocketDebugStats(key)?.websocketFallbackActive).length;
    mock.timers.enable({ apis: ["setTimeout", "Date"], now: Date.now() });
    try {
        for (const { key, sdk, op, session, turn, disabled, ms } of plan) {
            let value = null;
            if (op === "call") {
                const local = sdk === "faux";
                if (local) faux.setResponses([fauxAssistantMessage("ok")]);
                else sessions.add(session);
                const messages = Array.from({ length: turn }, (_, index) => ({
                    role: "user", content: `turn-${index + 1}`, timestamp: 0,
                }));
                const call = (local ? fauxModels : codex).streamSimple(local ? fauxModel : model, { messages }, {
                    transport: "websocket-cached", sessionId: session,
                    ...(disabled ? { cacheRetention: "none" } : {}),
                    maxRetries: 0, signal: AbortSignal.timeout(4_000),
                });
                const events = [];
                for await (const event of call) events.push(event.type);
                const reply = await call.result();
                assert.equal(reply.stopReason, "stop", reply.errorMessage);
                value = {
                    events, text: reply.content.filter(({ type }) => type === "text").map(({ text }) => text).join(""),
                    id: reply.responseId ?? null, input: reply.usage.input, output: reply.usage.output,
                    read: reply.usage.cacheRead, write: reply.usage.cacheWrite, faux: local,
                };
            } else if (op === "cleanup") {
                assert.equal(cleanupSessionResources(session), undefined);
                value = { activeDebugFallbacks: debug() };
            } else if (op === "reset-pi-debug") {
                resetOpenAICodexWebSocketDebugStats();
                value = { activeDebugFallbacks: debug() };
            } else if (op === "advance") {
                mock.timers.tick(ms);
                await tick();
            } else if (op === "peer") {
                await realDelay(25);
                const reply = await fetch(base + "/observe");
                assert.ok(reply.ok);
                value = await reply.json();
            } else {
                assert.fail(`unknown fixture action ${op}`);
            }
            observed.push([key, value]);
        }
    } finally {
        cleanupSessionResources();
        resetOpenAICodexWebSocketDebugStats();
        mock.timers.reset();
    }
    console.log(JSON.stringify(observed));
}

if (mode === "peer") await peer();
else if (mode === "pi") await observe();
else assert.fail("expected the peer or Pi SDK observer");
