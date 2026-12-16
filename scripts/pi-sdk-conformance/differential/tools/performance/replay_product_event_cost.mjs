// Count bytes and observe delivery at the two actual non-interactive CLI entry points.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { encodeArgumentFrame, interleavedResponses } from "../tool_arguments_q05_frames.mjs";
import { responseFrames } from "../wire_q05_frames.mjs";

const [pi, rust, dest, repeat = "3"] = process.argv.slice(2).map((value, index) => index < 3 ? resolve(value) : value);
const digest = (data) => createHash("sha256").update(data).digest("hex");
const model = "gpt-4o";
const route = { family: "responses", model };
const key = "product-event-fixture";
const prompt = "record the fixture";
const width = 1024;
const split = (text) => text.match(new RegExp(`[\\s\\S]{1,${width}}`, "g"));
const elapsed = (started) => Number(process.hrtime.bigint() - started);
const results = [];
await mkdir(dest);
await writeFile(join(dest, "identity.json"), JSON.stringify({ pi, rust, model, width,
  piSha256: digest(await readFile(pi)), rustSha256: digest(await readFile(rust)) }, null, 2));

for (let round = 0; round < Number(repeat); round++) {
  for (const size of [25_000, 250_000]) {
    const raw = 'plain "fixture" with \\ escapes.\n'.repeat(Math.ceil(size / 20)).slice(0, size);
    const functionText = JSON.stringify({ path: "memory", content: raw });
    const parts = split(raw);
    const functionParts = split(functionText);
    const mixed = interleavedResponses(route, functionParts, parts, true)
      .map(frame => encodeArgumentFrame(route, frame)).join("");
    const text = responseFrames(route, parts, "text").body;
    const tail = responseFrames(route, ["received"], "text", { responseId: "second" }).body;
    for (const workload of ["text", "tools"]) {
      const modes = round % 2 === 0 ? ["pi-json", "rust-json", "rust-compact"] : ["rust-compact", "rust-json", "pi-json"];
      for (const mode of modes) {
        const isPi = mode === "pi-json";
        const work = join(dest, `${round + 1}-${size}-${workload}-${mode}`);
        await mkdir(work);
        const home = join(work, "home");
        await mkdir(home);
        const peer = createServer(async (request, response) => {
          try {
            assert.equal(request.method, "POST");
            assert.match(request.url, /^\/openai\/v1\/responses(?:\?api-version=v1)?$/);
            assert.equal(request.headers["api-key"], key);
            const body = [];
            for await (const bytes of request) body.push(bytes);
            const parsed = JSON.parse(Buffer.concat(body));
            assert.equal(parsed.model, model);
            assert.ok(!parsed.tools?.length, "no fixture tool is authorized in the CLI");
            const count = requests.push({ path: request.url, model: parsed.model });
            assert.ok(count <= (workload === "tools" ? 2 : 1));
            if (count === 1) wireStart = process.hrtime.bigint();
            response.writeHead(200, { "content-type": "text/event-stream", connection: "close" })
              .end(count === 2 ? tail : workload === "text" ? text : mixed);
          } catch (error) {
            peerError = error;
            response.destroy();
          }
        });
        const requests = [];
        let wireStart, peerError;
        peer.listen(0, "127.0.0.1");
        await once(peer, "listening");
        const origin = `http://127.0.0.1:${peer.address().port}`;
        const config = join(work, "config.toml");
        await writeFile(config, `[providers.azure]\nendpoint = "${origin}/openai/v1"\napi_version = "v1"\n`);
        const env = { ...process.env, HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home, XDG_CONFIG_HOME: home,
          PI_CODING_AGENT_DIR: join(home, "pi"), OPI_SESSIONS_DIR: join(home, "sessions"),
          PI_TELEMETRY: "0", PI_SKIP_VERSION_CHECK: "1", AZURE_OPENAI_BASE_URL: origin + "/openai/v1", AZURE_OPENAI_API_KEY: key,
          HTTP_PROXY: "http://127.0.0.1:1", HTTPS_PROXY: "http://127.0.0.1:1", ALL_PROXY: "http://127.0.0.1:1",
          http_proxy: "http://127.0.0.1:1", https_proxy: "http://127.0.0.1:1", all_proxy: "http://127.0.0.1:1",
          NO_PROXY: "127.0.0.1", no_proxy: "127.0.0.1" };
        const argv = isPi ? [pi, "--mode", "json", "--provider", "azure", "--model", model,
          "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes", "--no-context-files", "--no-mcp",
          "--no-tools", "--no-session", "--thinking", "off", prompt]
          : [rust, "--config", config, "--model", `azure:${model}`, "--no-trust", "--no-tools", "--json",
            ...(mode === "rust-compact" ? ["--json-compact"] : []), prompt];
        const startup = process.hrtime.bigint();
        const child = spawn(argv[0], argv.slice(1), { env, cwd: work, stdio: ["ignore", "pipe", "pipe"], timeout: 60_000 });
        const done = once(child, "close");
        let stderr = "";
        child.stderr.setEncoding("utf8").on("data", value => { stderr += value; });
        const output = createHash("sha256");
        let stdoutBytes = 0;
        child.stdout.on("data", value => { output.update(value); stdoutBytes += value.length; });
        const events = createInterface({ input: child.stdout, crlfDelay: Infinity });
        const updates = [];
        const messages = [];
        const startupEvents = [];
        let lines = 0;
        try {
          for await (const line of events) {
            const row = JSON.parse(line);
            lines++;
            if (!wireStart && startupEvents.length < 8) startupEvents.push(row);
            const event = row.type === "Agent" ? row.event : row;
            if (["MessageUpdate", "message_update"].includes(event.type)) {
              const inner = event.assistant_event ?? event.assistantMessageEvent;
              updates.push({ type: inner.type, index: inner.content_index ?? inner.contentIndex, bytes: Buffer.byteLength(line),
                ns: elapsed(wireStart), delta: inner.delta ?? null });
            }
            if (["MessageEnd", "message_end"].includes(event.type) && event.message.role === "assistant") {
              const message = event.message;
              messages.push({ stop: message.stopReason ?? message.stop_reason,
                text: message.content.filter(block => block.type === "text").map(block => block.text).join(""),
                tools: message.content.filter(block => ["toolCall", "tool_call"].includes(block.type))
                  .map(block => (block.tool_call ?? block).name) });
            }
          }
          const [exit, signal] = await done;
          const row = { round: round + 1, size, workload, mode, argv, requests,
            exit, signal, lines, stdoutBytes, stdoutSha256: output.digest("hex"),
            wallNs: elapsed(startup), wireNs: wireStart && elapsed(wireStart), updates, messages, startupEvents };
          await writeFile(join(work, "observation.json"), JSON.stringify(row));
          await writeFile(join(work, "stderr.txt"), stderr);
          if (peerError) throw peerError;
          assert.equal(exit, 0, stderr);
          assert.ok(requests.length > 0);
          if (workload === "text") {
            assert.equal(updates.filter(update => update.type === "text_delta").map(update => update.delta).join(""), raw);
            assert.equal(messages.at(-1).text, raw);
          } else {
            assert.deepEqual(messages[0].tools, ["write", "write_grammar"]);
            const emitted = updates.filter(update => ["toolcall_delta", "tool_call_delta"].includes(update.type));
            assert.equal(emitted.length, functionParts.length + parts.length + 1);
          }
          results.push({ ...row, messages: messages.map(({ text, ...rest }) => ({ ...rest, textDigest: digest(text) })),
            updates: updates.length, toolDeltas: updates.filter(update => /tool_?call_delta/.test(update.type)).length,
            updateBytes: updates.reduce((total, update) => total + update.bytes, 0) });
          console.log(`${round + 1} ${size} ${workload} ${mode}: ${updates.length} updates, ${stdoutBytes} bytes`);
        } finally {
          if (child.exitCode === null && child.signalCode === null) child.kill();
          events.close();
          peer.closeAllConnections();
          await new Promise(resolve => peer.close(resolve));
        }
      }
    }
  }
}
await writeFile(join(dest, "result.json"), JSON.stringify(results, null, 2));
