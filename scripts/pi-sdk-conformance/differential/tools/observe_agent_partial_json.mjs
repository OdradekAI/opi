import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";
import { encodeArgumentFrame, interleavedResponses, toolArgumentFrames } from "./tool_arguments_q05_frames.mjs";
import { responseFrames } from "./wire_q05_frames.mjs";

const kind = (name) => name.replace("toolcall", "tool_call");
const stop = (reason) => reason === "toolUse" ? "tool_use" : reason;
const tool = (block) => [block.id, block.name, structuredClone(block.arguments), Boolean(block.argumentsError), null];
const assistant = (message) => ({ stop: stop(message.stopReason), model: message.model, provider: message.provider,
  calls: message.content.filter((block) => block.type === "toolCall").map(tool),
  text: message.content.filter((block) => block.type === "text").map((block) => block.text).join("") });
const message = (msg) => {
  if (msg.role === "assistant") return ["assistant", assistant(msg)];
  if (msg.role === "toolResult") return ["result", msg.toolCallId, msg.isError, msg.content.map((block) => block.text).join("")];
  if (msg.role === "user") return ["user", typeof msg.content === "string" ? msg.content : msg.content.map((block) => block.text).join("")];
  if (msg.role === "system") return ["system", msg.toolsAdded?.map((entry) => entry.name) ?? []];
  return [msg.role];
};

function argumentReply(test) {
  const { route, mode, parts, invalid, final } = test;
  const raw = parts.join("");
  const finalText = test.forceDone ?? (test.doneOnly ? JSON.stringify(final) : raw);
  const frames = test.interleave ? interleavedResponses(route, test.interleave.first, test.interleave.second, test.eventCost) : toolArgumentFrames(route, parts, route.family === "pi"
    ? { arguments: final, ...(invalid && { argumentsError: "invalid fixture argument object" }) }
    : finalText);
  const names = (frame) => frame?.type ?? (Array.isArray(frame) ? frame[0] : "");
  const isToolEnd = (frame) => ["response.output_item.done", "toolcall_end"].includes(names(frame))
    || (names(frame) === "content_block_stop" && frame.index === 0)
    || (names(frame) === "contentBlockStop" && frame[1].contentBlockIndex === 1);
  const isFinal = (frame) => frame === "[DONE]" || frame.choices?.[0]?.finish_reason
    || ["done", "message_delta", "message_stop", "response.completed", "messageStop"].includes(names(frame));
  let outgoing = frames.filter((frame) => {
    if (test.doneOnly && names(frame) === "response.output_item.added") return false;
    if (names(frame) === "response.function_call_arguments.done") return Boolean(test.forceDone) || mode === "closed";
    if (["cancel", "missing-close", "length-open", "terminal-backfill", "eof-open", "transport-loss"].includes(mode) && isToolEnd(frame)) return false;
    if (["eof", "eof-open", "transport-loss", "cancel"].includes(mode) && isFinal(frame)) return false;
    return true;
  });
  if (test.forceDone) {
    const end = outgoing.find(isToolEnd);
    if (test.placeholder) end.item.arguments = "";
    else delete end.item.arguments;
  }
  if (test.conflictEnd) {
    const end = outgoing.find(isToolEnd);
    Object.assign(end.item, { id: "fc_wrong", call_id: "call_wrong", name: "wrong_tool" });
  }
  if (test.mixedEnd) {
    const end = outgoing.find(isToolEnd);
    end.item = { ...end.item, type: "custom_tool_call", input: "unrelated payload" };
    delete end.item.arguments;
  }
  if (test.ignoredEnd) delete outgoing.find(isToolEnd).output_index;
  if (test.ignoredFrames) {
    const index = outgoing.findIndex(isToolEnd);
    outgoing.splice(index, 0,
      { type: "response.function_call_arguments.delta", item_id: "fc_1", delta: "unindexed" },
      { type: "response.function_call_arguments.done", item_id: "fc_1", arguments: '{"path":"wrong"}' });
    delete outgoing.find(isToolEnd).item.arguments;
  }
  if (test.late) {
    const index = outgoing.findIndex(isToolEnd) + 1;
    outgoing.splice(index, 0,
      { type: "response.function_call_arguments.delta", output_index: 0, item_id: "fc_1", delta: "late" },
      { type: "response.function_call_arguments.done", output_index: 0, item_id: "fc_1", arguments: "{}" });
  }
  if (mode === "terminal-backfill") {
    outgoing.at(-1).response.output = [{ type: "function_call", id: test.backfillConflict ? "fc_wrong" : "fc_1",
      call_id: "call_1", name: "write", arguments: raw, status: test.backfillStatus ?? "completed" }];
  }
  if (mode.startsWith("length")) for (const frame of outgoing) {
    if (frame.choices?.[0]?.finish_reason) frame.choices[0].finish_reason = "length";
    if (frame.type === "message_delta") frame.delta.stop_reason = "max_tokens";
    if (frame.type === "done") frame.reason = "length";
    if (frame.type === "response.completed") {
      frame.type = "response.incomplete";
      frame.response.status = "incomplete";
      frame.response.incomplete_details = { reason: "max_output_tokens" };
    }
    if (Array.isArray(frame) && frame[0] === "messageStop") frame[1].stopReason = "max_tokens";
  }
  const deltaFrames = outgoing.filter((frame) =>
    (frame.choices?.[0]?.delta?.tool_calls?.[0]?.function?.arguments
      && frame.choices[0].delta.tool_calls[0].function.arguments !== "late")
    || (names(frame) === "toolcall_delta" && frame.delta)
    || (names(frame) === "response.function_call_arguments.delta" && frame.output_index !== undefined && frame.delta && frame.delta !== "late")
    || (frame.delta?.partial_json ?? (frame[1]?.delta?.toolUse?.input)));
  return outgoing.map((frame) => ({ frame, bytes: encodeArgumentFrame(route, frame), checkpoint: deltaFrames.indexOf(frame) + 1 }));
}

