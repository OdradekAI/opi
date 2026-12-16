import { readFile } from "node:fs/promises";
import { request as httpRequest } from "node:http";
import { join } from "node:path";
import { Readable } from "node:stream";
import { pathToFileURL } from "node:url";

const [snapshot, family, input] = process.argv.slice(2);
const root = pathToFileURL(join(snapshot, "..", "node_modules", "@earendil-works", "pi-ai", "dist") + "/");
const { normalizeContext } = await import(new URL("utils/transcript.js", root));
const fixture = JSON.parse(await readFile(new URL(
    "../../../../../crates/opi-ai/tests/data/pi-1.6.1-provider-wire.json", import.meta.url,
)));
const { api, model: modelId, prefixModel } = fixture.providers[family];
const { stream, streamSimple } = await import(new URL(`api/${api}.js`, root));
const provider = {
    chat: "openai", responses: "openai", azure: "azure-openai-responses", bedrock: "amazon-bedrock",
}[family] ?? family;
const suffix = {
    chat: "/v1",
    responses: "/v1",
    azure: "/openai/v1?fixture=proxy&api-version=stale",
    gemini: "/v1beta",
}[family] ?? "";

function openCodeChatCase(scenario) {
    const suite = fixture.openCodeChat;
    if (!(family in suite.models) || !scenario.startsWith("opencode_")) return undefined;
    const go = scenario.startsWith("opencode_go_");
    const provider = go ? "opencode-go" : "opencode";
    const name = scenario.slice(go ? "opencode_go_".length : "opencode_".length);
    const builtin = suite.builtinCases[name];
    if (builtin) return { ...builtin, provider, opencodeBuiltin: true, openCodeChat: true,
        modelId: suite.models[family][provider] };
    const adapter = suite.adapterCases[name];
    if (adapter?.only && adapter.only !== family) return undefined;
    return adapter && { ...adapter, provider: family, openCodeChat: true };
}

if (family === "bedrock") {
    process.env.AWS_MAX_ATTEMPTS = "2";
    process.env.AWS_RETRY_MODE = "standard";
    process.env.AWS_EC2_METADATA_DISABLED = "true";
}

async function sendLogicalFixture(input, init, address, local) {
    const request = new Request(input, init);
    const headers = Object.fromEntries(request.headers);
    headers.host = address.host;
    const body = await request.text();
    return new Promise((resolve, reject) => {
        const sent = httpRequest({
            hostname: local.hostname,
            port: local.port,
            path: address.pathname + address.search,
            method: request.method,
            headers,
            signal: request.signal,
        }, (peer) => {
            const headers = new Headers();
            for (let i = 0; i < peer.rawHeaders.length; i += 2) {
                headers.append(peer.rawHeaders[i], peer.rawHeaders[i + 1]);
            }
            resolve(new Response(Readable.toWeb(peer), { status: peer.statusCode, headers }));
        });
        sent.once("error", reject);
        sent.end(body);
    });
}

