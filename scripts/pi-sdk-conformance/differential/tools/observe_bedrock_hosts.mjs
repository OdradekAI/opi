import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isMainThread, parentPort, Worker, workerData } from "node:worker_threads";

const fixture = new URL("./bedrock_host_cases.mjs", import.meta.url);
const piPackage = "@earendil-works/pi-ai";
const limit = 30_000;
const isolatedEnvironment = Object.fromEntries(
	["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR", "TZ"].filter((key) => key in process.env)
		.map((key) => [key, process.env[key]]),
);

function run(program, args, cwd, env = {}) {
	const child = spawnSync(program, args, { cwd, env: { ...isolatedEnvironment, ...env }, encoding: "utf8", timeout: limit });
	if (child.error) throw child.error;
	assert.equal(child.status, 0, `${program}: ${child.stderr}`);
	return child.stdout;
}

function abspathImport(ai, manifest, specifier) {
	const entry = specifier === piPackage ? "." : `.${specifier.slice(piPackage.length)}`;
	let resolved = manifest.exports[entry]?.import;
	if (!resolved) {
		const i = entry.lastIndexOf("/");
		resolved = manifest.exports[`${entry.slice(0, i)}/*`].import.replace("*", entry.slice(i + 1));
	}
	return pathToFileURL(join(ai, resolved)).href;
}

async function buildWorkerdNode(tooling, scratch, source) {
	const wrangler = join(tooling, "node_modules/wrangler/bin/wrangler.js");
	assert.equal(JSON.parse(await readFile(join(tooling, "node_modules/wrangler/package.json"), "utf8")).version, "4.155.0");
	const worker = join(scratch, "workerd-node");
	await mkdir(worker);
	await writeFile(join(worker, "index.mjs"), source + "\n", { flag: "wx" });
	await writeFile(join(worker, "wrangler.json"), JSON.stringify({
		name: "opi-bedrock-worker-fixture", main: "index.mjs", compatibility_date: "2026-08-03",
		compatibility_flags: ["nodejs_compat"], send_metrics: false,
	}) + "\n", { flag: "wx" });
	const entries = {};
	for (const profile of ["browser", "node"]) {
		const env = {
			HOME: worker, USERPROFILE: worker, WRANGLER_LOG_PATH: join(worker, "logs"),
			WRANGLER_HIDE_BANNER: "true", WRANGLER_SEND_METRICS: "false", CLOUDFLARE_CF_FETCH_ENABLED: "false",
			...(profile === "node" ? { WRANGLER_BUILD_PLATFORM: "node", WRANGLER_BUILD_CONDITIONS: "workerd,worker,node" } : {}),
		};
		const outdir = join(worker, profile);
		const command = [process.execPath, wrangler, "deploy", "--dry-run", "--outdir", outdir];
		const log = run(command[0], command.slice(1), worker, env);
		await writeFile(join(worker, `${profile}-build.log`), log, { flag: "wx" });
		const bundle = join(outdir, "index.js");
		let code = await readFile(bundle, "utf8");
		// Observe the generated module initializer without editing any published input or loader.
		for (const [label, path] of [
			["bedrock", "api/bedrock-converse-stream"], ["anthropic", "auth/oauth/anthropic"], ["radius", "auth/oauth/radius"],
		]) {
			const header = new RegExp(`(/dist/${path}\\.js"\\(\\) \\{)`, "g");
			assert.equal([...code.matchAll(header)].length, 1, `one generated initializer for ${path}`);
			code = code.replace(header, `$1\n    (globalThis.opiFixtureLoads ??= []).push("${label}");`);
		}
		const script = join(outdir, "observe.mjs");
		await writeFile(script, code, { flag: "wx" });
		entries[profile] = { command, env, bundle, script };
	}
	return entries;
}

