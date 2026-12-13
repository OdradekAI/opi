import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install] = process.argv.slice(2);
const input = JSON.parse(process.env.OPI_PAIRED_AGENT_INPUT);
const { model, endpoint, case: scenario } = input;

async function load(name) {
    const root = resolve(install, "node_modules", "@earendil-works", name);
    const metadata = JSON.parse(await readFile(resolve(root, "package.json")));
    return import(pathToFileURL(resolve(root, metadata.exports["."].import)).href);
}

const [{ Agent, streamProxy }, { createModels, createProvider }] = await Promise.all([
    load("pi-agent-core"),
    load("pi-ai"),
]);
const proxy = (model, context, options) =>
    streamProxy(model, context, { ...options, proxyUrl: endpoint, authToken: "fixture-token" });
let streamFn = proxy;
if (scenario.registered) {
    const models = createModels();
    models.setProvider(
        createProvider({
            id: model.provider,
            baseUrl: model.baseUrl,
            models: [model],
            auth: { apiKey: { name: "Fixture", resolve: async () => ({ auth: {} }) } },
            api: {
                [model.api.trim().toLowerCase()]: {
                    stream: () => { throw new Error("the near-match must not dispatch"); },
                    streamSimple: () => { throw new Error("the near-match must not dispatch"); },
                },
                [model.api]: { stream: proxy, streamSimple: proxy },
            },
        }),
    );
    streamFn = models.streamSimple.bind(models);
}

function tools(declarations) {
    return declarations.map((tool) => ({
        ...tool,
        label: tool.name,
        parameters: { type: "object", properties: {} },
        execute: () => { throw new Error("fixture tools are declaration-only"); },
    }));
}

const agent = new Agent({
    initialState: { model, systemPrompt: scenario.systemPrompt, tools: tools(scenario.initialTools ?? []) },
    streamFn,
});
const initial = structuredClone(agent.state.messages);
const events = [];
agent.subscribe(async (event) => {
    events.push(structuredClone(event));
    if (!input.pace) return;
    const frame = event.type === "message_start" && event.message.role === "assistant"
        ? "start" : event.assistantMessageEvent?.type;
    if (frame) {
        const response = await fetch(`${endpoint}/observed/${frame}`);
        if (response.status !== 204) throw new Error(`observation rejected: ${frame}`);
    }
});
const rounds = [];
for (const step of scenario.steps) {
    if (step.reload) agent.state.messages = JSON.parse(JSON.stringify(agent.state.messages));
    if (step.tools) agent.state.tools = tools(step.tools);
    const user = { role: "user", content: step.prompt, timestamp: 2 };
    if (step.pendingSystem) {
        await agent.prompt([{
            role: "system", content: "Extra instructions.", timestamp: 1,
            sections: { fixture: "<fixture>value</fixture>" },
            toolsAdded: [{ name: "unregistered", description: "Unregistered declaration",
                parameters: { type: "object", properties: {} } }],
            toolsRemoved: [{ name: "beta" }],
        }, user]);
    } else if (step.continue) {
        agent.state.messages.push(user);
        await agent.continue();
    } else {
        await agent.prompt(step.prompt);
    }
    rounds.push({
        events: events.splice(0),
        history: structuredClone(agent.state.messages),
        failed: agent.state.errorMessage !== undefined,
    });
}
process.stdout.write(JSON.stringify({ initial, rounds }));
