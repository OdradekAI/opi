import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [product, directory] = process.argv.slice(2);
const read = async (path) => JSON.parse(await readFile(path, "utf8"));
const fixture = await read(join(directory, "fixture.json"));
const origin = new URL(fixture.origin);
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.protocol, "http:");
assert.ok(origin.port);
let underlyingFetch = globalThis.fetch;
const blocked = [];
const loopbackFetch = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== origin.origin) {
        blocked.push(url.origin);
        throw Error("request escaped the classifier fixture");
    }
    return underlyingFetch(input, { ...init, redirect: "error" });
};
Object.defineProperty(globalThis, "fetch", {
    get: () => loopbackFetch,
    set: (value) => { if (value !== loopbackFetch) underlyingFetch = value; },
});

const pkg = await read(join(product, "package.json"));
assert.equal(pkg.version, "1.6.1");
const { createAgentSessionServices, createAgentSessionFromServices, ModelRegistry, SessionManager } =
    await import(pathToFileURL(join(product, pkg.exports["."].import)).href);
const cwd = join(directory, "workspace");
const agentDir = join(directory, "pi");
const auth = join(agentDir, "auth.json");
const [activeProvider, activeModel] = fixture.active.split(":");
const provider = fixture.provider;
let agentEvents = 0;

async function open() {
    const services = await createAgentSessionServices({ cwd, agentDir, resourceLoaderOptions: {
        noExtensions: true, noSkills: true, noPromptTemplates: true, noThemes: true,
    } });
    const model = services.modelRuntime.getModel(activeProvider, activeModel);
    assert.ok(model);
    const { session } = await createAgentSessionFromServices({ services,
        sessionManager: SessionManager.inMemory(cwd), model, thinkingLevel: "off", noTools: true });
    session.subscribe(() => { ++agentEvents; });
    return { session, registry: new ModelRegistry(session.modelRuntime) };
}

async function close({ session }) {
    session.dispose();
    await session.modelRuntime.settleCredentialWrites();
}

async function classify(registry, step) {
    const model = registry.getModelOfType("classifier", provider, step.model);
    if (!model) return { events: [["selection"]] };
    const events = [];
    const abort = new AbortController();
    const context = { state: { fixture: "product" },
        questions: { approved: { type: "bool", instructions: "Inspect the fixture",
            criteria: { true: "Fixture found", false: "Fixture missing" } } },
        ...(fixture.images && { images: [{ type: "image", mimeType: "image/png", data: "cG5n" }] }),
    };
    const result = await registry.classify(model, context, {
        signal: abort.signal, timeoutMs: 5000, headers: { "x-fixture-step": step.name },
        onPayload(body) {
            events.push(["payload"]);
            return { ...body, fixture_hook: "applied" };
        },
        onResponse({ status }) {
            events.push(["response", status]);
            if (step.mode === "hold") abort.abort();
        },
    });
    events.push(["result", result.stopReason]);
    return { events, result: { api: result.api, provider: result.provider, model: result.model,
        probability: result.answers.approved?.probability ?? null, id: result.responseId ?? null,
        error: result.errorMessage ?? null, cause: null } };
}

let entry = await open();
const output = [];
for (const step of fixture.steps) {
    if (step.mode === "reopen") {
        await close(entry);
        entry = await open();
    }
    const { registry, session } = entry;
    if (step.set) {
        const credentials = await read(auth);
        credentials[provider] = { type: "api_key", key: step.set };
        await writeFile(auth, JSON.stringify(credentials));
        await registry.refresh({ providers: [provider], allowNetwork: false });
    }
    const before = JSON.stringify(session.messages);
    const model = registry.getModelOfType("classifier", provider, step.model);
    const result = step.action === "call" ? await classify(registry, step) : {
        known: model ? [model.api, model.id] : null,
        available: (await registry.getAvailableOfType("classifier", provider)).map(({ id }) => id).sort(),
    };
    assert.equal(JSON.stringify(session.messages), before);
    assert.equal(`${session.model.provider}:${session.model.id}`, fixture.active);
    output.push({ name: step.name, output: result });
}
await close(entry);
assert.equal(agentEvents, 0);
assert.deepEqual(blocked, []);
console.log(JSON.stringify(output));
