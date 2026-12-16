import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { access, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [product, dir] = process.argv.slice(2);
const read = async (file) => JSON.parse(await readFile(file, "utf8"));
const pkg = await read(join(product, "package.json"));
assert.equal(pkg.version, "1.6.1");
const { ModelRuntime } = await import(pathToFileURL(join(product, pkg.exports["."].import)).href);
const fixture = await read(join(dir, "input.json"));
const origin = new URL(fixture.origin).origin;
assert.equal(new URL(origin).hostname, "127.0.0.1");
const nativeFetch = globalThis.fetch;
const unexpectedRequests = [];
globalThis.fetch = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== origin) {
        unexpectedRequests.push(url.hostname);
        throw new Error("Request escaped the loopback fixture");
    }
    return nativeFetch(input, init);
};

const store = join(dir, "models-store.json");
const credentials = Object.fromEntries([
    ...fixture.keys.map((provider) => [provider, { type: "api_key", key: "synthetic-catalog-key" }]),
    ...fixture.oauth.map((provider) => [provider, {
        type: "oauth", access: "synthetic-expired-access", refresh: "synthetic-refresh", expires: 0,
    }]),
]);
await writeFile(join(dir, "auth.json"), JSON.stringify(credentials));
if (fixture.seed) await writeFile(store, JSON.stringify(fixture.seed));

const open = () => ModelRuntime.create({
    authPath: join(dir, "auth.json"), modelsPath: join(dir, "models.json"),
    modelsStorePath: store, catalogBaseUrl: fixture.origin, allowModelNetwork: false,
});
const readStore = async () => {
    const bytes = await readFile(store).catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return null;
    });
    return bytes ? [createHash("sha256").update(bytes).digest("hex"), JSON.parse(bytes)] : [null, {}];
};
const types = (model) => model.type ?? "chat";
function project(model) {
    const type = types(model);
    const row = { id: model.id, type, name: model.name ?? null, api: model.api ?? null };
    if (type === "image") return row;
    row.context = model.contextWindow ?? null;
    if (type === "classifier") return row;
    row.max = model.maxTokens ?? null;
    row.cost = model.cost ? ["input", "output", "cacheRead", "cacheWrite"].map((field) => model.cost[field]) : null;
    return row;
}
function unique(models) {
    return [...new Map(models.map((model) => [JSON.stringify([types(model), model.id]), model])).values()];
}
function projectedStore(data) {
    return Object.fromEntries(Object.entries(data).map(([provider, entry]) => [provider, {
        checked: entry.checkedAt !== undefined,
        lastModified: entry.lastModified ?? null, etag: entry.etag ?? null,
        models: unique(entry.models).map(project),
    }]));
}
async function cancelWhenHeld(name, controller, done) {
    const marker = join(dir, `${name}.ready`);
    for (let i = 0; i < 800 && !done(); i++) {
        if (await access(marker).then(() => true, () => false)) {
            controller.abort();
            return;
        }
        await delay(10);
    }
    throw new Error("Catalog response did not start");
}

let runtime = await open();
const configured = [];
for (const provider of fixture.providers) {
    if (await runtime.checkAuth(provider)) configured.push(provider);
}
const steps = [];
for (const step of fixture.steps) {
    const [before, previous] = await readStore();
    let report = { aborted: false, errors: new Map() };
    if (step.op !== "offline") {
        const controller = new AbortController();
        let settled = false;
        const refresh = runtime.refresh({
            providers: fixture.providers, allowNetwork: true,
            force: step.op !== "normal", signal: controller.signal,
        }).finally(() => { settled = true; });
        if (step.op === "cancel") {
            [report] = await Promise.all([refresh, cancelWhenHeld(step.name, controller, () => settled)]);
        } else {
            report = await refresh;
        }
    }
    const [after, data] = await readStore();
    const lookup = (current, provider, entries) => unique(entries)
        .map((model) => current.getModelOfType(types(model), provider, model.id))
        .filter(Boolean).map(project);
    const immediate = Object.fromEntries(Object.entries(previous).map(([provider, entry]) =>
        [provider, lookup(runtime, provider, entry.models).filter((row) => row.id.startsWith("fixture-"))]));
    runtime = await open();
    const visible = Object.fromEntries(Object.entries(data)
        .filter(([, entry]) => entry.lastModified > 1795612706631)
        .map(([provider, entry]) => [provider, lookup(runtime, provider, entry.models)]));
    const primary = fixture.providers[0];
    const chat = Object.fromEntries(runtime.getModels(primary)
        .filter((model) => model.id.startsWith("fixture-") || model.id === fixture.baselineId)
        .map((model) => [model.id, project(model)]));
    steps.push({
        name: step.name, cancelled: report.aborted, changed: before !== after,
        errors: Object.fromEntries([...report.errors].map(([provider, error]) => [provider, {
            message: error.message, cause: error.cause?.message ?? null,
        }])),
        stored: projectedStore(data), visible, immediate, chat,
    });
}
assert.deepEqual(unexpectedRequests, []);
await writeFile(join(dir, "result.json"), JSON.stringify({ configured, steps }, null, 2));