async function observe(scenario, endpoint) {
    const local = new URL(endpoint);
    if (local.hostname !== "127.0.0.1" || local.protocol !== "http:" || local.origin !== endpoint) {
        throw new Error("expected a local HTTP origin");
    }
    const wireCase = (family === "azure" ? fixture.azureResponsesCases :
        family === "responses" ? fixture.openAiResponsesCases : {})[scenario] ?? openCodeChatCase(scenario);
    const id = wireCase?.modelId ?? (scenario === "endpoint_prefix" ? prefixModel : modelId);
    let builtinProvider;
    if (wireCase?.opencodeBuiltin) {
        const factory = wireCase.provider === "opencode"
            ? (await import(new URL("providers/opencode.js", root))).opencodeProvider
            : (await import(new URL("providers/opencode-go.js", root))).opencodeGoProvider;
        builtinProvider = factory();
    }
    const publishedRecord = builtinProvider?.getModels().find(model => model.id === id);
    if (builtinProvider && publishedRecord?.api !== api) throw new Error(`published ${api} fixture model '${id}' is missing`);
    const preparedRecord = ["prepared", "factory"].includes(wireCase?.entry) ? publishedRecord : undefined;
    const azureChat = scenario === "azure_standard_chat_query";
    const azureStandardPath = {
        azure_standard_query: "/openai/v1",
        azure_rewritten_query: "/openai/v1/responses",
        azure_standard_chat_query: "/openai/v1",
    }[scenario];
    const query = azureChat ? "fixture=one&fixture=two" : "fixture=one&fixture=two&api-version=stale";
    const logicalHost = wireCase?.logicalHost;
    const origin = logicalHost ? `http://${logicalHost}:${local.port}` : endpoint;
    const baseUrl = azureStandardPath
        ? `http://fixture.openai.azure.com:${local.port}${azureStandardPath}?${query}`
        : origin + (scenario === "endpoint_prefix"
            ? "/fixture?ignored=one&ignored=two"
            : wireCase?.basePath ?? (family === "responses" && wireCase ? "/fixture-responses/v1" : suffix));
    const model = {
        api: azureChat ? "openai-completions" : api, id, name: id,
        provider: azureChat ? "azure" :
            wireCase?.provider ?? (family === "responses" && wireCase ? "fixture-proxy" : provider),
        baseUrl: wireCase?.resolverBase ? endpoint + "/unresolved/v1"
            : wireCase?.modelHost ? `http://${wireCase.modelHost}:${local.port}${suffix}` : baseUrl,
        reasoning: false,
        input: ["text"], contextWindow: 200_000, maxTokens: 8192,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        ...(wireCase?.modelHeaders && { headers: wireCase.modelHeaders }),
        ...(family === "anthropic" && { compat: { supportsStrictTools: true } }),
        ...((azureChat || family === "chat") && { compat: {
            maxTokensField: "max_tokens", ...(wireCase?.openCodeChat && { supportsStore: false }),
        } }),
        ...(wireCase && !wireCase.openCodeChat && {
            compat: {
                promptCacheKeyMode: wireCase.promptCacheKeyMode,
                sessionAffinityFormat: wireCase.sessionAffinityFormat,
            },
        }),
        ...(preparedRecord && { ...preparedRecord, baseUrl }),
    };
    const tools = scenario === "strict" ? ["prefer", "require"].map((strict, i) => ({
        name: ["preferred", "required"][i], description: "Look up a value",
        parameters: {
            type: "object", properties: { value: { type: "string" }, optional: { type: "number" } },
            required: ["value"],
        },
        constrainedSampling: { type: "json_schema", strict },
    })) : [];
    const ctx = normalizeContext({
        systemPrompt: "provider system",
        messages: [{ role: "user", content: [{ type: "text", text: "say hello" }], timestamp: 1 }],
        tools,
    });
    const hooks = [];
    const controller = new AbortController();
    const { promise: deltaSeen, resolve: releaseAbort } = Promise.withResolvers();
    const streamModel = azureChat
        ? (await import(new URL("api/openai-completions.js", root))).stream
        : stream;
    const usesResolver = ["models", "resolved", "models-simple", "prepared", "typed"].includes(wireCase?.entry);
    const options = {
        ...(family === "bedrock" ? {
            region: "us-west-2",
            env: {
                AWS_BEDROCK_FORCE_HTTP1: "1",
                AWS_ACCESS_KEY_ID: "FIXTURESCOPEDKEY",
                AWS_SECRET_ACCESS_KEY: "fixture-scoped-secret",
                AWS_SESSION_TOKEN: "fixture-scoped-session",
            },
        } : (wireCase?.headerHooks || wireCase?.openCodeChat) && usesResolver
            ? {} : { apiKey: "local-provider-key" }),
        cacheRetention: wireCase?.cacheRetention ?? (wireCase && !wireCase.openCodeChat ? "short" : "none"),
        ...(family === "gemini" && preparedRecord && { thinking: { enabled: false } }),
        sessionId: wireCase?.sessionId,
        ...(wireCase?.callHeaders && { headers: wireCase.callHeaders }),
        ...(wireCase?.samplingPromptCacheKey !== undefined && {
            samplingParams: { prompt_cache_key: wireCase.samplingPromptCacheKey },
        }),
        maxTokens: 128,
        temperature: 0.25,
        signal: controller.signal,
        timeoutMs: 5_000,
        maxRetries: scenario.startsWith("retry") ? 1 : 0,
        ...(scenario === "retry_delay_cap" && { maxRetryDelayMs: 50 }),
        ...(family === "azure" && { azureApiVersion: "v1", azureBaseUrl: model.baseUrl }),
        fetch(input, init) {
            const address = new URL(typeof input === "string" || input instanceof URL ? input : input.url);
            if ((azureStandardPath || logicalHost) && address.origin === new URL(baseUrl).origin) {
                // Preserve the logical authority on Rust's loopback proxy peer.
                return sendLogicalFixture(input, init, address, local);
            }
            if (address.origin !== endpoint) throw new Error(`unexpected fixture origin ${address.origin}`);
            return globalThis.fetch(input, init);
        },
        async onPayload(payload) {
            hooks.push(["payload"]);
            return payload;
        },
        async onResponse({ status, headers }) {
            hooks.push(["response", status, headers["x-wire-fixture"] ?? null]);
        },
        async onProviderStreamEvent(event) {
            hooks.push(["raw", family === "bedrock" ? Object.keys(event)[0] : event.type ?? "chunk"]);
            if (scenario.startsWith("abort") && (event.fixtureAbort || event.responseId === "abort_fixture")) {
                await deltaSeen;
                controller.abort();
            }
        },
    };
    if (wireCase?.transformHeaders || wireCase?.transformInput || wireCase?.transformError) {
        options.transformHeaders = async (headers) => {
            hooks.push(["headers", headers]);
            await new Promise(setImmediate);
            if (wireCase.transformError) {
                throw new Error("Authorization: Bearer private-fixture-hook");
            }
            hooks.push(["headers_return"]);
            return wireCase.transformInput ? headers : wireCase.transformHeaders;
        };
    }
    let start;
    if (usesResolver) {
        const { createModels } = await import(new URL("models.js", root));
        const models = createModels(builtinProvider ? {
            authContext: {
                async env(name) {
                    if (name !== "OPENCODE_API_KEY") return undefined;
                    hooks.push(["resolver"]);
                    return "resolved-provider-key";
                },
                async fileExists() { return false; },
            },
        } : undefined);
        const resolverCalls = [wireCase, ...(wireCase.repeat ? [wireCase.repeat] : [])];
        let resolution = 0;
        models.setProvider(builtinProvider ?? {
            id: model.provider, name: model.provider, getModels: () => [model],
            stream: streamModel, streamSimple,
            auth: {
                apiKey: {
                    name: "fixture",
                    resolve: async () => {
                        if (wireCase.headerHooks || wireCase.openCodeChat) hooks.push(["resolver"]);
                        const current = resolverCalls[resolution++];
                        if (!current) throw new Error("resolver called twice for one logical call");
                        return {
                            auth: {
                                apiKey: wireCase.headerHooks || wireCase.openCodeChat ? "resolved-provider-key" : "local-provider-key",
                                headers: current.resolverHeaders ?? wireCase.routeHeaders,
                                ...((wireCase.resolverBase || wireCase.modelHost) && { baseUrl }),
                            },
                            source: "env",
                        };
                    },
                },
            },
        });
        start = wireCase.entry === "models-simple"
            ? () => models.streamSimple(model, ctx, options)
            : () => models.stream(model, ctx, options);
    } else if (wireCase?.entry === "factory") {
        start = () => builtinProvider.stream(model, ctx, options);
    } else if (wireCase?.entry === "factory-simple") {
        start = () => builtinProvider.streamSimple(model, ctx, options);
    } else {
        start = () => streamModel(model, ctx, options);
    }
    async function consume(resultStream) {
        const events = [];
        for await (const event of resultStream) {
            const type = event.type.replace(/^toolcall_/, "tool_call_");
            events.push(type === "text_delta" || type === "tool_call_delta"
                ? [type, event.contentIndex, event.delta] : [type]);
            if (type === "text_delta") releaseAbort();
        }
        const result = await resultStream.result();
        return {
            hooks: hooks.splice(0), events,
            result: {
                stop: result.stopReason === "toolUse" ? "tool_use" : result.stopReason,
                raw_stop: result.rawStopReason ?? null,
                text: result.content.filter((part) => part.type === "text").map((part) => part.text).join(""),
                thinking: result.content.filter((part) => part.type === "thinking").map((part) => part.thinking),
                id: result.responseId ?? null,
                diagnostics: result.diagnostics?.map(({ type, details }) => ({ type, details })) ?? [],
                usage: [result.usage.input, result.usage.output, result.usage.totalTokens],
                bucket_total: result.usage.input + result.usage.output + result.usage.cacheRead + result.usage.cacheWrite,
                error: result.errorMessage ?? null,
            },
        };
    }
    const first = await consume(start());
    if (wireCase?.repeat) first.repeat = await consume(start());
    return first;
}

const results = {};
for (const [scenario, endpoint] of JSON.parse(input)) {
    results[scenario] = await observe(scenario, endpoint);
}
process.stdout.write(JSON.stringify(results));
