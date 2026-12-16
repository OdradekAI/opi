// Exercise the published Models lookup with synthetic account data.
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixture, peer] = process.argv.slice(2);
const endpoint = new URL(peer);
if (endpoint.protocol !== "http:" || endpoint.hostname !== "127.0.0.1" || endpoint.username || endpoint.password) {
	throw new Error("OAuth fixture requires an uncredentialed loopback HTTP peer");
}
const root = join(snapshot, "packages", "ai");
const installed = join(dirname(snapshot), "node_modules", "@earendil-works", "pi-ai");
const manifest = JSON.parse(await readFile(join(installed, "package.json"), "utf8"));
if (manifest.version !== "1.6.1") throw new Error("Expected Pi AI 1.6.1");
const fromRelease = (path) => import(pathToFileURL(join(root, "dist", `${path}.js`)));
const { InMemoryCredentialStore, createModels, createProvider } = await fromRelease("index");
const { anthropicProvider } = await fromRelease("providers/anthropic");
const { cloudflareWorkersAIProvider } = await fromRelease("providers/cloudflare-workers-ai");
const { openaiCodexProvider } = await fromRelease("providers/openai-codex");
const { openaiProvider } = await fromRelease("providers/openai");
const providers = {
	anthropic: anthropicProvider,
	"cloudflare-workers-ai": cloudflareWorkersAIProvider,
	"openai-codex": openaiCodexProvider,
	openai: openaiProvider,
	"fixture-oauth": () => createProvider({
		id: "fixture-oauth",
		name: "Fixture",
		auth: {},
		models: [],
		api: { stream() { throw new Error("auth lookup started a model call"); } },
	}),
};
const cases = JSON.parse(await readFile(fixture, "utf8"));

function project(resolved) {
	if (!resolved) return null;
	const { auth, env, source } = resolved;
	const bearer = auth.headers?.Authorization?.replace(/^Bearer /, "");
	return {
		kind: source === "OAuth" ? "oauth" : bearer ? "bearer" : "key",
		value: bearer ?? auth.apiKey,
		envAccount: env?.CLOUDFLARE_ACCOUNT_ID,
		modelHeader: auth.headers?.["x-fixture-model"],
		account: auth.accountId,
	};
}

async function observe(spec) {
	const base = new InMemoryCredentialStore();
	let reads = 0;
	const mutations = [];
	const credentials = {
		read(id, options) {
			reads++;
			return base.read(id, options);
		},
		list: (...args) => base.list(...args),
		delete: (...args) => base.delete(...args),
		modify(id, fn, options) {
			const pending = spec.rejectModify ? Promise.reject(new Error("fixture-store-rejected")) : base.modify(id, fn, options);
			mutations.push(pending);
			return pending;
		},
	};
	const id = spec.provider;
	await base.modify(id, async () => spec.stored === "key"
		? { type: "api_key", key: "stored-key", env: { CLOUDFLARE_ACCOUNT_ID: "stored-account" } }
		: { type: "oauth", access: "old-access", refresh: "old-r", accountId: "fixture-account", expires: Date.now() + spec.ttl * 1000 });
	const models = createModels({ credentials, authContext: { env: async () => undefined, fileExists: async () => false } });
	const provider = providers[id]();
	const entered = Promise.withResolvers();
	const release = Promise.withResolvers();
	if (id !== "cloudflare-workers-ai") {
		provider.auth.oauth = {
			name: "Fixture OAuth",
			toAuth: async (credential) => ({ apiKey: credential.access, accountId: credential.accountId }),
			async refresh(credential, signal) {
				const response = await fetch(new URL(`/${spec.id}/refresh`, endpoint), {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ provider: id, refresh: credential.refresh }),
					redirect: "error",
					signal,
				});
				if (!response.ok) throw new Error("fixture-refresh-rejected");
				const rotated = await response.json();
				if (spec.cancel === "refresh") {
					entered.resolve();
					await release.promise;
				}
				return { ...credential, ...rotated, expires: Date.now() + rotated.ttl * 1000 };
			},
		};
	}
	models.setProvider(provider);
	const controller = new AbortController();
	if (spec.cancel === "before") controller.abort();
	const model = spec.model ? { provider: id, headers: { "x-fixture-model": "fixture-model" } } : id;
	const query = () => models.getAuth(model, {
		apiKey: spec.apiKey,
		env: spec.env,
		minOAuthValidityMs: spec.min === undefined ? undefined : spec.min * 1000,
		signal: controller.signal,
	}).then(project, (error) => error.name === "AbortError" ? "cancelled" : error.code ?? "unexpected");
	let results;
	if (spec.parallel) {
		results = await Promise.all([query(), query()]);
	} else if (spec.cancel === "refresh") {
		const pending = query();
		await Promise.race([entered.promise, pending.then(() => { throw new Error("refresh did not reach the peer"); })]);
		controller.abort();
		results = [await pending];
		release.resolve();
	} else {
		results = [await query()];
	}
	await Promise.allSettled(mutations);
	const stored = await base.read(id);
	return { results, reads, modifies: mutations.length, stored: stored.refresh ?? stored.key };
}

const output = {};
for (const spec of cases) output[spec.id] = await observe(spec);
console.log(JSON.stringify(output));
