import { InMemoryCredentialStore } from "@earendil-works/pi-ai";
import { bedrockConverseStreamApi } from "@earendil-works/pi-ai/api/bedrock-converse-stream.lazy";
import { createModels, createProvider } from "@earendil-works/pi-ai/models";
import { anthropicProvider } from "@earendil-works/pi-ai/providers/anthropic";

const env = {
	AWS_REGION: "us-west-2", AWS_BEDROCK_FORCE_HTTP1: "1", AWS_ACCESS_KEY_ID: "FIXTURESCOPEDKEY",
	AWS_SECRET_ACCESS_KEY: "fixture-scoped-secret", AWS_SESSION_TOKEN: "fixture-scoped-session",
	AWS_MAX_ATTEMPTS: "1", AWS_RETRY_MODE: "standard", AWS_EC2_METADATA_DISABLED: "true",
};
const context = { messages: [{ role: "user", content: "say hello", timestamp: 0 }] };
const eventsWithText = ["start", "text_start", "text_delta", "text_end", "done"];
const noModuleUrl = "Cannot read properties of undefined (reading 'endsWith')";

function check(condition, message) {
	if (!condition) throw new Error(message);
}

async function marker(peer, path) {
	return (await fetch(`${peer}/fixture/${path}`, { redirect: "manual", signal: AbortSignal.timeout(5000) })).status;
}

export async function awaitReached(peer, label) {
	for (let attempt = 0; ; attempt++) {
		const status = await marker(peer, `reached/${label}`);
		if (status === 204) return;
		check(status === 404 && attempt < 150, `${label} send did not reach the peer`);
		await new Promise((resolve) => setTimeout(resolve, 10));
	}
}

export async function exerciseHost(peer, { register, loads, supported = true, firstCallOnly = false }) {
	const origin = new URL(peer);
	check(origin.protocol === "http:" && origin.hostname === "127.0.0.1" && origin.origin === peer,
		"Expected an uncredentialed loopback origin");
	const credentials = new InMemoryCredentialStore();
	const models = createModels({
		credentials, authContext: { async env() { return undefined; }, async fileExists() { return false; } },
	});
	const model = {
		id: "fixture.model-1", name: "fixture.model-1", provider: "bedrock", baseUrl: peer,
		api: "bedrock-converse-stream", input: ["text"], reasoning: false,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 200_000, maxTokens: 8192,
	};
	const api = bedrockConverseStreamApi();
	let resolutions = 0;
	models.setProvider(createProvider({
		id: model.provider, api, models: [model],
		auth: { apiKey: { name: "Fixture SigV4", async resolve() { resolutions++; return { auth: {}, env }; } } },
	}));
	models.setProvider(anthropicProvider());
	const beforeRegistration = loads();
	await register();
	check(models.getModel(model.provider, model.id)?.id === model.id, "registered model lookup");
	check((await models.checkAuth("anthropic")) === undefined, "empty OAuth check");
	check((await models.getAuth("anthropic")) === undefined, "empty OAuth lookup");
	const cancelled = AbortSignal.abort();
	await models.login("anthropic", "oauth", {
		signal: cancelled,
		async prompt() { throw new Error("pre-cancelled login prompted"); },
		notify() { throw new Error("pre-cancelled login notified"); },
	}).then(() => { throw new Error("pre-cancelled login succeeded"); }, (error) => {
		check(error === cancelled.reason, "OAuth pre-cancel wins before importing the flow");
	});
	check(resolutions === 0, "registration did not resolve model auth");
	const afterRegistration = loads();
	check(await marker(peer, "registered") === 204, "fixture registration marker");

	const cases = supported
		? ["pre-cancel", "first-503", "recover", "cancel-in-flight", "reuse", "direct"]
		: ["pre-cancel", "first-unsupported", "reuse-unsupported", "direct"];
	const bedrock = [];
	const bedrockLoads = [];
	for (const scenario of firstCallOnly ? cases.slice(0, 2) : cases) {
		const cancel = new AbortController();
		if (scenario === "pre-cancel") cancel.abort();
		const statuses = [];
		const options = {
			signal: cancel.signal, cacheRetention: "none", maxTokens: 256, env,
			headers: { "x-fixture-case": scenario }, onResponse({ status }) { statuses.push(status); },
		};
		const stream = scenario === "direct" ? api.stream(model, context, options)
			: scenario.startsWith("reuse") ? models.stream(model, context, options) : models.streamSimple(model, context, options);
		if (scenario === "cancel-in-flight") {
			await awaitReached(peer, "bedrock");
			cancel.abort();
		}
		const events = [];
		for await (const event of stream) events.push(event.type);
		const result = await stream.result();
		const text = result.content.filter((part) => part.type === "text").map((part) => part.text).join("");
		const bodyDetail = result.errorMessage?.includes("fixture-sensitive-error-detail") ?? false;
		const row = { case: scenario, events, stop: result.stopReason, text, statuses, body_detail: bodyDetail };
		if (firstCallOnly && scenario === "first-503") {
			check(result.errorMessage?.includes("getReader is not a function"), "browser Smithy collector must observe the Node HTTP response mismatch");
			row.transport_error = "non-web-readable-body";
		}
		bedrock.push(row);
		bedrockLoads.push(loads());
		if (!supported && scenario !== "pre-cancel") {
			check(result.stopReason === "error" && result.errorMessage === noModuleUrl,
				`Worker did not fail at the Bedrock import boundary: ${result.errorMessage}`);
		} else if (result.stopReason === "stop") {
			check(events.join() === eventsWithText.join() && text === "Hello", "streamed model text");
		}
	}

	await credentials.modify("anthropic", async () => ({
		type: "oauth", access: "fixture-stored", refresh: "fixture-refresh", expires: Date.now() + 3_600_000,
	}));
	const oauth = [];
	for (let attempt = 0; attempt < 2; attempt++) {
		try {
			const auth = await models.getAuth("anthropic");
			check(supported && auth?.auth.apiKey === "fixture-stored", "embedded OAuth implementation");
			oauth.push("ready");
		} catch (error) {
			check(!supported && error.code === "oauth" && error.cause?.message === noModuleUrl,
				`Worker did not fail at the OAuth import boundary: ${error.cause?.message ?? error.message}`);
			oauth.push("import-error");
		}
	}
	return { bedrock, oauth, load_failure: supported ? null : "missing-import-meta-url",
		loads: { beforeRegistration, afterRegistration, bedrock: bedrockLoads, final: loads() } };
}
