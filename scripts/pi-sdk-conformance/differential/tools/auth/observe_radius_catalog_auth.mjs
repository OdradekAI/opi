import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, gateway, file, input] = process.argv.slice(2);
const peer = new URL(gateway);
assert.equal(peer.hostname, "127.0.0.1");
assert.equal(peer.protocol, "http:");
assert.equal(peer.origin, gateway);
assert.equal(basename(snapshot), "pi-1.6.1");

const ai = join(dirname(snapshot), "node_modules/@earendil-works/pi-ai");
const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const { createModels, InMemoryCredentialStore, InMemoryModelsStore } =
	await import(pathToFileURL(join(ai, manifest.exports["."].import)));
const radius = manifest.exports["./providers/*"].import.replace("*", "radius");
const { radiusProvider } = await import(pathToFileURL(join(ai, radius)));

const fetch = globalThis.fetch;
let catalogSends = 0;
globalThis.fetch = async (input, options) => {
	const url = new URL(input);
	assert.equal(url.origin, gateway);
	assert.ok(["/v1/oauth/token", "/v1/config"].includes(url.pathname));
	if (url.pathname === "/v1/config") catalogSends++;
	return fetch(input, { ...options, redirect: "error" });
};

function identity({ access, refresh }) {
	if (access === "fixture-radius-old-access" && refresh === "fixture-radius-old-refresh") return "issued";
	if (access === "fixture-radius-new-access" && refresh === "fixture-radius-new-refresh") return "rotated";
	throw new Error("unexpected synthetic credential identity");
}

const scenario = JSON.parse(input);
const id = "radius";
const canary = "FIXTURE_PRIVATE_RADIUS_BODY";
const stored = new InMemoryCredentialStore();
const initial = {
	type: "oauth", access: "fixture-radius-old-access", refresh: "fixture-radius-old-refresh",
	// Match the service lifetime represented by the Rust seed.
	expires: Date.now() + (scenario.ttl - 60) * 1000,
};
async function persist(credential) {
	await writeFile(file, JSON.stringify(credential), { flush: true, mode: 0o600 });
}
await stored.modify(id, async () => initial);
await persist(initial);
let envReads = 0;
let readCredential = false;
const heldCommit = ["hold-commit", "cancel-commit"].includes(scenario.mode);
const entered = Promise.withResolvers();
const release = Promise.withResolvers();
let mutation;
const credentials = {
	read(...args) {
		readCredential = true;
		return stored.read(...args);
	},
	modify(key, update, options) {
		mutation = stored.modify(key, async (current) => {
			const next = await update(current);
			if (next) {
				if (heldCommit) {
					entered.resolve();
					await release.promise;
				}
				if (scenario.mode === "reject-write") throw new Error(canary);
				await persist(next);
			}
			return next;
		}, options);
		return mutation;
	},
};
const modelsStore = new InMemoryModelsStore();
await modelsStore.write(id, { models: [{
	id: "seed", name: "Seed", provider: id, api: "pi-messages", baseUrl: gateway + "/v1",
	input: ["text"], reasoning: false, contextWindow: 65536, maxTokens: 8192,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
}] });
const models = createModels({
	credentials, modelsStore,
	authContext: {
		env: async (name) => {
			envReads++;
			return name === "RADIUS_API_KEY" ? "fixture-radius-key" : undefined;
		},
		fileExists: async () => false,
	},
});
models.setProvider(radiusProvider({ gateway }));
const cancel = new AbortController();
if (scenario.mode === "pre-cancelled") cancel.abort();
const signal = AbortSignal.any([cancel.signal, AbortSignal.timeout(8000)]);
const allowNetwork = scenario.mode !== "offline";
const pending = models.refresh({ providers: [id], allowNetwork, signal });
let report;
if (heldCommit) {
	await Promise.race([
		entered.promise,
		pending.then(() => { throw new Error("catalog refresh completed before the credential write"); }),
	]);
	assert.equal(catalogSends, 0);
	assert.equal(identity(JSON.parse(await readFile(file, "utf8"))), "issued");
	if (scenario.mode === "cancel-commit") {
		cancel.abort();
		report = await pending;
		assert.equal(report.aborted, true);
		assert.equal(catalogSends, 0);
		assert.equal(identity(JSON.parse(await readFile(file, "utf8"))), "issued");
	}
	release.resolve();
	if (scenario.mode === "cancel-commit") await mutation;
}
report ??= await pending;
assert.equal(report.aborted, cancel.signal.aborted);
let outcome = report.aborted ? "cancelled" : allowNetwork ? "published" : "offline";
const error = report.errors.get(id);
assert.equal(report.errors.size, error ? 1 : 0);
if (error) {
	switch (scenario.mode) {
		case "reject-exchange":
			assert.equal(error.code, "oauth");
			assert.ok(error.cause.message.includes(canary));
			outcome = "exchange-error";
			break;
		case "reject-write":
			assert.equal(error.code, "auth");
			assert.equal(error.cause.message, canary);
			outcome = "write-error";
			break;
		case "reject-catalog":
			assert.ok(error.message.includes("503") && error.message.includes(canary));
			outcome = "catalog-error";
			break;
		default:
			throw new Error("unexpected Radius catalog failure");
	}
}
assert.equal(envReads, 0);
const cred = identity(JSON.parse(await readFile(file, "utf8")));
assert.equal(cred, identity(await stored.read(id)));
const catalog = models.getModels(id).map((model) => model.id);
const savedCatalog = (await modelsStore.read(id)).models.map((model) => model.id);
if (scenario.mode !== "pre-cancelled") assert.deepEqual(catalog, savedCatalog);
console.log(JSON.stringify({
	outcome, cred, catalog, saved_catalog: savedCatalog, read_credential: readCredential, held_commit: heldCommit,
}));
