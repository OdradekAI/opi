import assert from "node:assert/strict";
import { access, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [product, root] = process.argv.slice(2);
const read = async (path) => JSON.parse(await readFile(path, "utf8"));
const fixture = await read(join(root, "input.json"));
const origin = new URL(fixture.origin);
assert.equal(origin.hostname, "127.0.0.1");
assert.ok(["http:", "https:"].includes(origin.protocol));
assert.ok(origin.port);
let localFetch = globalThis.fetch;
const blocked = [];
const fetchFixture = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== origin.origin) {
        blocked.push(url.hostname);
        throw Error("product image request escaped the fixture");
    }
    return localFetch(input, { ...init, redirect: "error" });
};
Object.defineProperty(globalThis, "fetch", {
    get: () => fetchFixture,
    set: (value) => { if (value !== fetchFixture) localFetch = value; },
});

async function importEntry(root, subpath) {
    const pkg = await read(join(root, "package.json"));
    assert.equal(pkg.version, "1.6.1");
    const specifier = pkg.exports[subpath]?.import ?? pkg.exports["./providers/*"].import
        .replace("*", subpath.slice("./providers/".length));
    return import(pathToFileURL(join(root, specifier)).href);
}

const sdk = fixture.entry === "sdk";
const productApi = sdk ? null : await importEntry(product, ".");
const aiPath = join(product, "..", "pi-ai");
const ai = sdk ? await importEntry(aiPath, ".") : null;
const sdkCredentials = sdk ? new ai.InMemoryCredentialStore() : null;
const openrouter = sdk ? await importEntry(aiPath, "./providers/openrouter") : null;
const provider = "openrouter";
const cwd = join(root, "workspace");
const agentDir = join(root, "agent");
const authPath = join(agentDir, "auth.json");
const modelsPath = join(agentDir, "models.json");
const baseUrl = `${origin.origin}/region/v1`;
const configuredHeaders = { "HTTP-Referer": "https://fixture.invalid/opi", "X-Title": "opi" };
let agentEvents = 0;
await writeFile(authPath, "{}");
await writeFile(modelsPath, JSON.stringify({ providers: { [provider]: {
    baseUrl, headers: configuredHeaders,
} } }));

async function open() {
    if (sdk) {
        const builtin = openrouter.openrouterProvider();
        const models = builtin.getAllModels().map((model) => ({ ...model, baseUrl }));
        const registry = ai.createModels({ credentials: sdkCredentials });
        registry.setProvider({ ...builtin, baseUrl, getAllModels: () => models });
        return { registry };
    }
    const { createAgentSessionServices, createAgentSessionFromServices, ModelRegistry, ModelRuntime, SessionManager } =
        productApi;
    // Use the normal product runtime and point its catalog refresh at the peer.
    const modelRuntime = await ModelRuntime.create({ authPath, modelsPath,
        catalogBaseUrl: origin.origin, allowModelNetwork: false });
    const services = await createAgentSessionServices({ cwd, agentDir, modelRuntime, resourceLoaderOptions: {
        noExtensions: true, noSkills: true, noPromptTemplates: true, noThemes: true,
    } });
    const model = services.modelRuntime.getModel("openai", "gpt-4.1");
    assert.ok(model, "active chat model");
    const { session } = await createAgentSessionFromServices({ services,
        sessionManager: SessionManager.inMemory(cwd), model, thinkingLevel: "off", noTools: true });
    session.subscribe(() => { ++agentEvents; });
    return { session, registry: new ModelRegistry(session.modelRuntime) };
}

async function close({ session }) {
    if (session) {
        session.dispose();
        await session.modelRuntime.settleCredentialWrites();
    }
}

async function setAccount(account, registry) {
    const key = `synthetic-openrouter-${account}`;
    const entry = account === "oauth" ? {
        type: "oauth", access: key, refresh: "synthetic-unused-refresh", expires: 0,
    } : account && { type: "api_key", key };
    if (sdk) {
        if (entry) await sdkCredentials.modify(provider, async () => entry);
        else await sdkCredentials.delete(provider);
        return;
    }
    await writeFile(authPath, JSON.stringify(entry ? { [provider]: entry } : {}));
    const report = await registry.refresh({ providers: [provider], allowNetwork: false });
    assert.equal(report.errors.size, 0);
}

