import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getCACertificates, setDefaultCACertificates } from "node:tls";
import { pathToFileURL } from "node:url";

const [snapshot, group, input, caFile] = process.argv.slice(2);
const root = pathToFileURL(join(snapshot, "..", "node_modules", "@earendil-works", "pi-ai", "dist") + "/");
const { normalizeContext } = await import(new URL("utils/transcript.js", root));
const { anthropicProvider } = await import(new URL("providers/anthropic.js", root));
const { createModels } = await import(new URL("models.js", root));
const cases = JSON.parse(await readFile(new URL(
    "../../../../../crates/opi-ai/tests/data/pi-1.6.1-anthropic-federation-transport.json", import.meta.url,
)))[group];
const defaultRoots = getCACertificates("default");
const trustedRoots = [...defaultRoots, await readFile(caFile, "utf8")];
const assertion = "fixture-identity-jwt";

async function observe(spec, endpoint, identity) {
    const peer = new URL(endpoint);
    if (peer.hostname !== "127.0.0.1" || !["http:", "https:"].includes(peer.protocol) || peer.origin !== endpoint) {
        throw new Error("expected a loopback test origin");
    }
    const env = {
        ANTHROPIC_FEDERATION_RULE_ID: "fixture-rule",
        ANTHROPIC_ORGANIZATION_ID: "fixture-org",
        ANTHROPIC_IDENTITY_TOKEN_FILE: identity,
        ANTHROPIC_SERVICE_ACCOUNT_ID: "fixture-service",
        ANTHROPIC_WORKSPACE_ID: "fixture-workspace",
    };
    const model = {
        api: "anthropic-messages", id: "claude-haiku-4-5", name: "Fixture Claude", provider: "anthropic",
        baseUrl: spec.userinfo ? endpoint.replace("://", "://fixture-url-userinfo@") : endpoint,
        headers: spec.retry !== undefined ? undefined : {"x-fixture-model": "model"},
        reasoning: false, input: ["text"], contextWindow: 200_000, maxTokens: 8192,
        cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0},
    };
    const context = normalizeContext({
        systemPrompt: "provider system",
        messages: [{role: "user", content: [{type: "text", text: "say hello"}], timestamp: 1}],
    });
    const models = createModels({authContext: {
        async env(name) { return env[name]; },
        async fileExists() { return false; },
    }});
    models.setProvider(anthropicProvider());
    const calls = [];
    for (let i = 0; i < (spec.calls ?? 1); i++) {
        const hooks = [];
        // Use the SDK's default global Fetch, redirect policy and ALPN.
        const call = models.stream(model, context, {
            cacheRetention: "none", maxTokens: 128, temperature: 0.25,
            timeoutMs: 5_000, maxRetries: spec.retry ?? 0,
            headers: {"x-fixture-call": "call"},
            async onPayload() { hooks.push("payload"); },
            async onResponse({status}) { hooks.push(status); },
        });
        const events = [];
        for await (const event of call) {
            events.push(event.type === "text_delta" ? [event.type, event.contentIndex, event.delta] : [event.type]);
        }
        const result = await call.result();
        const error = result.errorMessage ?? "";
        const status = /status (\d{3})/.exec(error);
        calls.push({
            hooks, events, stop: result.stopReason, id: result.responseId ?? null,
            text: result.content.filter(part => part.type === "text").map(part => part.text).join(""),
            failure: !error ? null : status ? Number(status[1]) :
                error.includes("Failed to reach token endpoint") ? "reach" : "other",
            grant_id: error.includes("fixture-grant-id"),
            private_error: [assertion, "fixture-federated-access", "fixture-url-userinfo"].some(value => error.includes(value)),
        });
    }
    return calls;
}

const traces = {};
for (const [name, endpoint] of JSON.parse(input)) {
    const spec = cases[name];
    const directory = await mkdtemp(join(tmpdir(), "opi-federation-transport-"));
    try {
        const identity = join(directory, "identity.jwt");
        await writeFile(identity, ` \t${assertion}\n`, {mode: 0o600});
        setDefaultCACertificates(spec.trust ? trustedRoots : defaultRoots);
        traces[name] = await observe(spec, endpoint, identity);
    } finally {
        await rm(directory, {recursive: true, force: true});
    }
}
process.stdout.write(JSON.stringify(traces));
