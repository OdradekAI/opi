import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixture, inputsPath, peer] = process.argv.slice(2);
const endpoint = new URL(peer);
if (endpoint.protocol !== "http:" || endpoint.hostname !== "127.0.0.1" || peer !== endpoint.origin) {
	throw new Error("Cloud lookup fixture requires an uncredentialed loopback HTTP origin");
}
const installed = join(dirname(snapshot), "node_modules", "@earendil-works", "pi-ai");
const manifest = JSON.parse(await readFile(join(installed, "package.json"), "utf8"));
if (manifest.version !== "1.6.1") throw new Error("Expected Pi AI 1.6.1");
const fromRelease = (name) => import(pathToFileURL(join(snapshot, "packages", "ai", "dist", `${name}.js`)));
const { createModels } = await fromRelease("index");
const { amazonBedrockProvider } = await fromRelease("providers/amazon-bedrock");
const { googleVertexProvider } = await fromRelease("providers/google-vertex");
const cases = JSON.parse(await readFile(fixture, "utf8"));
const inputs = JSON.parse(await readFile(inputsPath, "utf8"));

function lookupTrace(resolution) {
	if (!resolution) return { status: "missing" };
	return {
		status: "ready",
		key: resolution.auth.apiKey ?? null,
		header: resolution.auth.headers?.["x-fixture-model"] ?? null,
	};
}

async function observe(spec) {
	const bedrock = spec.provider === "amazon-bedrock";
	const origin = `${peer}/${spec.id}`;
	const files = inputs[spec.id];
	if (spec.adc) {
		const credential = JSON.parse(await readFile(files.adc, "utf8"));
		if (credential.type !== "external_account" || credential.token_url !== `${origin}/sts` ||
			credential.credential_source?.url !== `${origin}/subject` || credential.service_account_impersonation_url) {
			throw new Error("ADC fixture must use the same peer for both exchanges");
		}
	}
	const expand = (env) => Object.fromEntries(Object.entries(env ?? {}).map(([name, value]) => [
		name, value === "@adc" ? files.adc : value === "@missing" ? files.missing : value,
	]));
	const ambient = { ...inputs.awsIsolation, ...expand(spec.ambient) };
	for (const [name, value] of Object.entries(ambient)) process.env[name] = value;
	try {
		let reads = 0;
		const credential = spec.storedKey !== undefined || spec.storedEnv
			? { type: "api_key", key: spec.storedKey, env: expand(spec.storedEnv) } : undefined;
		const models = createModels({
			credentials: {
				async read() {
					reads++;
					if (spec.storeUnavailable) throw new Error("fixture store unavailable");
					return credential;
				},
			},
			authContext: {
				env: async (name) => ambient[name],
				fileExists: async (path) => spec.adc && path === files.adc,
			},
		});
		const provider = bedrock ? amazonBedrockProvider() : googleVertexProvider();
		models.setProvider(provider);
		const suffix = spec.vertexEndpoint?.dedicated ?? spec.vertexEndpoint?.generic ?? "";
		const baseUrl = `${origin}${suffix}`;
		if (new URL(baseUrl).origin !== endpoint.origin) throw new Error("Model base must use the same peer");
		const model = {
			id: bedrock ? "us.anthropic.claude-opus-4-8" : "gemini-2.5-flash",
			name: "Loopback credential lookup fixture",
			api: bedrock ? "bedrock-converse-stream" : "google-vertex",
			provider: spec.provider,
			baseUrl,
			input: ["text"],
			reasoning: false,
			contextWindow: 32768,
			maxTokens: 4096,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
			headers: { "x-fixture-model": "lookup-model" },
		};
		const signal = spec.cancelled ? AbortSignal.abort() : AbortSignal.timeout(8000);
		const authOptions = { apiKey: spec.apiKey, env: expand(spec.env), signal };
		const queries = [];
		const counts = [];
		for (const target of [spec.provider, model]) {
			const before = reads;
			queries.push(await models.getAuth(target, authOptions).then(lookupTrace,
				(error) => ({ status: error.name === "AbortError" ? "cancelled" : "error" })));
			counts.push(reads - before);
		}
		const marker = await fetch(`${origin}/lookup-complete`, { redirect: "error" });
		if (marker.status !== 204) throw new Error("Lookup phase marker was rejected");
		const before = reads;
		const context = {
			messages: [{ role: "user", content: [{ type: "text", text: "fixture user" }], timestamp: 0 }],
		};
		const response = await models.completeSimple(model, context, {
			...authOptions, maxTokens: 128, maxRetries: 0,
			fetch(input, init) {
				const url = new URL(typeof input === "string" || input instanceof URL ? input : input.url);
				if (url.origin !== endpoint.origin || !url.pathname.startsWith(`/${spec.id}/`)) {
					throw new Error("Model fixture must stay on the controlled peer");
				}
				return globalThis.fetch(input, { ...init, redirect: "error" });
			},
		});
		counts.push(reads - before);
		const text = response.content.filter((item) => item.type === "text").map((item) => item.text).join("");
		const result = response.stopReason === "aborted" ? "cancelled" : response.stopReason === "error" ? "error"
			: response.stopReason === "stop" && text === "cloud lookup ok" ? "text" : "unexpected";
		return { queries, reads: counts, result };
	} finally {
		for (const name of Object.keys(ambient)) delete process.env[name];
	}
}

const output = {};
for (const spec of cases) output[spec.id] = await observe(spec);
console.log(JSON.stringify(output));