function rates(cost) {
    return cost ? [cost.input, cost.output, cost.cacheRead, cost.cacheWrite] : null;
}

async function catalog(registry) {
    const available = (await registry.getAvailableOfType("image", provider)).map(({ id }) => id).sort();
    const global = (await registry.getAvailableOfType("image")).map(({ id }) => id).sort();
    assert.deepEqual(global, available);
    assert.deepEqual(await registry.getAvailableOfType("image", "openai"), []);
    return { available, known: fixture.lookup.map((id) => {
        const model = registry.getModelOfType("image", provider, id);
        return model ? {
            id: model.id, api: model.api, name: model.name, provider: model.provider, baseUrl: model.baseUrl,
            headers: Object.entries(model.headers ?? {}), input: model.input, output: model.output,
            inputLimits: model.inputLimits ?? null, rates: rates(model.cost),
        } : null;
    }) };
}

const exists = (path) => access(path).then(() => true, () => false);
async function waitReady(name) {
    const deadline = Date.now() + 7_000;
    while (Date.now() < deadline) {
        if (await exists(join(root, `${name}.ready`))) return;
        await delay(5);
    }
    throw Error(`image checkpoint timed out: ${name}`);
}

async function generate(registry, { id, name, mode, input = fixture.input, provider: owner = provider }) {
    const model = registry.getModelOfType("image", owner, id);
    if (!model) return { events: [["selection-error"]], selection: [owner, id] };
    const events = [];
    const abort = new AbortController();
    const gated = mode === "gated-body";
    if (mode === "pre-cancel") abort.abort();
    const operation = registry.generateImages(model, { input }, {
        signal: abort.signal, timeoutMs: 10_000,
        headers: { ...(sdk ? configuredHeaders : {}), "X-Fixture-Step": name, "X-Fixture-Option": "product-sdk" },
        onPayload(body) {
            events.push(["payload"]);
            return { ...body, fixture_hook: "applied" };
        },
        async onResponse({ status, headers }) {
            assert.ok(!gated || await exists(join(root, `${name}.body-release`)),
                "response observer ran before body release");
            events.push(["response", status, headers["x-fixture-attempt"] ?? null]);
        },
    });
    const [result] = await Promise.all([operation, (async () => {
        if (mode?.startsWith("cancel-") || gated) {
            await waitReady(name);
            if (mode !== "cancel-heads") await delay(70);
            if (gated) {
                assert.deepEqual(events, [["payload"]]);
                await writeFile(join(root, `${name}.release`), "");
            } else {
                abort.abort();
            }
        }
    })()]);
    events.push(["result", result.stopReason]);
    if (mode?.startsWith("cancel-")) await writeFile(join(root, `${name}.terminal`), "");
    const { model: resultId, provider: resultProvider, api, output, usage } = result;
    return { events, result: { model: resultId, provider: resultProvider, api, output,
        responseId: result.responseId ?? null, error: result.errorMessage ?? null,
        usage: usage ? [usage.input, usage.output, usage.cacheRead, usage.cacheWrite, usage.totalTokens] : null,
        cost: usage ? [...rates(usage.cost), usage.cost.total] : null,
    } };
}

let entry = await open();
const results = [];
for (const step of fixture.steps) {
    const { action, name } = step;
    if ("account" in step) await setAccount(step.account, entry.registry);
    if (action === "reopen") {
        await close(entry);
        entry = await open();
    }
    const { session, registry } = entry;
    const before = session && JSON.stringify(session.messages);
    let output;
    if (action === "generate") output = await generate(registry, step);
    else {
        if (action === "refresh") {
            assert.ok(!sdk);
            const report = await registry.refresh({ providers: [provider], allowNetwork: true, force: true });
            assert.equal(report.aborted, false);
            assert.deepEqual([...report.errors], []);
        }
        output = await catalog(registry);
    }
    if (session) {
        assert.equal(`${session.model.provider}:${session.model.id}`, "openai:gpt-4.1");
        assert.equal(JSON.stringify(session.messages), before);
    }
    results.push({ name, output });
}
assert.equal(agentEvents, 0);
assert.deepEqual(blocked, []);
await close(entry);
await writeFile(join(root, "result.json"), JSON.stringify(results, null, 2));
