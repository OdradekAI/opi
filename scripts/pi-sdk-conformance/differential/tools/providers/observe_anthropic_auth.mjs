import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input] = process.argv.slice(2);
const root = pathToFileURL(join(snapshot, "..", "node_modules", "@earendil-works", "pi-ai", "dist") + "/");
const { normalizeContext } = await import(new URL("utils/transcript.js", root));
const { stream } = await import(new URL("api/anthropic-messages.js", root));
const { anthropicProvider } = await import(new URL("providers/anthropic.js", root));
const { createModels } = await import(new URL("models.js", root));
const cases = JSON.parse(await readFile(new URL(
    "../../../../../crates/opi-ai/tests/data/pi-1.6.1-anthropic-auth-wire.json", import.meta.url,
)));
const selectorFields = ["user_profile_id", "workspace_id"];
const selectorHeaders = selectorFields.map(field => `anthropic-${field.replaceAll("_", "-")}`);

async function observe(spec, endpoint, identity) {
    const peer = new URL(endpoint);
    if (peer.hostname !== "127.0.0.1" || peer.protocol !== "http:" || peer.origin !== endpoint) {
        throw new Error("expected a local HTTP origin");
    }
    const env = {
        ANTHROPIC_FEDERATION_RULE_ID: "fixture-rule",
        ANTHROPIC_ORGANIZATION_ID: "fixture-org",
        ANTHROPIC_IDENTITY_TOKEN_FILE: identity,
        ...(spec.optionalIds && {
            ANTHROPIC_SERVICE_ACCOUNT_ID: "fixture-service",
            ANTHROPIC_WORKSPACE_ID: "fixture-workspace",
        }),
        ...(spec.auth !== "federation" && { ANTHROPIC_API_KEY: "fixture-api-key" }),
        ...(["subscription", "header"].includes(spec.auth) && { ANTHROPIC_OAUTH_TOKEN: "sk-ant-oat-fixture-subscription" }),
        ...(spec.auth === "header" && { ANTHROPIC_AUTH_TOKEN: "sk-ant-oat-fixture-header-owned" }),
    };
    const model = {
        api: "anthropic-messages", id: "claude-haiku-4-5", name: "Fixture Claude", provider: "anthropic",
        baseUrl: (spec.unsafeEndpoint ? `http://non-loopback.invalid:${peer.port}` : endpoint) + (spec.basePath ?? ""),
        headers: spec.modelHeaders,
        reasoning: false, input: ["text"], contextWindow: 200_000, maxTokens: 8192,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        compat: {
            sendSessionAffinityHeaders: !!spec.affinity,
            supportsEagerToolInputStreaming: spec.toolInput === "eager",
        },
    };
    const ctx = normalizeContext({
        systemPrompt: "provider system",
        messages: [{ role: "user", content: [{ type: "text", text: "say hello" }], timestamp: 1 }],
        tools: spec.toolInput ? [{ name: "read", description: "Read a value", parameters: {
            type: "object", properties: { value: { type: "string" } }, required: ["value"],
        } }] : [],
    });
    const models = createModels({ authContext: {
        async env(name) { return env[name]; },
        async fileExists() { return false; },
    } });
    const provider = anthropicProvider();
    let hooks;
    let resolution = 0;
    if (spec.betaSources) {
        const apiKey = provider.auth.apiKey;
        provider.auth.apiKey = {
            ...apiKey,
            async resolve(input) {
                const result = await apiKey.resolve(input);
                if (resolution >= spec.calls.length) throw new Error("repeated resolution in one call");
                hooks.push(["resolver"]);
                // The product's withConfiguredAuth overlays configured headers
                // on the resolver result before SDK model and call options.
                const headers = { ...result.auth.headers, ...spec.resolverHeaders?.[resolution++], ...spec.providerHeaders };
                return { ...result, auth: { ...result.auth, headers } };
            },
        };
    }
    models.setProvider(provider);
    function fetchFixture(input, init) {
        if (new URL(input instanceof Request ? input.url : input).origin !== endpoint) {
            throw new Error("fixture forbids sending to a non-peer origin");
        }
        return globalThis.fetch(input, { ...init, redirect: "error" });
    }
    const traces = [];
    for (let index = 0; index < spec.calls.length; index++) {
        if (index === 1 && spec.removeIdentity) await rm(identity);
        hooks = [];
        const transformed = spec.transforms?.[index];
        const options = {
            cacheRetention: spec.affinity ?? "none", sessionId: spec.affinity ? "fixture-session" : undefined,
            maxTokens: 128, temperature: 0.25, timeoutMs: 5_000, maxRetries: spec.retryGeneration ? 1 : 0,
            fetch: fetchFixture,
            headers: spec.headers,
            ...(transformed && { async transformHeaders(headers) {
                const observedOptions = spec.messagesPayload ? ["anthropic-beta", ...selectorHeaders] : ["anthropic-beta"];
                hooks.push(["headers", Object.fromEntries(Object.entries(headers)
                    .filter(([name]) => observedOptions.includes(name.toLowerCase())))]);
                return transformed === true ? headers : transformed;
            } }),
            async onPayload(body) {
                if (spec.messagesPayload) {
                    const incoming = Object.fromEntries(selectorFields.filter(field => Object.hasOwn(body, field))
                        .map(field => [field, body[field]]));
                    hooks.push(["payload", body.betas ?? null, incoming]);
                    Object.assign(body, spec.messagesPayload[index]);
                } else {
                    hooks.push(["payload", body.betas ?? null]);
                }
                if (spec.removeBetas) delete body.betas;
                if ("payloadBetas" in spec) body.betas = spec.payloadBetas;
                if (spec.wireOutput) {
                    Object.freeze(body.output_config);
                    Object.freeze(body);
                }
                return body;
            },
            async onResponse({ status, headers }) {
                hooks.push(["response", status, headers["x-wire-fixture"] ?? null]);
            },
            async onProviderStreamEvent(event) { hooks.push(["raw", event.type]); },
        };
        const call = spec.direct ? stream(model, ctx, { ...options, apiKey: env.ANTHROPIC_OAUTH_TOKEN })
            : models.stream(model, ctx, options);
        const events = [];
        for await (const event of call) {
            events.push(event.type === "text_delta" ? [event.type, event.contentIndex, event.delta] : [event.type]);
        }
        const result = await call.result();
        const error = result.errorMessage ?? "";
        traces.push({ hooks, events, result: {
            stop: result.stopReason,
            text: result.content.filter(part => part.type === "text").map(part => part.text).join(""),
            id: result.responseId ?? null, has_error: !!error,
            beta_in_error: error.includes("private-fixture-beta"),
            selector_in_error: error.includes("private-fixture-selector"),
            ...(spec.wireOutput && {
                format_conflict: error.includes("Both output_format and output_config.format were provided."),
                format_in_error: error.includes("private-fixture-format"),
            }),
            secret_in_error: ["fixture-identity-jwt", "fixture-federated-access", "sk-ant-oat-fixture", "fixture-api-key", "fixture-other-key"]
                .some(secret => error.includes(secret)),
            grant_id: error.includes("fixture-grant-id"),
            grant_status: spec.grantStatus && error.includes(`status ${spec.grantStatus}`) ? spec.grantStatus : null,
            blocked_endpoint: /https|loopback/i.test(error),
        } });
    }
    return traces;
}

const traces = {};
for (const [name, endpoint] of JSON.parse(input)) {
    const spec = cases[name];
    const directory = await mkdtemp(join(tmpdir(), "opi-anthropic-wire-"));
    try {
        const identity = join(directory, "fixture-identity.jwt");
        if (spec.identity !== "missing") {
            await writeFile(identity, spec.identity === "large" ? "x".repeat(16 * 1024 + 1)
                : spec.identity === "empty" ? "\n " : " \tfixture-identity-jwt\n");
        }
        traces[name] = await observe(spec, endpoint, identity);
    } finally {
        await rm(directory, { recursive: true, force: true });
    }
}
process.stdout.write(JSON.stringify(traces));
