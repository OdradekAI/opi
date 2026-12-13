import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, peer, scenario, ...args] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
assert.equal(basename(snapshot), "pi-1.6.1");
const ai = join(dirname(snapshot), "node_modules/@earendil-works/pi-ai");
const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const radius = manifest.exports["./providers/*"].import.replace("*", "radius");
const { radiusProvider } = await import(pathToFileURL(join(ai, radius)).href);

const fetch = globalThis.fetch;
globalThis.fetch = async (input, options) => {
	const url = new URL(input);
	assert.equal(url.origin, peer);
	assert.ok(["/v1/oauth", "/v1/oauth/device", "/v1/oauth/token"].includes(url.pathname));
	return fetch(input, { ...options, redirect: "error" });
};

function browserQueryMatches(query) {
	return query.size === 8 && Object.entries({
		response_type: "code", client_id: "pi-gateway", redirect_uri: "http://127.0.0.1:1456/oauth/callback",
		scope: "gateway offline_access", code_challenge_method: "S256", handoff: "url",
	}).every(([name, value]) => query.get(name) === value)
		&& query.get("code_challenge")?.length === 43 && (query.get("state")?.length ?? 0) >= 16;
}

async function observeEndpoint(mode) {
	assert.ok(["browser", "device-code"].includes(mode));
	const browser = mode === "browser";
	const controller = new AbortController();
	const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(5000)]);
	let shown;
	await assert.rejects(radiusProvider({ gateway: peer }).auth.oauth.login({
		signal,
		async prompt(prompt) {
			assert.equal(prompt.type, "select");
			return mode;
		},
		notify(notice) {
			if (notice.type !== "auth_url" && notice.type !== "device_code") return;
			assert.equal(shown, undefined);
			assert.equal(notice.type, browser ? "auth_url" : "device_code");
			if (!browser) assert.equal(notice.userCode, "RAD-CODE");
			shown = browser ? notice.url : notice.verificationUri;
			controller.abort();
		},
	}), (error) => {
		if (shown) return controller.signal.aborted;
		assert.match(error.message, browser ? /^Invalid Radius OAuth config/ : /^Untrusted verification_uri/);
		assert.ok(!error.message.includes("CANARY"));
		return true;
	});
	return {
		presented: shown !== undefined,
		normalized: browser
			? (shown?.startsWith("http://radius.example/a%20b?") && shown?.endsWith("#help")) ?? false
			: shown === "https://radius.example/device%20start?lang=en#help",
		pkce_query: browser && shown ? browserQueryMatches(new URL(shown).searchParams) : null,
	};
}

function expiryMetadata(expires, ttl) {
	const remaining = expires - Date.now();
	if (Math.abs(remaining - ttl * 1000) < 5000) return "service";
	if (Math.abs(remaining - (ttl - 60) * 1000) < 5000) return "margin";
	return "unexpected";
}

function tokenIdentity(access) {
	if (access === "radius-access-1") return "issued";
	if (access === "radius-access-2") return "rotated";
	throw new Error("unrecognized controlled access token");
}

async function observeExpiry(issuedTtl, refreshTtl, minimum, queries) {
	const { InMemoryCredentialStore, createModels } = await import(pathToFileURL(join(ai, manifest.exports["."].import)));
	const id = "radius-expiry-test";
	const credentials = new InMemoryCredentialStore();
	const models = createModels({ credentials, authContext: { env: async () => undefined, fileExists: async () => false } });
	models.setProvider(radiusProvider({ id, name: "Radius Test", gateway: peer }));
	const signal = AbortSignal.timeout(5000);
	const issued = await models.login(id, "oauth", {
		signal,
		async prompt(prompt) {
			assert.equal(prompt.type, "select");
			return "device-code";
		},
		notify(notice) {
			if (notice.type === "device_code") assert.equal(notice.userCode, "RAD-CODE");
		},
	});
	assert.equal(issued.type, "oauth");
	assert.equal(tokenIdentity(issued.access), "issued");
	const issued_expiry = expiryMetadata(issued.expires, Number(issuedTtl));
	const outcomes = [];
	for (let index = 0; index < Number(queries); index++) {
		const result = await models.getAuth(id, {
			signal,
			minOAuthValidityMs: minimum === "default" ? undefined : Number(minimum) * 1000,
		}).then((resolved) => {
			assert.equal(resolved.source, "OAuth");
			return tokenIdentity(resolved.auth.apiKey);
		}, (error) => {
			assert.equal(error.code, "oauth");
			assert.match(error.message, /expires too soon/);
			return "too-short";
		});
		outcomes.push(result);
	}
	const credential = await credentials.read(id);
	assert.equal(credential.type, "oauth");
	const stored = tokenIdentity(credential.access);
	assert.ok(credential.refresh === (stored === "issued" ? "radius-refresh-1" : "radius-refresh-2"));
	const stored_expiry = expiryMetadata(credential.expires, Number(stored === "issued" ? issuedTtl : refreshTtl));
	return { issued_expiry, outcomes, stored, stored_expiry };
}

assert.ok(["endpoint", "expiry"].includes(scenario));
console.log(JSON.stringify(await (scenario === "endpoint" ? observeEndpoint(...args) : observeExpiry(...args))));
