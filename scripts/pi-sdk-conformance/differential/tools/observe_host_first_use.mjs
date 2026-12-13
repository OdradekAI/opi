import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { isMainThread, parentPort, Worker, workerData } from "node:worker_threads";

const pi = "@earendil-works/pi-ai";
const compat = "2026-08-03";
const timeout = 45_000;
const aws = { AWS_MAX_ATTEMPTS: "1", AWS_RETRY_MODE: "standard", AWS_EC2_METADATA_DISABLED: "true" };
const browserEnv = {
	CLOUDFLARE_CF_FETCH_ENABLED: "false", WRANGLER_SEND_METRICS: "false", WRANGLER_HIDE_BANNER: "true",
};

function run(program, args, cwd, env = {}) {
	const child = spawnSync(program, args, {
		cwd, encoding: "utf8", env: { ...process.env, ...env }, timeout,
	});
	if (child.error) throw child.error;
	assert.equal(child.status, 0, `${program}: ${child.stdout}\n${child.stderr}`);
	return child.stdout;
}

async function file(root, name, code) {
	const path = join(root, name);
	await writeFile(path, code, { flag: "wx" });
	return path;
}

async function prepare(root, tooling, bun) {
	const { build, version } = await import(pathToFileURL(join(tooling, "node_modules/esbuild/lib/main.js")));
	assert.equal(version, "0.28.2");
	assert.equal(run(bun, ["--revision"], root).trim(), "1.4.4+38afee6c8");
	const base = 'import { exercise } from "./host_first_use_cases.mjs";\n';
	const cli = 'console.log(JSON.stringify(await exercise(process.argv[2])));\n';
	const staticEntry = `
import { setBedrockProviderModule } from "${pi}/api/bedrock-converse-stream.lazy";
import { bedrockProviderModule } from "${pi}/bedrock-provider";
import { registerBunOAuthFlows } from "${pi}/bun-oauth";
setBedrockProviderModule(bedrockProviderModule);
registerBunOAuthFlows();
`;
	const splitImports = `
import { registerLazyBedrockProvider } from "${pi}/lazy-bedrock-provider";
import { registerLazyOAuthFlows } from "${pi}/lazy-oauth";
registerLazyBedrockProvider();
`;
	const worker = `export default { async fetch(_request, env) {
	return Response.json(await exercise(env.PEER, REGISTER));
} };`;
	const node = await file(root, "entry.mjs", base + cli);
	const bunEntry = await file(root, "static.mjs", base + staticEntry + cli);
	const standalone = join(root, process.platform === "win32" ? "first-use.exe" : "first-use");
	const bunMeta = join(root, "bun-meta.json");
	const bunBuild = ["build", bunEntry, "--compile", "--no-compile-autoload-dotenv",
		"--no-compile-autoload-bunfig", "--outfile", standalone, `--metafile=${bunMeta}`];
	const bunLog = run(bun, bunBuild, root);
	await file(root, "bun-build.log", bunLog);
	const embedded = Object.keys(JSON.parse(await readFile(bunMeta, "utf8")).inputs).map((name) => name.replaceAll("\\", "/"));
	assert.ok(embedded.some((name) => name.endsWith("/dist/api/bedrock-converse-stream.js")));
	assert.ok(embedded.some((name) => name.endsWith("/dist/auth/oauth/anthropic.js")));
	const splitSource = await file(root, "split.mjs", base + splitImports +
		"registerLazyOAuthFlows();\nexport { exercise };\n");
	const splitDir = join(root, "split");
	const split = await build({
		absWorkingDir: root, entryPoints: [splitSource], outdir: splitDir, splitting: true,
		outExtension: { ".js": ".mjs" }, platform: "node", bundle: true, format: "esm", metafile: true,
		banner: { js: 'import { createRequire } from "node:module"; const require = createRequire(import.meta.url);' },
		logLevel: "silent",
	});
	await file(root, "split-meta.json", JSON.stringify(split.metafile));
	for (const unit of ["api/anthropic-messages.js", "api/bedrock-converse-stream.js", "auth/oauth/anthropic.js"]) {
		assert.ok(Object.values(split.metafile.outputs).some((row) => row.entryPoint?.replaceAll("\\", "/").endsWith(`/dist/${unit}`)), unit);
	}
	const browserSource = await file(root, "browser.mjs", base + worker.replace("REGISTER", "undefined"));
	const browser = join(root, "worker-browser.mjs");
	const web = await build({
		entryPoints: [browserSource], outfile: browser, platform: "browser", bundle: true,
		conditions: ["workerd", "worker"], format: "esm", metafile: true, logLevel: "silent",
	});
	assert.ok(Object.keys(web.metafile.inputs).every((name) => !name.includes("@aws-sdk/")));
	await file(root, "browser-meta.json", JSON.stringify(web.metafile));
	await file(root, "worker-node.mjs", base + splitImports + worker.replace("REGISTER", "registerLazyOAuthFlows"));
	await file(root, "wrangler.json", JSON.stringify({
		name: "opi-first-use-fixture", main: "worker-node.mjs", compatibility_date: compat,
		compatibility_flags: ["nodejs_compat"], send_metrics: false,
	}));
	const wrangler = join(tooling, "node_modules/wrangler/bin/wrangler.js");
	const workerDir = join(root, "wrangler-output");
	const workerBuild = [wrangler, "deploy", "--dry-run", "--outdir", workerDir];
	const workerLog = run(process.execPath, workerBuild, root, {
		...browserEnv, WRANGLER_BUILD_PLATFORM: "node", WRANGLER_BUILD_CONDITIONS: "workerd,worker,node",
		WRANGLER_LOG_PATH: join(root, "wrangler-logs"),
	});
	await file(root, "wrangler-build.log", workerLog);
	const miniflare = join(tooling, "node_modules/miniflare/dist/src/index.js");
	const workerNode = join(workerDir, "worker-node.js");
	await readFile(workerNode); // Bind the actual dry-run output before launching workerd.
	const programs = { node, bun, standalone, split: join(splitDir, "split.mjs"), browser,
		workerNode, miniflare, bunBuild, workerBuild };
	await file(root, "programs.json", JSON.stringify(programs, null, 2));
}

