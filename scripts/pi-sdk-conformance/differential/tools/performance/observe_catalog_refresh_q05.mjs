import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";

const dist = pathToFileURL(resolve(process.argv[2]) + "/");
const { InMemoryModelsStore } = await import(new URL("index.js", dist));
const { createModels, createProvider } = await import(new URL("models.js", dist));
const fixture = JSON.parse(await readFile(process.argv[3], "utf8"));
const providerIds = Object.keys(fixture.fresh);

function deferred() {
    let release;
    const wait = new Promise((resolve) => { release = resolve; });
    return { wait, release };
}

async function heldUntilReleased(gate, signal) {
    const abort = deferred();
    signal.addEventListener("abort", abort.release, { once: true });
    try {
        await Promise.race([gate.wait, abort.wait]);
        signal.throwIfAborted();
    } finally {
        signal.removeEventListener("abort", abort.release);
    }
}

function newRound(scenario, seeded = false) {
    const store = new InMemoryModelsStore();
    const writes = [];
    const attempts = [];
    const gate = deferred();
    const cleaned = deferred();
    const models = createModels({
        modelsStore: seeded ? {
            read: (...args) => store.read(...args),
            delete: (...args) => store.delete(...args),
            async write(provider, entry, options) {
                await store.write(provider, entry, options);
                writes.push(provider);
            },
        } : store,
    });
    for (const id of providerIds) {
        let calls = 0;
        const old = seeded ? structuredClone(fixture.old[id]) : undefined;
        const fresh = structuredClone(fixture.fresh[id]);
        models.setProvider(createProvider({
            id,
            models: [],
            auth: { apiKey: {
                name: "q05 fixture",
                resolve: async () => ({ auth: { apiKey: "synthetic-catalog-refresh" } }),
            } },
            api: {
                stream() { throw new Error("catalog refresh must not stream"); },
                streamSimple() { throw new Error("catalog refresh must not stream"); },
            },
            async fetchModels(context) {
                assert.equal(context.allowNetwork, true);
                assert.equal(context.force, true);
                if (seeded) attempts.push(id);
                if (seeded && calls++ === 0) return old;
                if (id === fixture.exceptional_provider) {
                    if (scenario === "failed") throw new Error("synthetic catalog failure");
                    if (scenario.startsWith("held-")) {
                        try {
                            await heldUntilReleased(gate, context.signal);
                        } finally {
                            cleaned.release();
                        }
                    }
                }
                return fresh;
            },
        }));
    }
    return { models, store, writes, attempts, gate, cleaned };
}

async function view(round) {
    const store = {};
    const visible = {};
    for (const id of providerIds) {
        store[id] = await round.store.read(id);
        visible[id] = round.models.getModels(id);
    }
    return { store, visible };
}

async function observe(scenario) {
    const round = newRound(scenario, true);
    const seeded = await round.models.refresh({ force: true });
    assert.equal(seeded.errors.size, 0);
    const seed = await view(round);
    const seed_writes = round.writes.splice(0);
    round.attempts.length = 0;
    const abort = new AbortController();
    const lower = Date.now();
    let finished = false;
    const pending = round.models.refresh({ force: true, signal: abort.signal })
        .finally(() => { finished = true; });
    let prefix = null;
    if (scenario.startsWith("held-")) {
        while (round.writes.length < providerIds.length - 1 && !finished) {
            await new Promise((resolve) => setImmediate(resolve));
        }
        assert.equal(finished, false);
        prefix = { ...(await view(round)), writes: [...round.writes], attempts: [...round.attempts] };
        if (scenario === "held-cancel") abort.abort();
        else round.gate.release();
        await round.cleaned.wait;
    }
    const result = await pending;
    round.gate.release();
    const upper = Date.now();
    return {
        seed, seed_writes, prefix,
        ...await view(round),
        attempts: round.attempts,
        writes: round.writes,
        aborted: result.aborted,
        errors: Object.fromEntries([...result.errors].map(([id, err]) => [id, err.message])),
        elapsed_wall_ms: [lower, upper],
    };
}

function verifyScoreView(answer, lower, upper) {
    for (const id of providerIds) {
        assert.deepEqual(answer.visible[id], fixture.fresh[id]);
        const entry = answer.store[id];
        assert.deepEqual(entry.models, fixture.fresh[id]);
        assert.deepEqual(Object.keys(entry).sort(), ["checkedAt", "models"]);
        assert.ok(Number.isSafeInteger(entry.checkedAt) && lower <= entry.checkedAt && entry.checkedAt <= upper);
    }
}

function reply(value) {
    process.stdout.write(JSON.stringify(value) + "\n");
}

let batch = [];
let reports;
let measuredWindow;
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
    const command = JSON.parse(line);
    switch (command.op) {
        case "hello":
            reply({ runtime: "pi", node: process.version });
            break;
        case "trace":
            reply(await observe(command.scenario));
            break;
        case "prepare":
            assert.deepEqual(batch, []);
            batch = Array.from({ length: command.count }, () => newRound("success"));
            reply({ prepared: batch.length });
            break;
        case "run": {
            reports = [];
            const lower = Date.now();
            const start = process.hrtime.bigint();
            for (const round of batch) {
                reports.push(await round.models.refresh({ force: true }));
            }
            const wall_ns = Number(process.hrtime.bigint() - start);
            measuredWindow = [lower, Date.now()];
            reply({ wall_ns });
            break;
        }
        case "verify": {
            for (const [index, round] of batch.entries()) {
                assert.equal(reports[index].aborted, false);
                assert.equal(reports[index].errors.size, 0);
                verifyScoreView(await view(round), ...measuredWindow);
            }
            reply({ verified: batch.length });
            batch = [];
            reports = undefined;
            break;
        }
        case "finish":
            reply({ finished: true });
            process.exit(0);
            break;
        default:
            throw new Error(`unknown catalog command ${command.op}`);
    }
}