async function pair(snapshot, rust, input, fixture) {
  const byId = new Map(fixture.cases.map((test) => [test.id, test]));
  let requests, barriers;
  function capture(test, request, bytes) {
    const row = requests[test.id] ??= { wire: [], closed: 0, acknowledged: [] };
    const headers = Object.fromEntries(["authorization", "x-api-key", "x-amz-security-token", "anthropic-version",
      ...(test.eventCost ? ["api-key", "chatgpt-account-id", "content-encoding"] : [])]
      .filter((name) => request.headers[name]).map((name) => [name, request.headers[name]]));
    row.wire.push({ method: request.method, path: request.url.slice(test.id.length + 1), headers,
      body: JSON.parse(headers["content-encoding"] === "zstd" ? zstdDecompressSync(bytes) : bytes) });
    return row;
  }
  const peer = createServer(async (request, response) => {
    try {
      const [, prefix, id, n] = request.url.split("/");
      if (prefix === "ack") {
        const key = id + "/" + n;
        assert.ok(barriers.has(key), key);
        requests[id].acknowledged.push(Number(n));
        barriers.get(key).resolve();
        barriers.delete(key);
        response.writeHead(204, { connection: "close" }).end();
        return;
      }
      const test = byId.get(prefix);
      assert.ok(test?.route, request.url);
      assert.equal(request.method, "POST");
      assert.notEqual(test.route.transport, "websocket", "unexpected SSE fallback");
      const buffers = [];
      for await (const buffer of request) buffers.push(buffer);
      const row = capture(test, request, Buffer.concat(buffers));
      if (row.wire.length === 2) {
        const replyRoute = test.route.family === "mistral" ? { ...test.route, family: "chat" } : test.route;
        const { body, contentType, headers } = responseFrames(replyRoute, ["received"], "text", { responseId: "second" });
        response.writeHead(200, { "content-type": contentType, ...headers, connection: "close" }).end(body);
        return;
      }
      assert.equal(row.wire.length, 1);
      const closed = once(response, "close");
      const mime = test.route.family === "bedrock" ? "application/vnd.amazon.eventstream" : "text/event-stream";
      const frames = argumentReply(test);
      const replyHeaders = { "content-type": mime, "x-amzn-requestid": "json-fixture", connection: "close" };
      if (test.mode === "transport-loss") {
        // Declare unread body bytes so disconnect is an HTTP transport error,
        // even on clients that accept a close-delimited body reaching EOF.
        replyHeaders["content-length"] = frames.reduce((bytes, frame) => bytes + Buffer.byteLength(frame.bytes), 1);
      }
      response.writeHead(200, replyHeaders);
      const checkpoints = test.checkpoints.filter((index) => index <= frames.filter((f) => f.checkpoint).length);
      for (const frame of frames) {
        const wait = checkpoints.includes(frame.checkpoint);
        const barrier = wait && Promise.withResolvers();
        if (barrier) barriers.set(test.id + "/" + frame.checkpoint, barrier);
        response.write(frame.bytes);
        if (barrier) {
          const sent = await Promise.race([barrier.promise.then(() => true), closed.then(() => false)]);
          if (!sent) break;
        }
      }
      if (test.mode === "cancel") {
        await closed;
        row.closed++;
      } else if (test.mode === "transport-loss") {
        response.destroy();
        await closed;
        row.closed++;
      } else {
        response.end();
      }
    } catch (error) {
      console.error(error);
      response.destroy();
      process.exitCode = 1;
    }
  });
  let webSockets;
  if (fixture.cases.some(test => test.route?.transport === "websocket")) {
    const dependency = pathToFileURL(join(dirname(snapshot), "node_modules/ws/wrapper.mjs"));
    const { WebSocketServer } = await import(dependency.href);
    webSockets = new WebSocketServer({ noServer: true });
    peer.on("upgrade", (request, socket, head) => {
      const test = byId.get(request.url.split("/")[1]);
      assert.equal(test?.route.transport, "websocket");
      webSockets.handleUpgrade(request, socket, head, ws => {
        ws.on("message", bytes => {
          try {
            const row = capture(test, request, bytes);
            assert.equal(row.wire.at(-1).body.type, "response.create");
            assert.ok(row.wire.length <= 2);
            const frames = row.wire.length === 1 ? argumentReply(test).map(row => JSON.stringify(row.frame))
              : responseFrames(test.route, ["received"], "text", { responseId: "second" }).ws;
            for (const frame of frames) ws.send(frame);
          } catch (error) {
            console.error(error);
            process.exitCode = 1;
            ws.terminate();
          }
        });
      });
    });
  }
  peer.listen(0, "127.0.0.1");
  await once(peer, "listening");
  const origin = "http://127.0.0.1:" + peer.address().port;
  try {
    const output = {};
    for (const [side, command, args] of [
      ["pi", process.execPath, ["--experimental-import-meta-resolve", process.argv[1], "--observe", snapshot, input, origin]],
      ["rust", rust, [input, origin]],
    ]) {
      requests = {};
      barriers = new Map();
      const child = spawn(command, args, { stdio: ["ignore", "pipe", "inherit"] });
      const done = once(child, "exit");
      const chunks = [];
      try {
        for await (const chunk of child.stdout) chunks.push(chunk);
        assert.equal((await done)[0], 0, side);
      } finally {
        if (child.exitCode === null) child.kill();
      }
      peer.closeIdleConnections();
      // Check disconnect observability independently of the consumer's terminal.
      const until = Date.now() + 3000;
      const cancels = fixture.cases.filter((t) => t.route && ["cancel", "transport-loss"].includes(t.mode));
      while (cancels.some((t) => requests[t.id]?.closed !== 1) && Date.now() < until) {
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      assert.equal(barriers.size, 0, side + " unreleased checkpoint");
      output[side] = { rows: JSON.parse(Buffer.concat(chunks)), requests };
    }
    process.stdout.write(JSON.stringify(output));
  } finally {
    if (webSockets) {
      for (const client of webSockets.clients) client.terminate();
      webSockets.close();
    }
    peer.closeAllConnections();
    peer.close();
  }
}

async function observe(snapshot, input, origin) {
  const root = pathToFileURL(join(dirname(snapshot), "package.json")).href;
  const load = (name) => import(import.meta.resolve("@earendil-works/" + name, root));
  const [ai, { Agent }, fauxApi] = await Promise.all([load("pi-ai"), load("pi-agent-core"), load("pi-ai/providers/faux")]);
  const fixture = JSON.parse(await readFile(input));
  const rows = [];
  for (const test of fixture.cases) {
    const events = [], previews = [], steps = [], values = [], proposals = [], fauxHistory = [], history = [], finished = [];
    const models = ai.createModels();
    const definition = { name: "write", description: "Record a synthetic value", parameters: fixture.schema };
    const user = { role: "user", content: [{ type: "text", text: fixture.prompt }], timestamp: 0 };
    const cancel = new AbortController();
    let model, faux, agent, retained, result;
    let failure = null;
    let received = 0;
    const serial = { all: [], updates: [] };
    const config = { maxTokens: fixture.maxTokens, cacheRetention: "none", transport: test.route?.transport ?? "sse", maxRetries: 0 };
    if (test.route) {
      const route = test.route;
      const api = await load("pi-ai/api/" + route.api);
      model = { id: route.model, name: route.model, provider: route.provider, api: route.api,
        baseUrl: origin + "/" + test.id + route.base, contextWindow: 128000, maxTokens: 4096,
        reasoning: false, input: ["text"], cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        ...(test.eventCost && { compat: { supportsOpenAIGrammarTools: true } }) };
      const bedrock = route.family === "bedrock";
      models.setProvider(ai.createProvider({ id: route.provider, models: [model],
        api: { stream: api.stream, streamSimple: api.streamSimple },
        auth: { apiKey: { name: "Synthetic", resolve: async () => ({ auth: bedrock ? {} : { apiKey: route.key } }) } } }));
      if (bedrock) config.env = { AWS_BEDROCK_FORCE_HTTP1: "1", AWS_MAX_ATTEMPTS: "1", AWS_ACCESS_KEY_ID: "Q05FIXTUREACCESS",
        AWS_SECRET_ACCESS_KEY: "q05-fixture-secret", AWS_SESSION_TOKEN: "q05-fixture-session", AWS_REGION: "us-west-2" };
    } else {
      const tokensPerSecond = test.mode === "cancel" ? 120 : test.name.startsWith("long-") ? 16000 : undefined;
      faux = fauxApi.fauxProvider({ api: "faux:json-fixture", tokenSize: { min: 8, max: 8 },
        tokensPerSecond });
      model = faux.getModel();
      models.setProvider(faux.provider);
      faux.setResponses([
        fauxApi.fauxAssistantMessage([fauxApi.fauxToolCall("write", test.final, { id: "call_1" })],
          { stopReason: test.mode === "length" ? "length" : "toolUse" }),
        (context) => {
          fauxHistory.push(...context.messages.map(message));
          steps.push("followup_request");
          return fauxApi.fauxAssistantMessage("received");
        },
      ]);
    }
    async function observeEvent(event) {
      const index = event.contentIndex;
      const type = kind(event.type);
      if (type === "tool_call_start") {
        const { id, name } = event.partial.content[index];
        events.push([type, index, id, name]);
      } else if (type === "tool_call_delta") {
        events.push([type, index, event.delta]);
        if (!event.delta || event.delta === "late" || event.delta === "unindexed") return;
        received++;
        const checkpoint = test.checkpoints.includes(received);
        if (checkpoint || test.observedOnly?.includes(received)) {
          const block = event.partial.content[index];
          previews.push([received, index, structuredClone(block.arguments), null]);
          steps.push("preview:" + received);
          retained ??= event;
          if (test.route && checkpoint) {
            const reply = await fetch(origin + "/ack/" + test.id + "/" + received);
            assert.equal(reply.status, 204, test.id);
          }
        }
        if (test.mode === "cancel" && received === (test.cancelAt ?? test.parts.length)) {
          steps.push("cancel");
          if (agent) agent.abort();
          else cancel.abort();
        }
      } else if (type === "tool_call_end") {
        events.push([type, index, tool(event.toolCall)]);
        steps.push("block_end:" + index);
      } else if (type === "done" || type === "error") {
        events.push([type, stop(event.reason)]);
      } else {
        events.push([type, index ?? null]);
      }
    }
    if (test.agent) {
      const fixtureTool = (definition) => ({ ...definition, label: "Fixture",
        async execute(_id, args) {
          steps.push("execute");
          values.push(structuredClone(args));
          return { content: [{ type: "text", text: "recorded" }], details: {} };
        } });
      const tools = [fixtureTool(definition)];
      if (test.eventCost) tools.push(fixtureTool({ name: "write_grammar", description: "Fixture grammar input",
        parameters: { type: "object", properties: { source: { type: "string" } }, required: ["source"] },
        constrainedSampling: { type: "grammar", variants: { openai_lark: "start: /(.|\\n)+/" } } }));
      agent = new Agent({ initialState: { model, tools },
      streamFn: (selected, context, options) => models.streamSimple(selected, context, { ...options, ...config }),
      beforeToolCall({ args }) { steps.push("validated"); proposals.push(structuredClone(args)); },
      finishTurn(turn) {
        steps.push("finish:" + stop(turn.message.stopReason));
        finished.push(assistant(turn.message));
      },
      onPayload() { steps.push("payload"); },
      });
      agent.subscribe(async (event) => {
        if (test.eventCost) {
          const started = process.hrtime.bigint();
          const json = JSON.stringify(event);
          const ns = Number(process.hrtime.bigint() - started);
          const sample = [Buffer.byteLength(json), ns];
          serial.all.push(sample);
          if (event.type === "message_update" && event.assistantMessageEvent.type === "toolcall_delta") {
            serial.updates.push(sample);
          }
        }
        switch (event.type) {
          case "message_update":
            await observeEvent(event.assistantMessageEvent);
            break;
          case "message_end":
            if (event.message.role === "assistant") {
              steps.push("assistant_end:" + stop(event.message.stopReason));
              if (!result) {
                result = assistant(event.message);
                failure = event.message.errorMessage ?? null;
              }
            } else if (event.message.role === "toolResult") steps.push("history_result");
            break;
          case "tool_execution_start": steps.push("tool_start"); break;
          case "tool_execution_end": steps.push("tool_end:" + event.isError); break;
          case "turn_start": case "turn_end": case "agent_end": steps.push(event.type); break;
        }
      });
      const start = test.eventCost && process.hrtime.bigint();
      await agent.prompt(user);
      if (test.eventCost) serial.prompt_ns = Number(process.hrtime.bigint() - start);
      history.push(...agent.state.messages.map(message));
    } else {
      const stream = models.streamSimple(model, { messages: [user] }, { ...config, signal: cancel.signal });
      for await (const event of stream) await observeEvent(event);
      const message = await stream.result();
      result = assistant(message);
      failure = message.errorMessage ?? null;
    }
    rows.push({ id: test.id, events, previews, result, failure, steps, proposals, values, history, fauxHistory, finished,
      ...(test.eventCost && { serial }),
      calls: faux?.state.callCount ?? null, retained: retained
        ? structuredClone(retained.partial.content[retained.contentIndex].arguments) : null });
  }
  process.stdout.write(JSON.stringify(rows));
}

const args = process.argv.slice(2);
if (args[0] === "--observe") await observe(...args.slice(1));
else await pair(...args, JSON.parse(await readFile(args[2])));
