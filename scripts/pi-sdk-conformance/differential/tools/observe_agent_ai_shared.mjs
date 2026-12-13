import assert from "node:assert/strict";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install] = process.argv.slice(2);
const input = JSON.parse(process.env.OPI_PAIRED_AGENT_INPUT);
const { endpoint, scenario, fixture, model: base } = input;
const importer = pathToFileURL(resolve(install, "package.json")).href;
const load = (name) => import(import.meta.resolve("@earendil-works/" + name, importer));
const [{ Agent, streamProxy }, { createModels, createProvider }] = await Promise.all([
    load("pi-agent-core"), load("pi-ai"),
]);
const models = createModels();
const published = new Map();
const saved = new Map();
const auth = [];
const executions = [];

function register(id, revision = "v1") {
    const route = fixture.routes.find((row) => row.id === id);
    const record = { ...base, id: route.model, name: route.model, api: route.api };
    const proxy = (model, context, options) => streamProxy(model, context, {
        ...options, transport: "auto", proxyUrl: `${endpoint}/${id}/${revision}`,
        authToken: options.apiKey,
    });
    published.set(id, { record, proxy });
    models.setProvider(createProvider({
        id: base.provider, baseUrl: base.baseUrl,
        models: [...published.values()].map(({ record }) => record),
        api: Object.fromEntries([...published.values()].map(({ record, proxy }) =>
            [record.api, { stream: proxy, streamSimple: proxy }])),
        auth: { apiKey: { name: "Fixture", resolve: async () => {
            auth.push(revision);
            return { auth: { apiKey: "fixture-" + revision } };
        } } },
    }));
    saved.set(id, models.getModel(base.provider, record.id));
}

for (const id of scenario.install) register(id);
const inventory = () => models.getModels(base.provider).map((model) => model.id).sort();
const user = (content) => ({ role: "user", content, timestamp: Date.now() });
const ack = async (frame) => {
    const response = await fetch(`${endpoint}/observed/${frame}`);
    assert.equal(response.status, 204);
};
const before = inventory();
const calls = [];
const agentRuns = [];

async function sdk(entry, model, prompt, onStart) {
    const context = { messages: [user(prompt)] };
    const authStart = auth.length;
    const stream = entry === "native" ? models.stream(model, context) : models.streamSimple(model, context);
    const events = [];
    for await (const event of stream) {
        events.push(structuredClone(event));
        if (event.type === "start") onStart?.();
        if (event.type !== "done" && event.type !== "error") await ack(event.type);
    }
    calls.push({ entry, prompt, events, result: await stream.result(), auth: auth.slice(authStart) });
}

function tools(defs) {
    return defs.map(({ name, description, typed }) => ({
        name, description, label: name,
        parameters: { type: "object", properties: { n: { type: typed ? "integer" : "number" } },
            ...(typed ? { required: ["n"] } : {}) },
        async execute(id, args) {
            executions.push({ id, args, name, description });
            return { content: [{ type: "text", text: description }], details: {} };
        },
    }));
}

async function observeAgent(selected, initial, steps) {
    const agent = new Agent({
        initialState: { model: selected, tools: tools(initial) },
        streamFn: models.streamSimple.bind(models),
    });
    const events = [];
    let staged = false;
    let steered = false;
    agent.subscribe(async (event) => {
        events.push(structuredClone(event));
        const frame = event.type === "message_start" && event.message.role === "assistant"
            ? "start" : event.assistantMessageEvent?.type;
        if (scenario.kind === "dynamic" && frame === "toolcall_start" && !staged) {
            staged = true;
            agent.state.tools = tools(fixture.nextTools);
        }
        if (scenario.kind === "steering" && event.type === "message_end" &&
            event.message.role === "system" && event.message.toolsAdded?.length && !steered) {
            steered = true;
            agent.steer(user("queued by declaration"));
        }
        if ((event.type === "message_start" || event.type === "message_end") && event.message.role === "system") {
            const response = await fetch(`${endpoint}/checkpoint/${event.type}`);
            assert.equal(response.status, 204);
        }
        if (frame) await ack(frame);
    });
    for (const step of steps) {
        if (step.model) {
            agent.state.messages = JSON.parse(JSON.stringify(agent.state.messages));
            agent.state.model = saved.get(step.model);
        }
        if (step.tools) agent.state.tools = tools(step.tools);
        await agent.prompt(step.prompt);
        agentRuns.push({
            events: events.splice(0), history: structuredClone(agent.state.messages),
            failed: agent.state.errorMessage !== undefined,
        });
    }
    return { staged, steered };
}

let checkpoints = {};
if (scenario.kind === "routes") {
    for (const id of ["upper", "lower"]) {
        const record = saved.get(id);
        await sdk("simple", record, "simple " + id);
        await sdk("native", record, "native " + id);
        await sdk("simple", { ...record, id: "detached-" + id, name: "Detached " + id }, "detached " + id);
    }
    checkpoints = await observeAgent(saved.get("upper"), [], [
        { prompt: "agent upper" }, { model: "lower", prompt: "agent lower" }, { model: "upper", prompt: "agent return" },
    ]);
} else if (scenario.kind === "upsert") {
    await sdk("simple", saved.get("upper"), "captured upper", () => register("upper", "v2"));
    await sdk("simple", saved.get("upper"), "new upper");
    await sdk("simple", saved.get("lower"), "sibling lower");
} else if (scenario.kind === "missing") {
    for (const [index, api] of fixture.missing.entries()) {
        await sdk("simple", { ...saved.get("upper"), api }, "unknown " + index);
    }
} else if (scenario.kind === "dynamic") {
    checkpoints = await observeAgent(saved.get("upper"), fixture.oldTools, [
        { prompt: "execute old lookup" },
        { prompt: "execute revised lookup" },
        { prompt: "only reorder", tools: [...fixture.nextTools].reverse() },
        { prompt: "remove all", tools: [] },
    ]);
} else {
    assert.equal(scenario.kind, "steering");
    checkpoints = await observeAgent(saved.get("upper"), [], [
        { prompt: "trigger declaration", tools: [fixture.oldTools[0]] },
    ]);
}

console.log(JSON.stringify({ before, after: inventory(), auth, calls, agentRuns, executions, checkpoints }));
