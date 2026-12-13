import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createServer } from "node:net";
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
const radius = manifest.exports["./providers/*"].import.replace("*", "radius");
const { radiusProvider } = await import(pathToFileURL(join(ai, radius)).href);
const flow = radiusProvider({ gateway: peer }).auth.oauth;
const browser = globalThis.fetch;
const rows = [];
const pages = [];
let tokenResponse;
globalThis.fetch = async (input, opts) => {
	const url = new URL(input);
	assert.equal(url.origin, peer);
	assert.ok(["/v1/oauth", "/v1/oauth/token"].includes(url.pathname));
	const response = await browser(url, { ...opts, redirect: "error" });
	if (url.pathname === "/v1/oauth/token") tokenResponse = response.status;
	return response;
};

for (const code of ["rejected-radius-code", "accepted-radius-code"]) {
	tokenResponse = undefined;
	const signal = AbortSignal.timeout(5000);
	let page;
	const result = await flow.login({
		signal,
		async prompt(prompt) {
			assert.equal(prompt.type, "select");
			return "browser";
		},
		notify(notice) {
			if (notice.type !== "auth_url") return;
			const auth = new URL(notice.url);
			assert.equal(auth.origin, peer);
			assert.equal(auth.pathname, "/authorize");
			const callback = new URL(auth.searchParams.get("redirect_uri"));
			assert.equal(callback.href, "http://127.0.0.1:1456/oauth/callback");
			callback.searchParams.set("code", code);
			callback.searchParams.set("state", auth.searchParams.get("state"));
			// Work around the pinned Undici keep-alive race on rapid close/rebind.
			page = browser(callback, { signal, redirect: "error", headers: { connection: "close" } })
				.then(async (response) => {
					const held = tokenResponse !== undefined;
					const body = await response.text();
					assert.equal(response.headers.get("connection"), "close");
					assert.ok(!body.includes(code) && !body.includes("radius-access-1"));
					pages.push({ status: response.status, contentType: response.headers.get("content-type"),
						cacheControl: response.headers.get("cache-control"), body });
					return { status: response.status, held, success_page: body.includes("Signed in to Radius."),
						page_detail: body.includes("CANARY") };
				});
			void page.catch(() => {});
		},
	}).then((credential) => {
		assert.equal(credential.access === "radius-access-1", true);
		return { outcome: "ok", error_detail: false };
	}, (error) => ({ outcome: "rejected", error_detail: error.message.includes("CANARY") }));
	assert.ok(page, "the callback URL was presented");
	rows.push({ ...result, ...await page });
}
const rebound = createServer();
await new Promise((resolve, reject) => {
	rebound.once("error", reject);
	rebound.listen(1456, "127.0.0.1", resolve);
});
await new Promise((resolve, reject) => rebound.close((error) => error ? reject(error) : resolve()));
console.log(JSON.stringify({ outcomes: rows, pages }));
