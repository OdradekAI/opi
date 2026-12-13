import assert from "node:assert/strict";
import { readFile, rename, writeFile } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, gateway, dir, input, label] = process.argv.slice(2);
const scenario = JSON.parse(label);
const legacy = scenario.startsWith("legacy-");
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
const deadline = AbortSignal.timeout(12000);
globalThis.fetch = async (input, options) => {
	const url = new URL(input);
	assert.equal(url.origin, gateway);
	assert.ok(["/v1/oauth/token", "/v1/config"].includes(url.pathname));
	return fetch(input, { ...options, redirect: "error" });
};
async function barrier(name) {
	const response = await fetch(gateway + "/fixture/" + name, { method: "POST", signal: deadline });
	assert.equal(response.status, 204);
}

const credentialFile = join(dir, "credential.json");
const catalogFile = join(dir, "catalog.json");
const id = "radius";
const stored = new InMemoryCredentialStore();
const initial = legacy
	? JSON.parse(await readFile(input, "utf8"))
	: { type: "oauth", access: "fixture-radius-old-access", refresh: "fixture-radius-old-refresh", expires: Date.now() - 90000 };
await stored.modify(id, async () => initial);
await writeFile(credentialFile, JSON.stringify(initial), { flush: true, mode: 0o600 });

let mutation;
let modificationStarted = Promise.withResolvers();
const credentials = {
	read: (...args) => stored.read(...args),
	modify(key, update, options) {
		const notice = modificationStarted;
		modificationStarted = Promise.withResolvers();
		const pending = stored.modify(key, async (current) => {
			const next = await update(current);
			if (next) await writeFile(credentialFile, JSON.stringify(next), { flush: true, mode: 0o600 });
			return next;
		}, options);
		mutation = pending;
		notice.resolve();
		return pending;
	},
};

const memory = new InMemoryModelsStore();
let tail = Promise.resolve();
const modelsStore = {
	read: (...args) => memory.read(...args),
	write(key, entry, options) {
		const pending = tail.then(async () => {
			options?.signal?.throwIfAborted();
			await writeFile(catalogFile + ".pending", JSON.stringify(entry), { flush: true });
			await rename(catalogFile + ".pending", catalogFile);
			await memory.write(key, entry);
		});
		tail = pending.catch(() => {});
		return pending;
	},
};
const seed = {
	id: "seed", name: "Seed", provider: id, api: "pi-messages", baseUrl: gateway + "/v1",
	input: ["text"], reasoning: false, contextWindow: 65536, maxTokens: 8192,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
};
if (!legacy || scenario === "legacy-empty-cache") {
	await modelsStore.write(id, { models: legacy ? [] : [seed] });
}

function newModels(store = modelsStore) {
	const models = createModels({
		credentials, modelsStore: store,
		authContext: {
			env: async () => { throw new Error("unexpected ambient credential lookup"); },
			fileExists: async () => false,
		},
	});
	models.setProvider(radiusProvider({ gateway }));
	return models;
}
async function refresh(models, allowNetwork = true, signal = deadline) {
	const result = await models.refresh({ providers: [id], allowNetwork, signal });
	assert.equal(result.errors.size, 0);
	return result.aborted ? "cancelled" : "completed";
}
function live(models) {
	return models.getModels(id).map((model) => model.id);
}
async function readSaved() {
	try {
		return JSON.parse(await readFile(catalogFile, "utf8"));
	} catch (error) {
		if (error.code !== "ENOENT") throw error;
	}
}
async function checkpoint() {
	const { access, refresh } = JSON.parse(await readFile(credentialFile, "utf8"));
	assert.ok(["fixture-radius-old-access", "fixture-radius-new-access"].includes(access));
	const credential = access === "fixture-radius-old-access" ? "issued" : "rotated";
	assert.equal(refresh, credential === "issued" ? "fixture-radius-old-refresh" : "fixture-radius-new-refresh");
	const entry = await readSaved();
	return { credential, saved: entry ? entry.models.map((model) => model.id) : null };
}

const models = newModels();
if (legacy) {
	const before = await readFile(credentialFile);
	assert.equal(await refresh(models, false), "completed");
	const afterImport = await checkpoint();
	const model = models.getModels(id).find((model) => model.id === "legacy");
	assert.ok(models.getAllModels(id).every((model) => model.type !== "classifier"));
	if (scenario === "legacy-missing-cache") assert.equal(await refresh(models), "completed");
	console.log(JSON.stringify({
		after_import: afterImport.saved, base: model?.baseUrl.replace(gateway, "GATEWAY") ?? null,
		saved: (await checkpoint()).saved, live: live(models),
		credential_unchanged: before.equals(await readFile(credentialFile)),
	}));
} else {
	const cancel = new AbortController();
	const first = refresh(models, true, AbortSignal.any([deadline, cancel.signal]));
	let outcomes, before;
	if (scenario === "late-catalog") {
		await barrier("wait-catalog");
		const newer = newModels();
		const second = await refresh(newer);
		assert.deepEqual(live(newer), ["newer"]);
		before = await checkpoint();
		assert.deepEqual(before.saved, ["newer"]);
		await barrier("release-catalog");
		outcomes = [await first, second];
		assert.deepEqual(live(models), ["stale"]);
	} else {
		await barrier("wait-exchange");
		if (scenario === "cancel-response") {
			cancel.abort();
			const prior = await first;
			assert.equal(prior, "cancelled");
			assert.deepEqual(live(models), ["seed"]);
			before = await checkpoint();
			await barrier("release-exchange");
			await mutation;
			outcomes = [prior, await refresh(newModels())];
		} else {
			const entered = modificationStarted.promise;
			const parallel = scenario === "parallel-rotation";
			const second = refresh(parallel ? newModels() : models);
			await entered;
			if (!parallel) {
				// Supersession is local to the provider. The old outer call
				// completes without errors or a caller-aborted flag.
				assert.equal(await first, "completed");
				assert.deepEqual(live(models), ["seed"]);
			}
			before = await checkpoint();
			await barrier("release-exchange");
			outcomes = [await first, await second];
		}
		assert.deepEqual(before, { credential: "issued", saved: ["seed"] });
	}
	await tail;
	const restored = newModels({ read: async () => readSaved() });
	assert.equal(await refresh(restored, false), "completed");
	console.log(JSON.stringify({
		outcomes, checkpoint: before, final: await checkpoint(), restored: live(restored),
	}));
}
