import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import { createServer } from "node:https";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, executable, certFile, keyFile] = process.argv.slice(2);
assert.equal(basename(snapshot), "pi-1.6.1");
const ai = join(dirname(snapshot), "node_modules/@earendil-works/pi-ai");
const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const load = (entry) => import(pathToFileURL(join(ai, entry)).href);
const { InMemoryCredentialStore } = await load(manifest.exports["."].import);
const { builtinModels } = await load(manifest.exports["./providers/*"].import.replace("*", "all"));
const { registerLazyOAuthFlows } = await load(manifest.exports["./lazy-oauth"].import);
registerLazyOAuthFlows();

const PROVIDER = "github-copilot";
const CHAT = "gpt-6-luna";
const FRESH_CHAT = "claude-haiku-4.5";
const LUNA = "gpt-6-luna-decisions";
const MICROSOFT = "microsoft-decision-1";
const TOKEN = "synthetic-github-grant";
const SERVICE_EXPIRY = 2_000_000_000;
const context = {
    state: { fixture: "copilot-account" },
    questions: { approved: {
        type: "bool", instructions: "Inspect the fixture",
        criteria: { true: "Contains a fixture", false: "Missing" },
    } },
};

function row(id, type, picker, state, tools = true) {
    return {
        id, model_picker_enabled: picker, policy: { state },
        capabilities: { type, supports: { tool_calls: tools } },
    };
}

const observe = { op: "observe" };
const reopen = { op: "reopen" };
const login = { op: "login" };
const classify = (id) => ({ op: "classify", id });
const chat = row(CHAT, "chat", true, "enabled");
const freshChat = row(FRESH_CHAT, "chat", true, "enabled");
const ms = row(MICROSOFT, "decisions", false, "enabled");
const luna = row(LUNA, "decisions", false, "enabled");
const disabled = row(MICROSOFT, "decisions", false, "disabled");
const noEntitlements = { data: [chat, disabled, row(LUNA, "chat", false, "enabled")] };
const mixed = { data: [
    row(CHAT, "chat", true, "unconfigured"), chat, luna,
    row("fixture-private", "decisions", false, "unconfigured"), null, { id: 123 },
    disabled, row(MICROSOFT, "decisions", false, "enabled", false), luna,
    row("fixture-picker-decision", "decisions", true, "enabled"),
] };
const legacy = { expires: 1_700_000_000, availableModelIds: [CHAT] };
const tests = [
    { name: "offline", steps: [observe, reopen, observe] },
    { name: "api-key", key: "synthetic-api-key", steps: [observe, reopen, observe] },
    { name: "stored-empty", seed: { availableModelIds: [CHAT], availableClassifierModelIds: [] },
        steps: [observe, reopen, observe] },
    { name: "independent-lists", seed: { availableModelIds: [], availableClassifierModelIds: [MICROSOFT, "fixture-private"] },
        steps: [observe, classify(MICROSOFT), reopen, observe] },
    { name: "login-discovery", domain: "https://example.ghe.com/home", login: true,
        catalogs: [429, mixed], steps: [observe, login, observe, reopen, observe, classify(LUNA), classify(MICROSOFT)] },
    { name: "login-empty", login: true, catalogs: [noEntitlements],
        steps: [login, observe, reopen, observe] },
    { name: "legacy-expired-refresh", seed: legacy, catalogs: [{ data: [freshChat, ms] }],
        steps: [observe, reopen, observe, classify(MICROSOFT), observe, reopen, observe, classify(MICROSOFT)] },
    { name: "refresh-empty", seed: { ...legacy, availableClassifierModelIds: [LUNA, MICROSOFT] },
        catalogs: [noEntitlements], deny: true, steps: [observe, classify(LUNA), reopen, observe] },
    ...[[429, "refresh-rate-limited"], [{ models: [] }, "refresh-malformed"]].map(([failure, name]) => ({
        name, seed: { ...legacy, availableClassifierModelIds: [MICROSOFT] },
        catalogs: [failure, { data: [row(FRESH_CHAT, "chat", true, "unconfigured"), luna] }],
        steps: [observe, classify(LUNA), observe, reopen, observe, classify(LUNA), reopen, observe],
    })),
];

const tls = { cert: await readFile(certFile), key: await readFile(keyFile) };
const listeners = [];
let active;
let authOrigin, oldOrigin, nextOrigin;
const token = (origin) => "tid=synthetic;proxy-ep=" + new URL(origin).host + ";";
const deviceUrl = () => authOrigin + "/approve";
const flowPaths = new Map([
    ["/login/device/code", "POST"], ["/login/oauth/access_token", "POST"],
    ["/copilot_internal/v2/token", "GET"],
]);
const accountPaths = new Map([
    ["/models", "GET"], ["/models/gpt-6-luna/policy", "POST"],
    ["/v1/decisions", "POST"], ["/v1/systemone", "POST"],
]);

