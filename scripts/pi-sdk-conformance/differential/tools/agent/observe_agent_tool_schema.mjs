import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { piPackage } from "../pi_runtime.mjs";
import { zstdDecompressSync } from "node:zlib";
import { responseFrames } from "../wire_q05_frames.mjs";

const [install, executable, casesFile, version] = process.argv.slice(2);
const load = piPackage(install, version, "@earendil-works/pi-ai");
const [{ Agent }, { createModels, createProvider }, { WebSocketServer }] = await Promise.all([
    piPackage(install, version, "@earendil-works/pi-agent-core")(), load(),
    import(pathToFileURL(resolve(install, "node_modules/ws/wrapper.mjs")).href),
]);
const cases = JSON.parse(await readFile(casesFile, "utf8"));
const pixel = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aLK0AAAAASUVORK5CYII=";
const bedrockEnv = {
    AWS_BEDROCK_FORCE_HTTP1: "1", AWS_ACCESS_KEY_ID: "Q05FIXTUREACCESS",
    AWS_SECRET_ACCESS_KEY: "q05-fixture-secret", AWS_SESSION_TOKEN: "q05-fixture-session",
    AWS_REGION: "us-west-2",
};

async function observePi(scenario, route) {
    const { api, provider, key, base, family } = route;
    const compat = scenario.compat_strict === undefined ? undefined : family === "anthropic"
        ? { supportsStrictTools: scenario.compat_strict } : { supportsStrictMode: scenario.compat_strict };
    let model = {
        id: route.model, name: route.model, api, provider, baseUrl: base, reasoning: false,
        input: scenario.action === "image" ? ["text", "image"] : ["text"],
        contextWindow: 128000, maxTokens: 4096, compat,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    };
    const adapter = await load("api/" + api);
    const models = createModels();
    let env = family === "bedrock" ? bedrockEnv : {};
    if (route.profile === "azure") {
        const { azureProvider } = await load("providers/azure");
        const published = azureProvider();
        model = published.getModels().find(({ id }) => id === route.model);
        assert.ok(model);
        env = { AZURE_OPENAI_BASE_URL: base, AZURE_OPENAI_API_KEY: key };
        models.setProvider(published);
    } else {
        models.setProvider(createProvider({
            id: provider, models: [model], api: { stream: adapter.stream, streamSimple: adapter.streamSimple },
            auth: { apiKey: { name: "Fixture", resolve: async () => ({ auth: family === "bedrock" ? {} : { apiKey: key } }) } },
        }));
    }
    const trace = [];
    function register(def, index) {
        return {
            name: def.name, description: def.description, label: def.name, parameters: def.input_schema,
            constrainedSampling: def.constrained_sampling,
            async execute(id, args, _signal, update) {
                trace.push(["execute", id, structuredClone(args), def.description]);
                update({ content: [{ type: "text", text: "in progress" }], details: {} });
                if (scenario.action === "throw") throw new Error("fixture execution failed");
                if (scenario.action === "error-result") return {
                    content: [{ type: "text", text: "fixture tool error" }], details: {}, isError: true,
                };
                if (scenario.action === "multiline") return {
                    content: ["part one", "part two"].map((text) => ({ type: "text", text })), details: {},
                };
                if (scenario.action === "blank") return {
                    content: [{ type: "text", text: "\ufeff \t" }], details: {},
                };
                if (scenario.action === "image") return {
                    content: [{ type: "text", text: "fixture image" },
                        { type: "image", mimeType: "image/png", data: pixel }], details: {},
                };
                return { content: [{ type: "text", text: "fixture tool result" }], details: { fixture: "structured" } };
            },
            fixtureRegistration: "fixture-" + index,
        };
    }
    const tools = [scenario.definition, ...(scenario.also ?? [])].map(register);
    if (scenario.direct) {
        const context = { messages: [{ role: "user", content: "Run the fixture lookup.", timestamp: 1 }], tools };
        const stream = adapter.streamSimple(model, context, {
            env: bedrockEnv, toolChoice: scenario.direct, maxTokens: 128, maxRetries: 0,
        });
        for await (const event of stream) trace.push(["stream", structuredClone(event)]);
        const result = await stream.result();
        return { id: scenario.id, trace, history: [], failure: result.errorMessage ?? null };
    }
    const agent = new Agent({
        toolExecution: "sequential",
        initialState: {
            model, systemPrompt: "Only the fixture lookup is allowed.",
            tools: scenario.install === "duplicate" ? tools : [],
        },
        streamFn(selected, context, options) {
            trace.push(["dispatch"]);
            return models.streamSimple(selected, context, {
                ...options, maxTokens: 128, maxRetries: 0, cacheRetention: "none",
                env,
                // Bedrock uses its own HTTP client and rejects custom fetch.
                ...(family === "bedrock" ? {} : { fetch(input, init) {
                    const target = input instanceof Request ? input.url : input;
                    assert.equal(new URL(target).origin, origin);
                    return fetch(input, init);
                } }),
                onPayload() { trace.push(["payload"]); },
                onResponse(response) { trace.push(["response", response.status]); },
            });
        },
        async beforeToolCall({ args, context, toolCall }) {
            const registration = context.tools.find((tool) => tool.name === toolCall.name).fixtureRegistration;
            trace.push(["authorize", structuredClone(args), registration]);
            if (scenario.policy === "deny") return { block: true, reason: "Fixture policy denied the call." };
            if (scenario.policy === "veto") return { block: true, reason: "Fixture veto blocked the call." };
        },
        async afterToolCall({ toolCall, isError, result }) {
            trace.push(["after", toolCall.id, isError, structuredClone(result.content)]);
            if (scenario.action === "throw") {
                return { isError: false, content: [{ type: "text", text: "fixture recovered" }] };
            }
        },
    });
    if (scenario.install === "replace") agent.state.tools = [register({
        ...scenario.definition, description: "original registration",
        input_schema: { type: "object", properties: { value: { type: "string" } } },
    }, 9)];
    if (scenario.install !== "duplicate") agent.state.tools = tools;
    if (scenario.install === "reject-replacement") agent.state.tools = [
        register({ ...scenario.definition, description: "Rejected replacement A" }, 7),
        register({ ...scenario.definition, description: "Rejected replacement B" }, 8),
    ];
    agent.subscribe((event) => trace.push(["event", structuredClone(event)]));
    let error;
    try {
        await agent.prompt("Run the fixture lookup.");
    } catch (cause) {
        error = String(cause);
    }
    return {
        id: scenario.id, registration_error: null,
        definitions: agent.state.tools.map(({ name, description, parameters, constrainedSampling }) =>
            ({ name, description, input_schema: parameters, constrained_sampling: constrainedSampling })),
        trace, history: agent.state.messages, failure: agent.state.errorMessage ?? error ?? null,
    };
}