async function runWorker(entry, peer) {
	const thread = new Worker(new URL(import.meta.url), { workerData: { entry, peer } });
	try {
		return await new Promise((resolve, reject) => {
			thread.once("message", resolve);
			thread.once("error", reject);
			thread.once("exit", (code) => reject(new Error(`worker exited before its trace (${code})`)));
		});
	} finally {
		await thread.terminate();
	}
}

async function runWorkerd(programs, root, peer, nodeCompat) {
	Object.assign(process.env, browserEnv);
	process.chdir(root);
	const entry = nodeCompat ? programs.workerNode : programs.browser;
	const { Miniflare, convertV4MiniflareOptions } = await import(pathToFileURL(programs.miniflare));
	const runtime = new Miniflare(convertV4MiniflareOptions({
		workers: [{
			name: "first-use-fixture", compatibilityDate: compat, compatibilityFlags: nodeCompat ? ["nodejs_compat"] : [],
			modules: [{ type: "ESModule", path: "worker.mjs", contents: await readFile(entry, "utf8") }],
			bindings: { PEER: peer, ...(nodeCompat ? aws : {}) },
			outboundService: async (request) => {
				const dest = new URL(request.url);
				assert.equal(dest.origin, peer);
				assert.equal(request.method, "POST");
				assert.ok(["/v1/messages", "/v1/oauth/token", "/model/fixture.model-1/converse-stream"].includes(dest.pathname), dest.href);
				const headers = new Headers(request.headers);
				for (const key of ["host", "connection", "content-length", "transfer-encoding"]) headers.delete(key);
				const response = await fetch(dest, { method: request.method, headers, body: await request.arrayBuffer(),
					redirect: "error", signal: AbortSignal.timeout(16_000) });
				return new Response(response.body, { status: response.status, headers: response.headers });
			},
		}],
	}));
	try {
		const response = await runtime.dispatchFetch("http://first-use-fixture/", { signal: AbortSignal.timeout(32000) });
		const body = await response.text();
		assert.ok(response.ok, body);
		return JSON.parse(body);
	} finally {
		await runtime.dispose();
	}
}

async function observe(mode, root, peer) {
	const endpoint = new URL(peer);
	assert.equal(endpoint.origin, peer);
	assert.equal(endpoint.protocol, "http:");
	assert.equal(endpoint.hostname, "127.0.0.1");
	const programs = JSON.parse(await readFile(join(root, "programs.json"), "utf8"));
	switch (mode) {
		case "node": return JSON.parse(run(process.execPath, [programs.node, peer], root, aws));
		case "bun": return JSON.parse(run(programs.bun, [programs.node, peer], root, aws));
		case "bun-standalone": return JSON.parse(run(programs.standalone, [peer], root, aws));
		case "node-worker": return runWorker(programs.split, peer);
		case "workerd-browser":
		case "workerd-node": return runWorkerd(programs, root, peer, mode === "workerd-node");
		default: throw new Error(`unknown host ${mode}`);
	}
}

if (!isMainThread) {
	Object.assign(process.env, aws);
	const { exercise } = await import(pathToFileURL(workerData.entry));
	parentPort.postMessage(await exercise(workerData.peer));
} else {
	const [mode, ...args] = process.argv.slice(2);
	if (mode === "prepare") {
		await prepare(...args);
	} else {
		const watchdog = setTimeout(() => { throw new Error(`host timed out: ${mode}`); }, timeout);
		try {
			console.log(JSON.stringify(await observe(mode, ...args)));
		} finally {
			clearTimeout(watchdog);
		}
	}
}
