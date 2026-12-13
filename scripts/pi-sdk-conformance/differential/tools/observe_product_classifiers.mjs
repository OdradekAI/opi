import assert from "node:assert/strict";
import { access, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [product, directory] = process.argv.slice(2);
const read = async (path) => JSON.parse(await readFile(path, "utf8"));
const fixture = await read(join(directory, "input.json"));
const origin = new URL(fixture.origin);
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.protocol, "https:");
assert.ok(origin.port);

let fetchLocal = globalThis.fetch;
const blocked = [];
const fetchFixture = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== origin.origin) {
        blocked.push(url.origin);
        throw Error("product classifier request escaped the fixture");
    }
    return fetchLocal(input, { ...init, redirect: "error" });
};
Object.defineProperty(globalThis, "fetch", {
    get: () => fetchFixture,
    set: (value) => { if (value !== fetchFixture) fetchLocal = value; },
});

const pkg = await read(join(product, "package.json"));
assert.equal(pkg.version, "1.6.1");
const { createAgentSessionServices, createAgentSessionFromServices, ModelRegistry, SessionManager } =
    await import(pathToFileURL(join(product, pkg.exports["."].import)).href);
const provider = "github-copilot";
const cwd = join(directory, "workspace");
const agentDir = join(directory, "agent");
const [modelProvider, modelId] = fixture.activeModel.split(":");
let agentEvents = 0;

async function open() {
    const services = await createAgentSessionServices({ cwd, agentDir, resourceLoaderOptions: {
        noExtensions: true, noSkills: true, noPromptTemplates: true, noThemes: true,
    } });
    const model = services.modelRuntime.getModel(modelProvider, modelId);
    assert.ok(model, "active chat model");
    const { session } = await createAgentSessionFromServices({ services,
        sessionManager: SessionManager.inMemory(cwd), model, thinkingLevel: "off", noTools: true });
    session.subscribe(() => { ++agentEvents; });
    return { session, registry: new ModelRegistry(session.modelRuntime) };
}

async function close({ session }) {
    session.dispose();
    await session.modelRuntime.settleCredentialWrites();
}

async function setAccount(account, registry) {
    const entry = account && {
        type: "oauth", access: `tid=fixture-${account.name};proxy-ep=${origin.host}/account-${account.name};`,
        refresh: "synthetic-unused-grant", expires: account.expired ? 1_000 : 4_102_444_800_000,
        availableModelIds: account.chat, availableClassifierModelIds: account.classifiers,
    };
    await writeFile(join(agentDir, "auth.json"), JSON.stringify(entry ? { [provider]: entry } : {}));
    await registry.refresh({ providers: [provider], allowNetwork: false });
}

async function waitFor(name, checkpoint) {
    const marker = join(directory, `${name}.${checkpoint}`);
    const deadline = Date.now() + 8_000;
    while (Date.now() < deadline) {
        if (await access(marker).then(() => true, () => false)) return;
        await delay(5);
    }
    throw Error(`classifier checkpoint timed out: ${name}.${checkpoint}`);
}

async function cancelAfter({ name, mode }, abort) {
    if (mode === "cancel-headers" || mode === "cancel-body") await waitFor(name, "ready");
    if (mode !== "cancel-headers") {
        await waitFor(name, mode === "cancel-backoff" ? "headers-503" : "headers-200");
        await delay(50);
    }
    abort.abort();
}

async function classify(registry, step) {
    const { id, name, mode } = step;
    const owner = step.provider ?? provider;
    const model = registry.getModelOfType("classifier", owner, id);
    if (!model) return { events: [["selection-error"]], selection: [owner, id] };
    const events = [];
    const abort = new AbortController();
    if (mode === "pre-cancel") abort.abort();
    const operation = registry.classify(model, fixture.context, {
        signal: abort.signal, timeoutMs: 10_000,
        headers: { "X-Fixture-Option": "product-sdk", "X-Fixture-Step": name },
        onPayload(body) {
            events.push(["payload"]);
            return { ...body, fixture_hook: "applied" };
        },
        async onResponse({ status, headers }) {
            events.push(["response", status, headers["x-fixture-attempt"] ?? null]);
            await writeFile(join(directory, `${name}.headers-${status}`), "");
        },
    });
    const [result] = await Promise.all([operation, mode?.startsWith("cancel-") && cancelAfter(step, abort)]);
    events.push(["result", result.stopReason]);
    const { model: resultId, provider: resultProvider, api, usage } = result;
    return { events, result: { model: resultId, provider: resultProvider, api,
        responseId: result.responseId ?? null, probability: result.answers.approved?.probability ?? null,
        usage: usage ? [usage.input, usage.output, usage.cacheRead, usage.cacheWrite, usage.totalTokens] : null,
        cost: usage?.cost.total ?? null, error: result.errorMessage ?? null,
    } };
}

let entry = await open();
const results = [];
for (const step of fixture.steps) {
    const { action, name } = step;
    if (action === "reopen") {
        await close(entry);
        entry = await open();
    }
    const { session, registry } = entry;
    const before = JSON.stringify(session.messages);
    if ("account" in step) await setAccount(step.account, registry);
    let output;
    if (action === "classify") output = await classify(registry, step);
    else {
        const available = (await registry.getAvailableOfType("classifier", provider)).map((model) => model.id).sort();
        const records = fixture.lookup.map((id) => {
            const model = registry.getModelOfType("classifier", provider, id);
            return model ? [model.id, model.api, model.name, model.contextWindow, model.baseUrl] : null;
        });
        output = { available, records };
    }
    assert.equal(`${session.model.provider}:${session.model.id}`, fixture.activeModel);
    assert.equal(JSON.stringify(session.messages), before);
    results.push({ name, output });
}
assert.equal(agentEvents, 0);
assert.deepEqual(blocked, []);
await close(entry);
await writeFile(join(directory, "result.json"), JSON.stringify(results, null, 2));
