// Exercise the released Pi entry points and a Rust release consumer against the same HTTP peer.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { text } from "node:stream/consumers";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [snapshot, rust, manifest, output] = process.argv.slice(2);
const cases = JSON.parse(await readFile(manifest, "utf8"));
const parent = pathToFileURL(resolve(snapshot, "..", "package.json")).href;
const load = (path) => import(import.meta.resolve(`@earendil-works/pi-ai/${path}`, parent));
const { createModels, createProvider } = await load("models");
const api = "llama-cpp-classify";
const provider = "llama-cpp";
const { classify } = await load(`api/${api}`);
const { llamaCppClassifyApi } = await load(`api/${api}.lazy`);
const context = {
    state: { fixture: "cache" },
    questions: { approved: { type: "bool", instructions: "Inspect the fixture",
        criteria: { true: "Fixture found", false: "Fixture missing" } } },
};

function tokenization(content, version, mode) {
    if (content === "\n") return [10];
    if (content === "\nNo") return mode === "both-split" ? [10, 97, 96] : [10, 301 + version * 1000];
    if (content === "\nYes") return mode.includes("split") ? [10, 99, 98] : [10, 300 + version * 1000];
    if (content === "No" && mode === "both-split") return [97, 96];
    assert.equal(content, "Yes");
    return mode.includes("split") ? [99, 98] : [300 + version * 1000];
}