async function prepare(snapshot, tooling, bun, scratch, workerMode) {
	assert.equal(basename(snapshot), "pi-1.6.1");
	const install = dirname(snapshot);
	const ai = join(install, "node_modules", piPackage);
	const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
	assert.equal(manifest.version, "1.6.1");
	const esbuild = join(tooling, "node_modules/esbuild/lib/main.js");
	const miniflare = join(tooling, "node_modules/miniflare/dist/src/index.js");
	const { build, version } = await import(pathToFileURL(esbuild).href);
	assert.equal(version, "0.28.2");
	assert.equal(JSON.parse(await readFile(join(tooling, "node_modules/miniflare/package.json"))).version, "5.20261023.2-beta");
	assert.equal(JSON.parse(await readFile(join(tooling, "node_modules/workerd/package.json"))).version, "1.20261023.1");
	await mkdir(scratch, { recursive: true });
	assert.equal(run(bun, ["--revision"], scratch).trim(), "1.4.4+38afee6c8");
	const source = await readFile(fixture, "utf8");
	const materialize = (entry, bunFile = false) => entry.replace(/"(@earendil-works\/pi-ai[^"\s]*)"/g,
		(_, specifier) => {
			const url = abspathImport(ai, manifest, specifier);
			return JSON.stringify(bunFile ? fileURLToPath(url).replaceAll("\\", "/") : url);
		});
	const staticSetup = (oauth) => `
import { setBedrockProviderLoader, setBedrockProviderModule } from "${piPackage}/api/bedrock-converse-stream.lazy";
import { bedrockProviderModule } from "${piPackage}/bedrock-provider";
${oauth ? `import { registerBunOAuthFlows } from "${piPackage}/bun-oauth";` : ""}
Object.assign(process.env, { AWS_MAX_ATTEMPTS: "1", AWS_RETRY_MODE: "standard", AWS_EC2_METADATA_DISABLED: "true" });
const calls = { oldLoader: 0, stream: 0, streamSimple: 0 };
setBedrockProviderLoader(() => { calls.oldLoader++; throw new Error("stale loader must not run"); });
const trace = await exerciseHost(process.argv[2], {
	register() {
		${oauth ? "registerBunOAuthFlows();" : ""}
		setBedrockProviderModule({
			stream(...args) { calls.stream++; return bedrockProviderModule.stream(...args); },
			streamSimple(...args) { calls.streamSimple++; return bedrockProviderModule.streamSimple(...args); },
		});
	},
	loads() { return { ...calls }; },
});
console.log(JSON.stringify(trace));
`;
	const nodeEntry = join(scratch, "node-static.mjs");
	await writeFile(nodeEntry, materialize(source + staticSetup(false)), { flag: "wx" });
	const bunEntry = join(scratch, "bun-entry.mjs");
	const bunProgram = join(scratch, process.platform === "win32" ? "bedrock-static.exe" : "bedrock-static");
	await writeFile(bunEntry, materialize(source + staticSetup(true), true), { flag: "wx" });
	const bunMetadata = join(scratch, "bun-metafile.json");
	const bunBuild = ["build", bunEntry, "--compile", "--no-compile-autoload-dotenv", "--no-compile-autoload-bunfig",
		"--outfile", bunProgram, `--metafile=${bunMetadata}`];
	run(bun, bunBuild, scratch);
	const bunInputs = Object.keys(JSON.parse(await readFile(bunMetadata, "utf8")).inputs).map((file) => file.replaceAll("\\", "/"));
	assert.ok(bunInputs.some((file) => file.endsWith("/dist/api/bedrock-converse-stream.js")));
	assert.ok(bunInputs.some((file) => file.includes("@aws-sdk/client-bedrock-runtime/")));
	assert.equal(bunInputs.filter((file) => /\/auth\/oauth\/(anthropic|openai-codex|openai-chatgpt|github-copilot|openrouter|kimi-coding|meta|xai|radius)\.js$/.test(file)).length, 9);

	const split = await build({
		stdin: { contents: source + `
import { registerLazyBedrockProvider } from "${piPackage}/lazy-bedrock-provider";
import { registerLazyOAuthFlows } from "${piPackage}/lazy-oauth";
export const exercise = (peer, loads) => exerciseHost(peer, {
	register() { registerLazyBedrockProvider(); registerLazyOAuthFlows(); }, loads,
});`, sourcefile: "split-entry.js", resolveDir: install },
		bundle: true, platform: "node", format: "esm", splitting: true, metafile: true,
		outdir: join(scratch, "split"), outExtension: { ".js": ".mjs" },
		banner: { js: 'import { createRequire } from "node:module"; const require = createRequire(import.meta.url);' },
		logLevel: "silent",
	});
	await writeFile(join(scratch, "split-metafile.json"), JSON.stringify(split.metafile) + "\n", { flag: "wx" });
	const outputs = Object.entries(split.metafile.outputs);
	const splitEntry = outputs.find(([, output]) => output.entryPoint === "split-entry.js")?.[0] ??
		outputs.find(([file]) => basename(file) === "stdin.mjs" || basename(file) === "split-entry.mjs")?.[0];
	assert.ok(splitEntry, "split worker entry");
	const chunkFiles = {};
	for (const [file, output] of outputs) {
		const module = output.entryPoint?.replaceAll("\\", "/").match(/\/dist\/(?:api\/(bedrock-converse-stream)|auth\/oauth\/(anthropic|openai-codex|openai-chatgpt|github-copilot|openrouter|kimi-coding|meta|xai|radius))\.js$/);
		if (module) chunkFiles[basename(file)] = module[1] ?? module[2];
	}
	assert.equal(Object.keys(chunkFiles).length, 10, "chunks for Bedrock and nine OAuth flows");
	const worker = await build({
		stdin: { contents: source + `
export default { async fetch(_request, { PEER }) {
	return Response.json(await exerciseHost(PEER, { register() {}, loads() { return []; }, supported: false }));
} };`, sourcefile: "workerd-entry.js", resolveDir: install },
		bundle: true, platform: "browser", format: "esm", conditions: ["workerd", "worker"],
		logLevel: "silent", write: false, metafile: true,
	});
	const workerInputs = Object.keys(worker.metafile.inputs).map((file) => file.replaceAll("\\", "/"));
	assert.ok(workerInputs.some((file) => file.endsWith("/dist/api/bedrock-converse-stream.lazy.js")));
	assert.ok(workerInputs.every((file) => !file.includes("@aws-sdk/") && !file.endsWith("/bedrock-converse-stream.js") &&
		!/\/auth\/oauth\/(anthropic|openai-codex|openai-chatgpt|github-copilot|openrouter|kimi-coding|meta|xai|radius)\.js$/.test(file)),
	"browser-target bundle excludes Node-only provider implementations");
	const workerEntry = join(scratch, "workerd.mjs");
	await writeFile(workerEntry, worker.outputFiles[0].text, { flag: "wx" });
	await writeFile(join(scratch, "workerd-metafile.json"), JSON.stringify(worker.metafile) + "\n", { flag: "wx" });
	const workerdNode = workerMode === "node-compat" ? await buildWorkerdNode(tooling, scratch, materialize(source + "\n" +
		await readFile(new URL("./radius_lazy_cases.mjs", import.meta.url), "utf8") + "\n" +
		await readFile(new URL("./workerd_node_entry.mjs", import.meta.url), "utf8"), true)) : undefined;
	const prepared = { nodeEntry, bunProgram, splitEntry: resolve(splitEntry), chunkFiles, workerEntry, miniflare, bunBuild, workerdNode };
	await writeFile(join(scratch, "programs.json"), JSON.stringify(prepared, null, 2) + "\n", { flag: "wx" });
}