async function listener(role) {
    const server = createServer(tls, async (request, response) => {
        try {
            const state = active;
            const parts = [];
            for await (const chunk of request) parts.push(chunk);
            assert.equal(state, active);
            const body = Buffer.concat(parts).toString("utf8");
            const path = request.url;
            const route = role === "auth" ? flowPaths : accountPaths;
            assert.equal(request.method, route.get(path), role + " " + path);
            let payload;
            let status = 200;
            switch (path) {
                case "/login/device/code":
                    assert(state.fixture.login);
                    payload = { device_code: "synthetic-device", user_code: "OPI-0616",
                        verification_uri: deviceUrl(), interval: 1, expires_in: 12 };
                    break;
                case "/login/oauth/access_token":
                    assert(state.fixture.login);
                    payload = { access_token: TOKEN };
                    break;
                case "/copilot_internal/v2/token":
                    payload = { token: token(state.fixture.login ? oldOrigin : nextOrigin), expires_at: SERVICE_EXPIRY };
                    break;
                case "/models": {
                    assert.equal(role, state.fixture.login ? "account-a" : "account-b");
                    const catalog = state.catalogs.shift();
                    assert(catalog);
                    if (catalog === 429) {
                        status = 429;
                        response.setHeader("retry-after", "0");
                        payload = { error: "synthetic rate limit" };
                    } else {
                        payload = catalog;
                    }
                    break;
                }
                case "/models/gpt-6-luna/policy":
                    assert.equal(role, "account-a");
                    payload = { state: "enabled" };
                    break;
                case "/v1/decisions":
                    if (state.fixture.deny) {
                        status = 403;
                        payload = { error: "synthetic denial" };
                    } else {
                        payload = { id: "decisions-id", answers: [{ type: "predicate", name: "approved", probability: .8 }] };
                    }
                    break;
                case "/v1/systemone":
                    payload = { id: "systemone-id", answers: { approved: { type: "noul", noul: .8 } } };
                    break;
            }
            state.wire.push({ role, method: request.method, path, headers: request.headers, body, status });
            response.writeHead(status, { "content-type": "application/json" });
            response.end(JSON.stringify(payload));
        } catch (error) {
            active.serverErrors.push(String(error));
            response.writeHead(500).end("fixture error");
        }
    });
    listeners.push(server);
    await new Promise((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", resolve);
    });
    return "https://127.0.0.1:" + server.address().port;
}

const fetchOutsideSdk = globalThis.fetch;
globalThis.fetch = (input, options = {}) => {
    const url = new URL(input);
    const method = options.method ?? "GET";
    const hostname = active.fixture.domain ? new URL(active.fixture.domain).hostname : "github.com";
    if (url.origin === oldOrigin || url.origin === nextOrigin) {
        assert.equal(method, accountPaths.get(url.pathname));
        return fetchOutsideSdk(url, { ...options, redirect: "error" });
    }
    const exchanges = "https://api." + hostname;
    assert(url.origin === (url.pathname === "/copilot_internal/v2/token" ? exchanges : "https://" + hostname));
    assert.equal(method, flowPaths.get(url.pathname));
    active.upstreamUrls.push(url.href);
    return fetchOutsideSdk(authOrigin + url.pathname, { ...options, redirect: "error" });
};

const identity = (model) => (model.type ?? "chat") + ":" + model.id;
async function observePi(models, store) {
    const stored = await store.read(PROVIDER);
    return {
        op: "observe", source: (await models.checkAuth(PROVIDER))?.type ?? null,
        chat: (await models.getAvailable(PROVIDER)).map((model) => model.id),
        classifiers: (await models.getAvailableOfType("classifier", PROVIDER)).map(identity),
        combined: (await models.getAllAvailable(PROVIDER)).map(identity),
        direct: [LUNA, MICROSOFT].map((id) => !!models.getModelOfType("classifier", PROVIDER, id)),
        stored: stored?.type === "oauth" ? {
            access: stored.access, refresh: stored.refresh, expires: stored.expires / 1000,
            enterprise: stored.enterpriseUrl ?? null,
            chat: stored.availableModelIds ?? null, classifiers: stored.availableClassifierModelIds ?? null,
        } : null,
    };
}

