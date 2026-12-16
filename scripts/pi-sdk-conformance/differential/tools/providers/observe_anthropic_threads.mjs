import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input] = process.argv.slice(2);
const root = pathToFileURL(join(snapshot, "..", "node_modules", "@earendil-works", "pi-ai", "dist") + "/");
const { stream } = await import(new URL("api/anthropic-messages.js", root));
const { cleanupSessionResources } = await import(new URL("session-resources.js", root));
const { normalizeContext } = await import(new URL("utils/transcript.js", root));
const { createModels } = await import(new URL("models.js", root));
const { anthropicProvider } = await import(new URL("providers/anthropic.js", root));
const cases = JSON.parse(await readFile(new URL(
    "../../../../../crates/opi-ai/tests/data/pi-1.6.1-anthropic-threads.json", import.meta.url,
)));

function user(text) {
    return { role: "user", content: [{ type: "text", text }], timestamp: 1 };
}

function tool(name) {
    return { name, description: "Read a value",
        parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] } };
}

async function observe(name, spec, endpoint) {
    const peer = new URL(endpoint);
    if (peer.protocol !== "http:" || peer.hostname !== "127.0.0.1" || peer.origin !== endpoint) {
        throw new Error("expected a loopback HTTP origin");
    }
    const origin = spec.host ? `http://${spec.host}:${peer.port}` : endpoint;
    const model = {
        id: "claude-haiku-4-5", name: "Fixture Claude", api: "anthropic-messages", provider: "anthropic",
        baseUrl: origin, reasoning: !!spec.managedEffort, input: ["text"], contextWindow: 200_000, maxTokens: 8192,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        compat: {
            supportsMessageThreads: spec.supports === null ? undefined : spec.supports ?? true,
            supportsStrictTools: spec.calls.some(step => step.strict),
            supportsMidConvoEffort: !!spec.managedEffort, forceAdaptiveThinking: !!spec.managedEffort,
            supportsMidConvoSystemMessages: !!spec.nativeTools, supportsMidConvoToolChanges: !!spec.nativeTools,
        },
    };
    const apiKey = spec.oauth ? "sk-ant-oat-fixture-thread" : "fixture-thread-api-key";
    const models = createModels({ authContext: {
        async env(key) { return key === "ANTHROPIC_API_KEY" ? apiKey : undefined; },
        async fileExists() { return false; },
    } });
    models.setProvider(anthropicProvider());

    function fetchFixture(input, init) {
        const url = new URL(input instanceof Request ? input.url : input);
        if (url.origin !== origin) throw new Error("fixture forbids sending to a non-peer origin");
        return globalThis.fetch(new URL(url.pathname + url.search, peer), { ...init, redirect: "error" });
    }

    const histories = new Map();
    const output = [];
    for (const [index, step] of spec.calls.entries()) {
        const id = `threads-${name}`;
        const sessionId = step.session === null ? undefined
            : step.session === "" ? "" : step.session ? `${id}-${step.session}` : id;
        if (step.cleanup === "session") cleanupSessionResources(sessionId);
        if (step.cleanup === "all") cleanupSessionResources();
        // The Rust guard rejects an empty cleanup selector. Exercise it in Cargo;
        // an upstream empty selector would clear all sessions.
        const history = histories.get(sessionId) ?? [];
        histories.set(sessionId, history);
        if (step.editFirst) history[0] = user("replacement");
        if (step.addTool) history.push({ role: "system", content: "Mid-conversation update",
            toolsAdded: [tool("other")], timestamp: 2 });
        if (step.user !== null) history.push(user(step.user));
        if (step.toolResult) {
            history.push({ role: "toolResult", toolCallId: "toolu_fixture", toolName: "read",
                content: [{ type: "text", text: "fixture result" }], isError: false, timestamp: 1 });
        }
        const context = normalizeContext({
            systemPrompt: step.system ?? "Fixture system",
            messages: step.warm ? history.slice(0, 1) : history,
            tools: [{
                ...tool(step.changeTool ? "other" : "read"),
                ...(step.strict && { constrainedSampling: { type: "json_schema", strict: "prefer" } }),
            }],
        });
        const hooks = [];
        const controller = new AbortController();
        const options = {
            sessionId, cacheRetention: step.cache ?? "short", disableContinuation: !!step.warm,
            maxTokens: step.maxTokens ?? 128, maxRetries: step.retries ?? 0, timeoutMs: 5000,
            signal: controller.signal, fetch: fetchFixture,
            ...(step.effort && { thinkingEnabled: true, effort: step.effort }),
            headers: { "x-fixture-turn": String(index + 1), ...step.headers },
            onPayload(body) {
                hooks.push(["payload", body.messages.length, body.betas ?? null, "thread" in body]);
                if (step.shortenPayload) body.messages[0].content = "first";
                if (step.replaceSystem) body.system[0].text = "payload system update";
                if (step.outputParams) Object.assign(body, step.outputParams);
                return body;
            },
            onResponse({ status }) {
                hooks.push(["response", status]);
                if (status === step.abortOnStatus) controller.abort();
            },
            onProviderStreamEvent(event) { if (step.abort && event.type === "content_block_stop") controller.abort(); },
        };
        const call = spec.registered ? models.stream(model, context, options) : stream(model, context, { ...options, apiKey });
        const result = await call.result();
        output.push({
            hooks, stop: result.stopReason === "toolUse" ? "tool_use" : result.stopReason,
            text: result.content.filter(part => part.type === "text").map(part => part.text).join(""),
            id: result.responseId ?? null,
            diagnostic: (result.diagnostics ?? []).map(item => [item.type, item.details.reason]),
            private_error: `${result.errorMessage ?? ""} ${JSON.stringify(result.diagnostics ?? [])}`.includes("fixture-private"),
            ...(step.outputParams && {
                format_conflict: (result.errorMessage ?? "").includes("Both output_format and output_config.format were provided."),
            }),
        });
        if (step.save !== false) history.push(result);
    }
    return output;
}

const traces = {};
for (const [name, endpoint] of JSON.parse(input)) {
    cleanupSessionResources();
    traces[name] = await observe(name, cases[name], endpoint);
}
process.stdout.write(JSON.stringify(traces));
