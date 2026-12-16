import { InMemoryCredentialStore, createModels } from "@earendil-works/pi-ai";
import {
	CLOUDFLARE_GATEWAY_BINDING_AUTH_SENTINEL as sentinel,
	createAiBindingFetch,
} from "@earendil-works/pi-ai/api/cloudflare-ai-binding";
import { cloudflareAIGatewayProvider } from "@earendil-works/pi-ai/providers/cloudflare-ai-gateway";
import { cloudflareWorkersAIProvider } from "@earendil-works/pi-ai/providers/cloudflare-workers-ai";

const bindingOrigin = "https://workers-binding.ai";
const prefix = "/ai-gateway/gateways/fixture-binding";
const tag = "x-fixture-case";
const bindingAuth = `Bearer ${sentinel}`;

function observedHeaders(headers) {
	return Object.fromEntries(["content-type", "cf-aig-log-id", "x-request-id"].map(
		(name) => [name, headers[name] ?? null],
	));
}

async function chat(models, gateway, env, test) {
	const { id, provider, model: modelId, api, mode, stage } = test;
	let model = models.getModel(provider, modelId);
	if (model?.api !== api) throw new Error(`wrong catalog route ${id}`);
	const catalogBase = model.baseUrl;
	if (test.base) model = { ...model, baseUrl: test.base };
	if (mode === "binding") model = { ...model, baseUrl: bindingOrigin + prefix + test.route };
	const abort = new AbortController();
	if (stage === "pre-cancel") abort.abort();
	const trace = [];
	const options = {
		maxTokens: 256, maxRetries: 0, cacheRetention: "none", timeoutMs: 7000,
		signal: abort.signal, headers: { [tag]: id, "cf-aig-metadata": '{"test":"sdk-pair"}' },
		onPayload(body) { trace.push(["payload", body.model]); },
		onResponse({ status, headers }) { trace.push(["response", status, observedHeaders(headers)]); },
		...test.options,
	};
	const context = { messages: [{ role: "user", content: [{ type: "text", text: "Gateway fixture" }], timestamp: 0 }] };
	let stream;
	if (mode === "binding") {
		Object.assign(options.headers, { "cf-aig-authorization": bindingAuth, Authorization: null, "x-api-key": null });
		stream = gateway.streamSimple(model, context, { ...options, fetch: createAiBindingFetch(env.AI) });
	} else {
		if (test.native && api === "anthropic-messages") options.thinkingEnabled = false;
		stream = test.native ? models.stream(model, context, options) : models.streamSimple(model, context, options);
	}
	for await (const event of stream) {
		trace.push(event.type === "text_delta" ? [event.type, event.delta] : event.type);
		if (stage === "cancel" && event.type === "text_delta") abort.abort();
	}
	const result = await stream.result();
	const { input, output, cacheRead, cacheWrite, totalTokens } = result.usage;
	return {
		id, api, catalogBase, trace, stop: result.stopReason, responseId: result.responseId ?? null,
		text: result.content.filter(({ type }) => type === "text").map(({ text }) => text).join(""),
		usage: [input, output, cacheRead, cacheWrite, totalTokens], error: result.errorMessage ?? null,
	};
}

async function exerciseBinding(binding) {
	let failure;
	try { createAiBindingFetch({ aiGatewayLogId: null }); }
	catch (error) { failure = { type: error.name, message: error.message }; }
	let received;
	let expected;
	const wrapper = {
		aiGatewayLogId: binding.aiGatewayLogId,
		inner: binding,
		async fetch(input) {
			received = input === expected;
			return this.reply = await this.inner.fetch(input);
		},
	};
	const dispatch = createAiBindingFetch(wrapper);
	wrapper.fetch = () => { throw new Error("late binding replacement"); };
	const rows = [];
	for (const [id, method] of [["binding-raw-put", "PUT"], ["binding-raw-get", "GET"]]) {
		const headers = { [tag]: id, "cf-aig-authorization": bindingAuth };
		let body;
		if (method === "PUT") {
			headers["content-type"] = "application/octet-stream";
			body = new ReadableStream({
				start(controller) {
					controller.enqueue(Uint8Array.of(0, 255));
					controller.enqueue(Uint8Array.of(13, 10));
					controller.close();
				},
			});
		}
		expected = new Request(`${bindingOrigin}${prefix}/openai/raw?repeat=one&repeat=two%2Fthree`, {
			method, headers, body, ...(body ? { duplex: "half" } : {}),
		});
		const response = await dispatch(expected);
		rows.push({ id, status: response.status, sameRequest: received, sameResponse: response === wrapper.reply,
			body: Array.from(new Uint8Array(await response.arrayBuffer())), headers: observedHeaders(Object.fromEntries(response.headers)) });
	}
	return { failure, bindingClass: binding.constructor.name, fetchType: typeof binding.fetch, rows };
}

async function exercise(env) {
	const { cases, ambient } = env.PLAN;
	const store = new InMemoryCredentialStore();
	const models = createModels({ credentials: store, authContext: {
		async env(name) { return ambient[name]; }, async fileExists() { return false; },
	} });
	const gateway = cloudflareAIGatewayProvider();
	models.setProvider(gateway);
	models.setProvider(cloudflareWorkersAIProvider());
	const rows = [];
	for (const test of cases) {
		await store.delete(test.provider);
		if (test.stored) await store.modify(test.provider, async () => ({ type: "api_key", ...test.stored }));
		rows.push(await chat(models, gateway, env, test));
	}
	return { rows, binding: await exerciseBinding(env.AI) };
}

async function relay(request, binding, target) {
	const upstream = await binding.fetch(new Request(target, request), { signal: request.signal });
	if (!upstream.body) return upstream;
	const reader = upstream.body.getReader();
	return new Response(new ReadableStream({
		async pull(controller) {
			const part = await reader.read();
			if (part.done) controller.close();
			else controller.enqueue(part.value);
		},
		cancel(reason) { return reader.cancel(reason); },
	}), upstream);
}

export default {
	async fetch(request, env) {
		const url = new URL(request.url);
		if (request.method === "GET" && url.pathname === "/ready") return new Response("ready");
		if (request.method === "GET" && url.pathname === "/exercise") return Response.json(await exercise(env));
		// Native Rust sends its provider request to the same Worker through its ordinary HTTP client.
		const raw = url.pathname === `${prefix}/openai/raw` && ["PUT", "GET"].includes(request.method);
		if (url.pathname.startsWith(`${prefix}/`) && request.headers.has(tag) && (request.method === "POST" || raw)) {
			return relay(request, env.AI, bindingOrigin + url.pathname + url.search);
		}
		return new Response("unknown fixture route", { status: 404 });
	},
};