async function collect(origin, fixture, directory) {
    const observations = new Map(fixture.steps.map((step) =>
        [step.name, { step, requests: [], closed: [], pending: [], mark: false }]));
    const faults = [];
    const server = createServer(async (req, res) => {
        try {
            const name = req.headers["x-fixture-step"];
            const run = observations.get(name);
            assert.ok(run, `unexpected step ${name}`);
            const { mode, version, key } = run.step;
            const path = req.url;
            assert.equal(req.method, "POST");
            assert.equal(req.headers.authorization, key ? `Bearer ${key}` : undefined);
            assert.equal(req.headers["content-type"], "application/json");
            const body = JSON.parse(await text(req));
            const wire = { path, body, auth: req.headers.authorization ?? null };
            run.requests.push(wire);
            const endpoint = path.split("/").at(-1);
            assert.ok(["tokenize", "apply-template", "completion"].includes(endpoint), path);
            const holdTokens = mode === "hold-tokens" && endpoint === "tokenize";
            const holdCompletion = mode === "hold-completion" && endpoint === "completion";
            const bad = mode === "failed-token" && endpoint === "tokenize" && body.content === "\nYes";
            wire.status = holdTokens ? null : bad ? 400 : 200;
            if (holdTokens || holdCompletion) {
                run.pending.push(once(res, "close").then(() => {
                    assert.equal(res.writableFinished, false);
                    run.closed.push({ path, content: body.content ?? null });
                }));
                if (holdTokens) {
                    if (!run.mark) {
                        run.mark = true;
                        // Allow parallel cold requests to arrive before cancelling. None of
                        // the held tokenizations has sent response headers at this checkpoint.
                        await delay(150);
                        await writeFile(join(directory, `${name}.hold`), "");
                    }
                } else {
                    res.writeHead(200, { "content-type": "application/json", "content-length": 1000 });
                    res.write("{");
                }
                return;
            }
            let reply;
            if (bad) {
                await delay(150); // let the other label resolve before failing Yes
                reply = { error: "synthetic tokenization failure" };
            } else if (endpoint === "tokenize") {
                if (mode === "both-split" && body.content === "Yes") await delay(150);
                reply = { tokens: tokenization(body.content, version, mode).map((id) => ({ id })) };
            } else if (endpoint === "apply-template") {
                reply = { prompt: "fixture chat<think>" };
            } else {
                const entries = version % 2 === 0 ? [-0.1, -1.1] : [-1.1, -0.1];
                reply = { completion_probabilities: [{ top_logprobs: entries.map((logprob, i) =>
                    ({ id: 300 + version * 1000 + i, logprob })) }] };
            }
            res.writeHead(wire.status, { "content-type": "application/json" });
            res.end(JSON.stringify(reply));
        } catch (error) {
            faults.push(String(error));
            res.destroy();
        }
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    fixture.origin = `http://127.0.0.1:${server.address().port}`;
    try {
        const results = await origin(fixture, directory);
        const output = {};
        for (const [name, run] of observations) {
            let timer;
            try {
                await Promise.race([Promise.all(run.pending), new Promise((_, reject) => {
                    timer = setTimeout(() => reject(Error(`held request not released: ${name}`)), 4000);
                })]);
            } finally { clearTimeout(timer); }
            output[name] = { ...results[name], requests: run.requests, released: run.closed };
        }
        assert.deepEqual(faults, []);
        assert.deepEqual(Object.keys(results).sort(), Object.keys(output).sort());
        return output;
    } finally {
        server.closeAllConnections();
        await new Promise((done) => server.close(done));
    }
}

async function pi(fixture, directory) {
    let lazy = llamaCppClassifyApi();
    let catalog;
    let selected;
    const results = {};
    for (const step of fixture.steps) {
        const baseUrl = fixture.origin + step.base;
        const model = { type: "classifier", api, provider, id: step.model, name: step.model,
            baseUrl, contextWindow: 4096, input: ["text"], cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 } };
        if (step.reset || !catalog) {
            lazy = llamaCppClassifyApi();
            catalog = createModels({ authContext: { env: async () => undefined, fileExists: async () => false } });
            catalog.setProvider(createProvider({
                id: provider, baseUrl, models: [model], classifiers: { [api]: lazy },
                auth: { apiKey: { name: "fixture", resolve: async () =>
                    ({ auth: { apiKey: selected.key }, source: "fixture" }) } },
            }));
        }
        selected = step;
        const events = [];
        const fetches = [];
        const abort = new AbortController();
        if (step.mode === "pre-cancel") abort.abort();
        const options = {
            apiKey: step.key, timeoutMs: 5000, signal: abort.signal, maxRetries: 0,
            headers: { "x-fixture-step": step.name },
            fetch(input, init) {
                assert.equal(new URL(input).origin, fixture.origin);
                const pending = fetch(input, { ...init, redirect: "error" });
                fetches.push(pending);
                return pending;
            },
            onPayload(body) {
                events.push(["payload", body.n_probs]);
                return { ...body, fixture_hook: "applied" };
            },
            onResponse({ status }) {
                events.push(["response", status]);
                if (step.mode === "hold-completion") abort.abort();
            },
        };
        const cancelled = step.mode === "hold-tokens" && (async () => {
            const marker = join(directory, `${step.name}.hold`);
            const deadline = Date.now() + 8000;
            while (!(await readFile(marker).then(() => true, () => false))) {
                assert.ok(Date.now() < deadline, "tokenization hold checkpoint");
                await delay(5);
            }
            abort.abort();
        })();
        const result = await (step.entry === "native" ? classify(model, context, options)
            : step.entry === "typed" ? lazy.classify(model, context, options)
                : catalog.classify(model, context, options));
        await cancelled;
        events.push(["result", result.stopReason]);
        // Pi's parallel template may still be in flight when a cached split
        // label fails. Capture that request without moving the terminal event.
        await Promise.allSettled(fetches);
        results[step.name] = { events, probability: result.answers.approved?.probability ?? null,
            error: result.errorMessage ?? null, cause: null, api: result.api, provider: result.provider, id: result.model };
    }
    return results;
}

async function rustRun(fixture, directory) {
    const path = join(directory, "fixture.json");
    await writeFile(path, JSON.stringify(fixture));
    const child = spawn(rust, [path], { stdio: ["ignore", "pipe", "pipe"] });
    const [[code], stdout, stderr] = await Promise.all([once(child, "close"), text(child.stdout), text(child.stderr)]);
    assert.equal(code, 0, stderr);
    return JSON.parse(stdout);
}

const results = {};
for (const [name, steps] of Object.entries(cases)) {
    const rows = {};
    for (const [runtime, run] of [["pi", pi], ["rust", rustRun]]) {
        const directory = await mkdtemp(join(output || tmpdir(), `${name}-${runtime}-`));
        rows[runtime] = await collect(run, { steps }, directory);
    }
    results[name] = rows;
}
console.log(JSON.stringify(results, null, 2));
