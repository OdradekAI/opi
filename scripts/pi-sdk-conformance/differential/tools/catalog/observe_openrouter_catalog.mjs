import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { access, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [product, dir] = process.argv.slice(2);
const parse = async (path) => JSON.parse(await readFile(path, "utf8"));
const pkg = await parse(join(product, "package.json"));
assert.equal(pkg.version, "1.6.1");
const { ModelRuntime } = await import(pathToFileURL(join(product, pkg.exports["."].import)).href);
const fixture = await parse(join(dir, "input.json"));
const origin = new URL(fixture.origin).origin;
assert.equal(new URL(origin).hostname, "127.0.0.1");
const nativeFetch = globalThis.fetch;
const escaped = [];
globalThis.fetch = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== origin) {
        escaped.push(url.hostname);
        throw new Error("Request escaped the loopback fixture");
    }
    return nativeFetch(input, init);
};

const provider = "openrouter";
const authPath = join(dir, "auth.json");
const modelsPath = join(dir, "models.json");
const modelsStorePath = join(dir, "models-store.json");
const open = () => ModelRuntime.create({
    authPath, modelsPath, modelsStorePath, catalogBaseUrl: origin, allowModelNetwork: fixture.offline,
});
const key = (account) => `synthetic-openrouter-${account}`;
const sorted = (rows) => rows.sort((left, right) => left.id < right.id ? -1 : Number(left.id > right.id));

function project(model) {
    const rates = (source) => [source.input, source.output, source.cacheRead, source.cacheWrite];
    return {
        id: model.id, api: model.api, context: model.contextWindow, max: model.maxTokens,
        cost: model.cost ? rates(model.cost) : null,
        tiers: (model.cost?.tiers ?? []).map((tier) => [tier.inputTokensAbove, rates(tier)]),
    };
}

async function snapshot() {
    const bytes = await readFile(modelsStorePath).catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return null;
    });
    if (!bytes) return [null, null];
    const entry = JSON.parse(bytes)[provider];
    if (!entry) return [null, null];
    assert.equal(typeof entry.checkedAt, "number");
    assert.equal(entry.etag, undefined);
    assert.equal(entry.lastModified, undefined);
    assert.ok(!bytes.includes(Buffer.from("synthetic-openrouter-")));
    const operation = (model) => model.type ?? "chat";
    const rows = (type) => sorted(entry.models.filter((model) => operation(model) === type));
    const ids = (type) => rows(type).map((model) => [model.id, model.api]);
    return [createHash("sha256").update(bytes).digest("hex"), {
        chat: rows("chat").map(project), image: ids("image"), classifier: ids("classifier"),
    }];
}

async function cancelWhenHeld(name, controller, finished) {
    for (let attempt = 0; attempt < 700 && !finished(); attempt++) {
        if (await access(join(dir, `${name}.ready`)).then(() => true, () => false)) {
            controller.abort();
            return;
        }
        await delay(10);
    }
    throw new Error("Account response did not start");
}

async function send(runtime, id) {
    const model = runtime.getModel(provider, id);
    assert.ok(model, "fixture model appears in ModelRuntime");
    const stream = runtime.streamSimple(model, {
        messages: [{ role: "user", content: "Check the OpenRouter catalog", timestamp: 0 }],
    });
    const events = [];
    for await (const event of stream) events.push(event.type);
    const message = await stream.result();
    if (message.stopReason === "error" || message.stopReason === "aborted") {
        return { id, events, error: message.errorMessage };
    }
    return {
        id: message.model, events, text: message.content.filter((part) => part.type === "text").map((part) => part.text).join(""),
        tokens: [message.usage.input, message.usage.output], cost: message.usage.cost.total,
    };
}

let previous;
const steps = [];
for (const step of fixture.steps) {
    const stored = step.account === "oauth"
        ? { type: "oauth", access: key("oauth"), refresh: "synthetic-unused-refresh", expires: 0 }
        : step.account ? { type: "api_key", key: key(step.account) } : null;
    await writeFile(authPath, JSON.stringify(stored ? { [provider]: stored } : {}));
    await writeFile(modelsPath, JSON.stringify({ providers: { [provider]: {
        baseUrl: `${origin}/${step.endpoint}`, headers: { "HTTP-Referer": "https://fixture.invalid/opi" },
    } } }));
    const [before] = await snapshot();
    let runtime = await open();
    let report = { aborted: false, errors: new Map() };
    if (step.op !== "offline") {
        const controller = new AbortController();
        let settled = false;
        const refresh = runtime.refresh({ providers: [provider], allowNetwork: true,
            force: step.op === "force", signal: controller.signal }).finally(() => { settled = true; });
        if (step.op === "cancel") {
            [report] = await Promise.all([refresh, cancelWhenHeld(step.name, controller, () => settled)]);
        } else {
            report = await refresh;
        }
    }
    const [after, snapshotData] = await snapshot();
    runtime = await open();
    const sends = [];
    if (step.reuse) await previous.setRuntimeApiKey(provider, key(step.account));
    for (const id of step.send ?? []) sends.push(await send(step.reuse ? previous : runtime, id));
    steps.push({
        name: step.name, changed: before !== after, cancelled: report.aborted,
        error: report.errors.get(provider)?.message ?? null, stored: snapshotData,
        listed: sorted([...(await runtime.getAvailable(provider))]).map(project),
        session: sorted([...runtime.getModels(provider)]).map(project), sends,
    });
    previous = runtime;
}
assert.deepEqual(escaped, []);
await writeFile(join(dir, "result.json"), JSON.stringify(steps, null, 2));