async function runSplitWorker({ peer, entry, chunks }) {
	Object.assign(process.env, { AWS_MAX_ATTEMPTS: "1", AWS_RETRY_MODE: "standard", AWS_EC2_METADATA_DISABLED: "true" });
	const loaded = [];
	const hooks = registerHooks({ load(url, context, next) {
		const module = chunks[basename(new URL(url).pathname)];
		if (module) loaded.push(module);
		return next(url, context);
	} });
	try {
		const { exercise } = await import(pathToFileURL(entry).href);
		return await exercise(peer, () => [...loaded]);
	} finally {
		hooks.deregister();
	}
}

const routes = new Map([
	["/fixture/registered", "GET"], ["/fixture/reached/bedrock", "GET"], ["/fixture/reached/discovery", "GET"],
	["/model/fixture.model-1/converse-stream", "POST"], ["/v1/oauth", "GET"],
	["/v1/oauth/device", "POST"], ["/v1/oauth/token", "POST"],
]);

async function serveWorkerd(program, host, scratch, peer) {
	// Request.cf and Wrangler's update/metrics calls are disabled in the fixture.
	process.env.CLOUDFLARE_CF_FETCH_ENABLED = "false";
	process.chdir(scratch);
	const node = host !== "workerd";
	const profile = host === "workerd-node" ? "node" : host === "workerd-node-browser" ? "browser" : undefined;
	const entry = profile ? program.workerdNode[profile].script : program.workerEntry;
	const { Miniflare, convertV4MiniflareOptions } = await import(pathToFileURL(program.miniflare).href);
	const runtime = new Miniflare(convertV4MiniflareOptions({
		workers: [{ name: "bedrock-worker-fixture", compatibilityDate: "2026-08-03",
			compatibilityFlags: node ? ["nodejs_compat"] : [],
			modules: [{ type: "ESModule", path: "worker.mjs", contents: await readFile(entry, "utf8") }],
			bindings: { PEER: peer, ...(profile ? { BUILD_PROFILE: profile, AWS_MAX_ATTEMPTS: "1",
				AWS_RETRY_MODE: "standard", AWS_EC2_METADATA_DISABLED: "true" } : {}) },
			outboundService: async (request) => {
				const destination = new URL(request.url);
				assert.equal(destination.origin, peer);
				assert.equal(destination.search, "");
				if (!profile) assert.equal(destination.pathname, "/fixture/registered");
				assert.equal(request.method, routes.get(destination.pathname));
				const headers = new Headers(request.headers);
				for (const name of ["host", "connection", "content-length", "transfer-encoding"]) headers.delete(name);
				const response = await fetch(destination, { method: request.method, headers,
					body: request.method === "POST" ? await request.arrayBuffer() : undefined,
					redirect: "error", signal: AbortSignal.timeout(5000) });
				return new Response(response.body, { status: response.status, headers: response.headers });
			},
		}],
	}));
	try {
		const response = await runtime.dispatchFetch("http://bedrock-fixture/", { signal: AbortSignal.timeout(12000) });
		const body = await response.text();
		assert.ok(response.ok, body);
		return JSON.parse(body);
	} finally {
		await runtime.dispose();
	}
}

