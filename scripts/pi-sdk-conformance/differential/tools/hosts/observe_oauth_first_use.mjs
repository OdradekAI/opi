import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, peer] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
assert.equal(basename(snapshot), "pi-1.6.1");
const ai = join(dirname(snapshot), "node_modules/@earendil-works/pi-ai");
const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const load = (entry) => import(pathToFileURL(join(ai, entry)).href);

const flows = new Map([
	["anthropic", "anthropic"], ["openai", "openai-chatgpt"], ["openai-codex", "openai-codex"],
	["github-copilot", "github-copilot"], ["openrouter", "openrouter"], ["kimi-coding", "kimi-coding"],
	["meta", "meta"], ["xai", "xai"],
]);
const modules = new Set(flows.values());
const loaded = [];
const allowed = new Map([
	["https://platform.claude.com/v1/oauth/token", "POST"],
	["https://auth.openai.com/api/accounts/oauth/token", "POST"],
	["https://auth.openai.com/oauth/token", "POST"],
	["https://api.github.com/copilot_internal/v2/token", "GET"],
	["https://api.individual.githubcopilot.com/models", "GET"],
	["https://auth.kimi.com/api/oauth/token", "POST"],
	["https://api.meta.ai/muse-code/key", "POST"],
	["https://auth.x.ai/oauth2/token", "POST"],
]);
const fetch = globalThis.fetch;
let sends = 0;
globalThis.fetch = function (input, init) {
	const url = new URL(input);
	assert.equal(allowed.get(url.href), init?.method ?? "GET", "unapproved OAuth fixture request");
	sends++;
	return fetch(`${peer}${url.pathname}`, { ...init, redirect: "error" });
};

const hooks = registerHooks({ load(url, context, next) {
	const flow = url.match(/\/dist\/auth\/oauth\/([^/]+)\.js$/)?.[1];
	if (modules.has(flow)) loaded.push(flow);
	return next(url, context);
} });
const watchdog = setTimeout(() => { throw new Error("OAuth first use did not finish"); }, 15000);
try {
	const { InMemoryCredentialStore } = await load(manifest.exports["."].import);
	const { builtinModels } = await load(manifest.exports["./providers/*"].import.replace("*", "all"));
	const { registerLazyOAuthFlows } = await load(manifest.exports["./lazy-oauth"].import);
	const credentials = new InMemoryCredentialStore();
	const models = builtinModels({
		credentials, authContext: { async env() { return undefined; }, async fileExists() { return false; } },
	});
	registerLazyOAuthFlows();
	const cancelled = [];
	for (const [provider] of flows) {
		assert.ok(models.getProviders().find(({ id }) => id === provider).auth.oauth.name);
		assert.equal(await models.checkAuth(provider), undefined);
		assert.equal(await models.getAuth(provider), undefined);
		const interaction = { prompts: 0, notices: 0 };
		const login = models.login(provider, "oauth", {
			signal: AbortSignal.abort(),
			async prompt() { interaction.prompts++; return ""; },
			notify() { interaction.notices++; },
		});
		await assert.rejects(login, { name: "AbortError" });
		assert.equal(await credentials.read(provider), undefined);
		cancelled.push({ provider, stop: "aborted", ...interaction });
	}
	assert.deepEqual(loaded, []);
	assert.equal(sends, 0);

	const first_use = [];
	for (const [provider, module] of flows) {
		const before = sends;
		const retained = provider === "openrouter";
		const original = {
			type: "oauth", access: "fixture-old-access", refresh: "fixture-old-refresh",
			expires: Date.now() + (retained ? 3_600_000 : -600_000),
			...(provider === "openai" ? { clientId: "fixture-issued-client" } : {}),
		};
		await credentials.modify(provider, async () => original);
		assert.equal((await models.checkAuth(provider)).type, "oauth");
		assert.ok(!loaded.includes(module));
		assert.equal(sends, before);
		let failure = null;
		if (provider === "xai") {
			await assert.rejects(models.getAuth(provider), (error) => {
				assert.equal(error.code, "oauth");
				failure = { retained: true, body_detail: error.cause?.message.includes("fixture-sensitive-error-detail") ?? false };
				return true;
			});
			assert.deepEqual(await credentials.read(provider), original);
		}
		const first = await models.getAuth(provider);
		assert.equal(first.source, "OAuth");
		assert.equal(loaded.at(-1), module);
		const stored = await credentials.read(provider);
		const auth = first.auth.apiKey ?? new Headers(first.auth.headers).get("authorization")?.slice(7);
		assert.ok(auth === stored.access, "request auth must use acknowledged credential");
		assert.equal(stored.access === original.access, retained);
		const firstSends = sends - before;
		assert.deepEqual(await models.getAuth(provider), first);
		assert.equal(sends - before, firstSends);
		const special = provider === "github-copilot" ? first.auth.baseUrl
			: provider === "openai-codex" ? stored.accountId : null;
		first_use.push({ provider, stored: retained ? "reused" : "rotated", failure, sends: firstSends, special });
	}
	assert.deepEqual(loaded, [...flows.values()]);
	console.log(JSON.stringify({ cancelled, first_use, loaded }));
} finally {
	clearTimeout(watchdog);
	hooks.deregister();
}