const websocket = new WebSocketServer({ noServer: true });
let active;
function readBody(bytes, headers) {
    const encoding = headers["content-encoding"];
    assert.ok(encoding === undefined || encoding === "zstd", String(encoding));
    return JSON.parse(encoding === "zstd" ? zstdDecompressSync(bytes) : bytes);
}

function record(batch, kind, request, body) {
    batch.wire.push({ kind, method: request.method, path: request.url, headers: request.headers, body });
}

function reply(batch) {
    const index = batch.wire.length - 1;
    assert.ok(index < 4, "unexpected extra model request");
    if (index === 0 && batch.scenario.reject_strict) {
        const bedrock = batch.route.family === "bedrock";
        const message = batch.scenario.reject_strict === "limit" ? "The compiled grammar is too large." : "Fixture rejected the request.";
        return {
            status: 400, contentType: "application/json",
            headers: bedrock ? { "x-amzn-errortype": "ValidationException" } : {},
            body: JSON.stringify(bedrock ? { message }
                : { type: "error", error: { type: "invalid_request_error", message } }),
        };
    }
    const tool = index === (batch.scenario.reject_strict ? 1 : 0) && batch.scenario.args !== undefined;
    const args = JSON.stringify(batch.scenario.args ?? {});
    const split = args.indexOf(":") + 1;
    const calls = [{ value: 0, id: "fixture01", name: "lookup", parts: [args.slice(0, split), args.slice(split)], args }];
    return {
        status: 200,
        ...responseFrames(batch.route, ["fixture complete"], tool ? "tools" : "text",
            { calls, responseId: "fixture_response_" + index }),
    };
}

const server = createServer(async (request, response) => {
    const batch = active;
    try {
        assert.ok(batch);
        const parts = [];
        for await (const part of request) parts.push(part);
        record(batch, "http", request, readBody(Buffer.concat(parts), request.headers));
        const result = reply(batch);
        response.writeHead(result.status, { "content-type": result.contentType, ...result.headers });
        response.end(result.body);
    } catch (error) {
        if (!batch) throw error;
        batch.faults.push(String(error));
        response.destroy();
    }
});
server.on("upgrade", (request, socket, head) => {
    const batch = active;
    assert.ok(batch && batch.route.auth === "codex", "unexpected upgrade");
    batch.upgrades.push({ path: request.url, authorization: request.headers.authorization });
    if (batch.route.transport !== "websocket") {
        socket.end("HTTP/1.1 426 Upgrade Required\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    websocket.handleUpgrade(request, socket, head, (ws) => {
        ws.on("error", (error) => batch.faults.push(String(error)));
        ws.on("message", (bytes) => {
            try {
                record(batch, "websocket", request, JSON.parse(bytes));
                for (const frame of reply(batch).ws) ws.send(frame);
            } catch (error) {
                batch.faults.push(String(error));
                ws.terminate();
            }
        });
    });
});

server.listen(0, "127.0.0.1");
await once(server, "listening");
const origin = "http://127.0.0.1:" + server.address().port;
const rust = spawn(executable, [], { stdio: ["pipe", "pipe", "inherit"] });
const rustClosed = once(rust, "exit");
const rustOutput = createInterface({ input: rust.stdout, crlfDelay: Infinity })[Symbol.asyncIterator]();

async function observe(side, scenario) {
    const source = scenario.route;
    const base = origin + (side === "rust" ? source.rust_suffix ?? source.suffix : source.suffix);
    assert.equal(new URL(base).origin, origin);
    const route = { ...source, base };
    active = { scenario, route, wire: [], faults: [], upgrades: [] };
    let observed;
    if (side === "pi") observed = await observePi(scenario, route);
    else {
        rust.stdin.write(JSON.stringify({ ...scenario, route }) + "\n");
        const line = await rustOutput.next();
        assert.equal(line.done, false, "missing Rust observation " + scenario.id);
        observed = JSON.parse(line.value);
    }
    assert.equal(observed.id, scenario.id);
    assert.deepEqual(active.faults, [], scenario.id);
    const { wire, upgrades } = active;
    active = undefined;
    return { observed, wire, upgrades };
}

const observations = [];
try {
    for (const scenario of cases) {
        const pi = await observe("pi", scenario);
        const rust = await observe("rust", scenario);
        observations.push({ id: scenario.id, pi, rust });
    }
    rust.stdin.end();
    assert.deepEqual(await rustClosed, [0, null]);
    process.stdout.write(JSON.stringify(observations));
} finally {
    if (rust.exitCode === null) rust.kill();
    for (const socket of websocket.clients) socket.terminate();
    websocket.close();
    server.closeAllConnections();
    server.close();
}
