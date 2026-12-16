import { readFile, writeFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, source, origin, temporary, api, sample = "headers"] = process.argv.slice(2);
const peer = new URL(origin);
if (peer.origin !== origin || peer.protocol !== "http:" || peer.hostname !== "127.0.0.1") {
    throw new Error("expected a loopback HTTP origin");
}
const install = join(snapshot, "..");
const releaseParent = pathToFileURL(join(install, "package.json")).href;
const releasePackages = /^(?:@earendil-works\/pi-(?:ai|agent-core|schema|telemetry))(?:\/|$)/;
const manifest = JSON.parse(await readFile(join(install, "node_modules/@earendil-works/pi-ai/package.json")));
if (process.version !== "v24.13.0" || manifest.version !== "1.6.1") {
    throw new Error("configured auth observations require the pinned Pi 1.6.1 install and Node 24.13.0");
}
registerHooks({
    resolve(specifier, context, nextResolve) {
        if (releasePackages.test(specifier)) {
            return nextResolve(specifier, { ...context, parentURL: releaseParent });
        }
        return nextResolve(specifier, context);
    },
});
const { InMemoryCredentialStore } = await import("@earendil-works/pi-ai");
const { ModelRuntime } = await import(pathToFileURL(join(source, "packages/coding-agent/src/core/model-runtime.ts")));
const fixture = JSON.parse(await readFile(new URL(
    "../../../../../crates/opi-coding-agent/tests/custom_provider_map/pi-1.6.1-configured-auth.json", import.meta.url,
)));
const provider = "configured-auth";
const keyEnv = "OPI_CONFIGURED_KEY";
const modelsPath = join(temporary, "models.json");
await writeFile(modelsPath, JSON.stringify({
    providers: {
        [provider]: {
            api,
            baseUrl: api === "anthropic-messages" ? origin : origin + "/v1",
            apiKey: `$${keyEnv}`,
            headers: fixture.providerHeaders,
            models: [{
                id: "fixture", name: "fixture", contextWindow: 8192, maxTokens: 256, headers: fixture.modelHeaders,
                reasoning: false, input: ["text"], cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            }],
        },
    },
}));
class CountingCredentials extends InMemoryCredentialStore {
    reads = 0;

    async read(id, options) {
        if (id === provider) this.reads += 1;
        return super.read(id, options);
    }

    takeReads() {
        const reads = this.reads;
        this.reads = 0;
        return reads;
    }
}

const credentials = new CountingCredentials();
const runtime = await ModelRuntime.create({ credentials, modelsPath, refreshOnCreate: false });
const model = runtime.getModel(provider, "fixture");
if (!model) throw new Error(runtime.getError() || "missing fixture model");
const names = new Set(fixture.cases.flatMap(row => Object.keys(row.ambient)));
const calls = [];
async function auth(target, env, missing) {
    try {
        const result = await runtime.getAuth(target, { env });
        if (!result || missing) throw new Error("expected configured auth result");
        return {
            key: result.auth.apiKey,
            stored: result.source === "stored credential",
            headers: result.auth.headers ?? {},
            env: result.env ?? {},
        };
    } catch (error) {
        if (!missing || !String(error.cause ?? error).includes(missing)) throw error;
        return { missing };
    }
}