async function observe(host, scratch, peer) {
	const origin = new URL(peer);
	assert.equal(origin.hostname, "127.0.0.1");
	assert.equal(origin.protocol, "http:");
	assert.equal(origin.origin, peer);
	const program = JSON.parse(await readFile(join(scratch, "programs.json"), "utf8"));
	switch (host) {
		case "node-static": return JSON.parse(run(process.execPath, [program.nodeEntry, peer], scratch));
		case "bun-standalone": return JSON.parse(run(program.bunProgram, [peer], scratch));
		case "node-worker": {
			const worker = new Worker(new URL(import.meta.url), {
				workerData: { peer, entry: program.splitEntry, chunks: program.chunkFiles },
			});
			return await new Promise((resolve, reject) => {
				worker.once("message", resolve);
				worker.once("error", reject);
				worker.once("exit", (exit) => reject(new Error(`Worker exited without observation: ${exit}`)));
			});
		}
		case "workerd":
		case "workerd-node-opaque":
		case "workerd-node-browser":
		case "workerd-node": return serveWorkerd(program, host, scratch, peer);
		default: throw new Error(`unknown host ${host}`);
	}
}

if (!isMainThread) {
	parentPort.postMessage(await runSplitWorker(workerData));
} else {
	const [mode, ...args] = process.argv.slice(2);
	if (mode === "prepare") {
		await prepare(...args);
	} else {
		const watchdog = setTimeout(() => { throw new Error(`Host did not finish: ${mode}`); }, limit);
		try {
			console.log(JSON.stringify(await observe(mode, ...args)));
		} finally {
			clearTimeout(watchdog);
		}
	}
}