async function observeWithPi(fixture, seed) {
    const store = new InMemoryCredentialStore();
    const build = () => builtinModels({
        credentials: store, authContext: { async env() {}, async fileExists() { return false; } },
    });
    const seeded = seed ? { type: "oauth", ...seed, expires: seed.expires * 1000 }
        : fixture.key ? { type: "api_key", key: fixture.key } : null;
    if (seeded) await store.modify(PROVIDER, async () => seeded);
    let models = build();
    const steps = [];
    for (const step of fixture.steps) {
        switch (step.op) {
            case "observe":
                steps.push(await observePi(models, store));
                break;
            case "login": {
                const device = [];
                const progress = [];
                const prompts = [];
                await models.login(PROVIDER, "oauth", {
                    async prompt(prompt) { prompts.push(prompt); return fixture.domain ?? ""; },
                    notify(event) {
                        if (event.type === "device_code") device.push([event.userCode, event.verificationUri]);
                        if (event.type === "progress") progress.push(event.message);
                    },
                });
                assert.deepEqual(prompts, [{
                    type: "text", message: "GitHub Enterprise URL/domain (blank for github.com)", placeholder: "company.ghe.com",
                }]);
                steps.push({ op: "login", device, progress, ack: (await store.read(PROVIDER))?.type === "oauth" });
                break;
            }
            case "reopen":
                models = build();
                steps.push(step);
                break;
            case "classify": {
                const heads = [];
                const record = models.getModelOfType("classifier", PROVIDER, step.id);
                assert(record);
                const result = await models.classify(record, context, {
                    maxRetries: 0,
                    onResponse({ status }) { heads.push(status); },
                });
                steps.push({
                    ...step, api: result.api, responseId: result.responseId ?? null, terminal: result.stopReason,
                    heads, probability: result.answers.approved?.probability ?? null,
                    error: result.errorMessage ?? null, typedError: false,
                });
                break;
            }
        }
    }
    return steps;
}

async function observeWithRust(fixture, seed) {
    const args = ["--exact", "paired_catalog::paired_copilot_catalog", "--ignored", "--nocapture"];
    return new Promise((resolve, reject) => {
        const child = spawn(executable, args, {
            env: { ...process.env, OPI_TEST_COPILOT_CATALOG: JSON.stringify({
                peer: authOrigin, domain: fixture.domain ?? "", oauth: seed,
                key: fixture.key ?? null, steps: fixture.steps,
            }) },
            timeout: 30000,
        });
        let stdout = "";
        let stderr = "";
        child.stdout.setEncoding("utf8").on("data", (part) => { stdout += part; });
        child.stderr.setEncoding("utf8").on("data", (part) => { stderr += part; });
        child.once("error", reject);
        child.once("close", (code) => {
            const prefix = "COPILOT_CATALOG ";
            const emitted = stdout.split(/\r?\n/u).filter((line) => line.startsWith(prefix));
            if (code !== 0 || emitted.length !== 1) reject(new Error(`Rust probe ${fixture.name} exited ${code}\n${stdout}\n${stderr}`));
            else resolve({ stdout, stderr, steps: JSON.parse(emitted[0].slice(prefix.length)) });
        });
    });
}

async function runFixture(fixture, seed, run) {
    active = { fixture, wire: [], upstreamUrls: [], serverErrors: [], catalogs: [...(fixture.catalogs ?? [])] };
    const trace = await run(fixture, seed);
    return { ...trace, wire: active.wire, upstreamUrls: active.upstreamUrls,
        serverErrors: active.serverErrors, catalogsPending: active.catalogs.length };
}

const watchdog = setTimeout(() => { throw new Error("Copilot differential exceeded its runtime budget"); }, 80000);
try {
    authOrigin = await listener("auth");
    oldOrigin = await listener("account-a");
    nextOrigin = await listener("account-b");
    const cases = [];
    for (const fixture of tests) {
        const seed = fixture.seed ? { access: token(oldOrigin), refresh: TOKEN, expires: 1_900_000_000, ...fixture.seed } : null;
        const pi = await runFixture(fixture, seed, async (...input) => ({ steps: await observeWithPi(...input) }));
        const rust = await runFixture(fixture, seed, observeWithRust);
        cases.push({ name: fixture.name, pi, rust });
    }
    console.log(JSON.stringify({ origins: [authOrigin, oldOrigin, nextOrigin], cases }));
} finally {
    clearTimeout(watchdog);
    globalThis.fetch = fetchOutsideSdk;
    for (const server of listeners) {
        server.close();
        server.closeAllConnections();
    }
}