for (const row of sample === "headers" ? fixture.cases : []) {
    for (const name of names) delete process.env[name];
    Object.assign(process.env, row.ambient, { [keyEnv]: "fixture-ambient-key" });
    if (row.stored) {
        await credentials.modify(provider, async () => ({
            type: "api_key", key: "fixture-stored-key", env: row.stored,
        }));
    } else {
        await credentials.delete(provider);
    }
    const missing = row.expected.missing;
    const providerAuth = await auth(provider, row.env, row.expected.provider ? undefined : missing);
    const modelAuth = await auth(model, row.env, missing);
    const callbacks = [];
    const result = await runtime.completeSimple(model, { messages: [] }, {
        cacheRetention: "none",
        maxRetries: row.id === "scoped-retry" ? 1 : 0,
        sessionId: "configured-auth-session",
        env: row.env,
        headers: { "x-configured-case": row.id, ...row.headers },
        onPayload() {
            callbacks.push("payload");
        },
        transformHeaders: row.transform ? async (headers) => {
            await Promise.resolve();
            const visible = Object.fromEntries(Object.entries(headers).filter(([name]) => name.toLowerCase().startsWith("x-configured-")));
            callbacks.push({ transform: visible });
            const output = { ...headers, "x-configured-transformed": "yes" };
            for (const name of Object.keys(output)) {
                if (name.toLowerCase() === "x-configured-drop") delete output[name];
            }
            return output;
        } : undefined,
    });
    if (missing && !result.errorMessage?.includes(missing)) {
        // The provider error may wrap the missing-variable cause. The auth
        // observations above check that cause and the peer checks zero sends.
        if (result.stopReason !== "error") throw new Error("expected a missing-value failure");
    }
    calls.push({ id: row.id, success: result.stopReason === "stop", providerAuth, modelAuth, callbacks });
}
if (sample === "keys") {
    const variables = new Set(fixture.keyCases.flatMap(row => Object.keys(row.ambient ?? {})));
    const storedEnv = { OPI_CONFIGURED_PROVIDER: "stored", OPI_CONFIGURED_MODEL: "stored" };
    const missingNames = Object.keys(storedEnv);
    const keyResult = async (target, options) => {
        try {
            const result = await runtime.getAuth(target, options);
            if (!result) return { state: "unconfigured" };
            return { state: "ok", key: result.auth.apiKey, headers: result.auth.headers ?? {}, env: result.env ?? {} };
        } catch (error) {
            if (error.name === "AbortError") return { state: "cancelled" };
            const missing = missingNames.find(name => String(error.cause ?? error).includes(name));
            if (!missing) throw error;
            return { state: "error", missing };
        }
    };
    let hasStored = false;
    for (const row of fixture.keyCases) {
        for (const name of variables) delete process.env[name];
        Object.assign(process.env, row.ambient);
        const shouldStore = row.stored === true;
        if (shouldStore !== hasStored) {
            if (shouldStore) {
                await credentials.modify(provider, async () => ({
                    type: "api_key", key: "fixture-stored-key", env: storedEnv,
                }));
            } else {
                await credentials.delete(provider);
            }
            hasStored = shouldStore;
        }
        credentials.takeReads();
        const signal = row.cancelled ? AbortSignal.abort() : undefined;
        const options = { apiKey: row.apiKey, env: row.env, signal };
        const providerAuth = await keyResult(provider, options);
        const providerReads = credentials.takeReads();
        const modelAuth = await keyResult(model, options);
        const modelReads = credentials.takeReads();
        const callbacks = [];
        const result = await runtime.completeSimple(model, { messages: [] }, {
            ...options,
            cacheRetention: "none",
            sessionId: "configured-key-session",
            maxRetries: row.retry ? 1 : 0,
            headers: { "x-configured-case": row.id, ...row.headers },
            onPayload() { callbacks.push("payload"); },
            transformHeaders: row.transform ? async (headers) => {
                await Promise.resolve();
                const visible = Object.fromEntries(Object.entries(headers)
                    .map(([key, value]) => [key.toLowerCase(), value])
                    .filter(([key]) => key.startsWith("x-configured-")));
                callbacks.push({ transform: visible });
                return Object.fromEntries(Object.entries({ ...headers, "x-configured-transformed": "yes" })
                    .filter(([name]) => name.toLowerCase() !== "x-configured-drop"));
            } : undefined,
        });
        const stop = { stop: "ok", error: "error", aborted: "cancelled" }[result.stopReason];
        if (!stop) throw new Error(`unexpected stop: ${result.stopReason}`);
        calls.push({
            id: row.id, provider: providerAuth, model: modelAuth, stop,
            reads: [providerReads, modelReads, credentials.takeReads()], callbacks,
        });
    }
}
console.log(JSON.stringify({ calls }));
