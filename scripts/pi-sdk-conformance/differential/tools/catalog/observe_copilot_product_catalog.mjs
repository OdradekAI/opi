import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { access, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [product, directory] = process.argv.slice(2);
const read = async (path) => JSON.parse(await readFile(path, "utf8"));
const fixture = await read(join(directory, "input.json"));
const origin = new URL(fixture.origin);
assert.equal(origin.hostname, "127.0.0.1");
const escaped = [];
const fetchLocal = globalThis.fetch;
globalThis.fetch = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== origin.origin) {
        escaped.push(url.hostname);
        throw new Error("Request escaped the catalog fixture");
    }
    return fetchLocal(input, { ...init, redirect: "error" });
};
const pkg = await read(join(product, "package.json"));
assert.equal(pkg.version, "1.6.1");
const { ModelRuntime } = await import(pathToFileURL(join(product, pkg.exports["."].import)).href);

const provider = "github-copilot";
const authPath = join(directory, "auth.json");
const modelsPath = join(directory, "models.json");
const modelsStorePath = join(directory, "models-store.json");
const open = () => ModelRuntime.create({ authPath, modelsPath, modelsStorePath,
    catalogBaseUrl: origin.origin, allowModelNetwork: false });

async function account(name) {
    const stored = fixture.accounts[name];
    await writeFile(authPath, JSON.stringify(stored ? { [provider]: {
        type: "oauth",
        access: `tid=catalog-${name};proxy-ep=${origin.host}/account-${name};`,
        refresh: "synthetic-unused-catalog-grant",
        expires: stored.expired ? 0 : 4_102_444_800_000,
        availableModelIds: stored.chat,
        availableClassifierModelIds: stored.classifiers,
    } } : {}));
}

function chat(model) {
    return { id: model.id, type: "chat", api: model.api, name: model.name, context: model.contextWindow,
        max: model.maxTokens, cost: model.cost ? [
            model.cost.input, model.cost.output, model.cost.cacheRead, model.cost.cacheWrite,
        ] : null };
}

const chatRows = (rows) => Object.fromEntries(rows.map((model) => [model.id, chat(model)]));
const ids = (rows) => rows.map((model) => model.id).sort();

async function snapshot() {
    const bytes = await readFile(modelsStorePath).catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return null;
    });
    if (!bytes) return [null, null];
    const entry = JSON.parse(bytes)[provider];
    if (!entry) return [null, null];
    assert.ok(!bytes.includes(Buffer.from("tid=catalog-")));
    return [createHash("sha256").update(bytes).digest("hex"), {
        checked: typeof entry.checkedAt === "number",
        lastModified: entry.lastModified ?? null,
        etag: entry.etag ?? null,
        models: entry.models.map((model) => {
            if (model.type === "classifier") {
                return { id: model.id, type: model.type, name: model.name, api: model.api,
                    context: model.contextWindow };
            }
            return chat(model);
        }),
    }];
}

async function refresh(runtime, step) {
    const abort = new AbortController();
    const update = runtime.refresh({ providers: [provider], allowNetwork: true,
        force: step.op !== "normal", signal: abort.signal });
    if (step.op !== "cancel") return update;
    for (let attempt = 0; attempt < 800; ++attempt) {
        if (await access(join(directory, `${step.name}.ready`)).then(() => true, () => false)) {
            abort.abort();
            return update;
        }
        await delay(10);
    }
    throw new Error("Catalog body did not reach the held response");
}

async function send(runtime, id) {
    const model = runtime.getModel(provider, id);
    assert.ok(model, "chat record");
    const stream = runtime.streamSimple(model, {
        messages: [{ role: "user", content: "Check the Copilot catalog", timestamp: 0 }],
    });
    const events = [];
    for await (const event of stream) events.push(event.type);
    const message = await stream.result();
    assert.equal(message.stopReason, "stop", message.errorMessage);
    return { id: message.model, events, tokens: [message.usage.input, message.usage.output],
        text: message.content.filter((chunk) => chunk.type === "text").map((chunk) => chunk.text).join(""),
        cost: message.usage.cost.total };
}

async function classify(runtime, id) {
    const model = runtime.getModelOfType("classifier", provider, id);
    assert.ok(model, "classifier record");
    const heads = [];
    const result = await runtime.classify(model, {
        state: { fixture: "copilot-catalog" },
        questions: { approved: { type: "bool", instructions: "Inspect the fixture",
            criteria: { true: "Contains a fixture", false: "Missing" } } },
    }, { onResponse({ status }) { heads.push(status); } });
    assert.equal(result.stopReason, "stop", result.errorMessage);
    return { id, api: result.api, responseId: result.responseId ?? null,
        probability: result.answers.approved.probability, heads };
}

const steps = [];
let pickerRuntime;
for (const step of fixture.steps) {
    await account(step.account);
    const [before] = await snapshot();
    let runtime = await open();
    const report = step.op === "offline" ? { aborted: false, errors: new Map() } : await refresh(runtime, step);
    const [after, stored] = await snapshot();
    runtime = await open();
    if (!step.reuse_picker) pickerRuntime = runtime;
    else await pickerRuntime.refresh({ providers: [provider], allowNetwork: false });
    const picker = ids(pickerRuntime.getAvailableSnapshot().filter((model) => model.provider === provider));
    const selected = (step.select ?? []).map((id) => [id, picker.includes(id)]);
    const chats = [];
    for (const id of step.send ?? []) chats.push(await send(runtime, id));
    const classified = [];
    for (const id of step.classify ?? []) classified.push(await classify(runtime, id));
    steps.push({ name: step.name, changed: before !== after, stored, cancelled: report.aborted,
        error: report.errors.has(provider), listed: chatRows(await runtime.getAvailable(provider)),
        all: chatRows(runtime.getModels(provider)), picker, selected, chats,
        classifiers: ids(await runtime.getAvailableOfType("classifier", provider)), classified });
}
assert.deepEqual(escaped, []);
await writeFile(join(directory, "result.json"), JSON.stringify(steps, null, 2));
