import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import { observeAgent } from "../agent/observe_agent_call.mjs";

const [snapshot, fixturePath, peer] = process.argv.slice(2);
const install = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (entry = "") => import(import.meta.resolve("@earendil-works/pi-ai" + entry, install));
const [root, transcripts, text, transform, chat, responses, anthropic, gemini] = await Promise.all([
	load(), load("/utils/transcript"), load("/utils/text"), load("/api/transform-messages"),
	load("/api/openai-completions.lazy"), load("/api/openai-responses.lazy"),
	load("/api/anthropic-messages.lazy"), load("/api/google-generative-ai.lazy"),
]);
const Agent = process.env.OPI_AGENT_LANE
	? (await import(import.meta.resolve("@earendil-works/pi-agent-core", install))).Agent
	: undefined;
const adapters = {
	chat: chat.openAICompletionsApi, responses: responses.openAIResponsesApi,
	anthropic: anthropic.anthropicMessagesApi, gemini: gemini.googleGenerativeAIApi,
};
const { histories, tools, cases } = JSON.parse(await readFile(fixturePath, "utf8"));
const manifest = JSON.parse(await readFile(join(dirname(snapshot), "node_modules/@earendil-works/pi-ai/package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const origin = new URL(peer);
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.protocol, "http:");
assert.equal(origin.origin, peer);

const zeroUsage = {
	input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};
const refs = (names = []) => names.map((name) => ({ name }));
const declarations = (keys = []) => keys.map((key) => tools[key]);
const roles = { chat: ["openai", "openai-completions", "gpt-4o-mini"], responses: ["openai", "openai-responses", "gpt-4o-mini"],
	anthropic: ["anthropic", "anthropic-messages", "claude-sonnet-4-5"], gemini: ["google", "google-generative-ai", "gemini-3-pro-preview"] };

function shorthand(history) {
	return {
		systemPrompt: history.systemPrompt, tools: declarations(history.tools),
		messages: history.messages.map(({ add, remove, ...message }, index) => ({
			...message, timestamp: index + 1,
			...(add?.length ? { toolsAdded: declarations(add) } : {}),
			...(remove?.length ? { toolsRemoved: refs(remove) } : {}),
			...(message.role === "assistant" ? { usage: zeroUsage } : {}),
			...(message.role === "toolResult" ? { isError: message.isError ?? false } : {}),
		})),
	};
}

function project(messages) {
	return messages.map(({ role, content, timestamp, toolsAdded, toolsRemoved, sections, toolCallId, toolName, isError }) => ({
		role, timestamp: role === "toolResult" && timestamp > 1000 ? "synthetic" : timestamp, content,
		...(toolsAdded ? { toolsAdded } : {}), ...(toolsRemoved ? { toolsRemoved } : {}), ...(sections ? { sections } : {}),
		...(role === "toolResult" ? { toolCallId, toolName, isError } : {}),
	}));
}

const chrono = transcripts.normalizeContext(shorthand(histories.chronology));
const source = chrono.messages;
const noHead = transcripts.normalizeContext(shorthand(histories.noHead));
const errorResult = shorthand(histories.errorImages).messages[2];
const toolsWithoutDisplay = transcripts.toToolDeclaration({ ...tools.lookup, displayName: "pretty", execute() {} });
const recall = {
	initial: project([transcripts.createInitialSystemMessage("Base policy", [tools.lookup, tools.retire])])[0],
	getInitial: project([transcripts.getInitialSystemMessage(source)])[0],
	empty: transcripts.createInitialSystemMessage("", []) ?? null,
	normalized: project(source), withoutHead: project(transcripts.withoutInitialSystemMessage(source)),
	currentTools: transcripts.getCurrentTools(source), declaredTools: transcripts.getDeclaredTools(source),
	current: project([transcripts.getCurrentSystemMessage(source)])[0],
	noHeadCurrent: project([transcripts.getCurrentSystemMessage(noHead.messages)])[0],
	noHeadCollapsed: project(transcripts.resolveTranscript(noHead, false).messages),
	prompt: transcripts.getCurrentSystemPrompt(source),
	collapsed: project(transcripts.collapseSystemMessages(chrono).messages),
	resolveNative: project(transcripts.resolveTranscript(chrono, true).messages),
	resolveCollapse: project(transcripts.resolveTranscript(chrono, false).messages),
	declaration: toolsWithoutDisplay,
	equal: transcripts.declarationsEqual(toolsWithoutDisplay, tools.lookup),
	different: transcripts.declarationsEqual(tools.lookup, tools.lookup2),
	reorderedSchema: transcripts.declarationsEqual(tools.lookup, { ...tools.lookup, parameters: { properties: {}, type: "object" } }),
	delta: transcripts.getToolStateChanges([tools.lookup, tools.retire], [tools.lookup2, tools.late]),
	nonAdditive: transcripts.hasNonAdditiveToolChanges(source),
	redefined: transcripts.hasToolRedefinitions(source),
	repeated: {
		nonAdditive: transcripts.hasNonAdditiveToolChanges([source[0], source[0]]),
		redefined: transcripts.hasToolRedefinitions([source[0], source[0]]),
	},
	splits: Object.fromEntries(["none", "additions", "changes"].map((support) => [
		support, transcripts.resolveTranscriptTools(source, support),
	])),
	text: {
		input: text.contentText([{ type: "text", text: "one" }, { type: "image", data: "YQ==", mimeType: "image/png" }, { type: "text", text: "two" }]),
		assistant: text.contentText(shorthand(histories.gemini).messages[1].content),
		separator: text.contentText([{ type: "text", text: "one" }, { type: "text", text: "two" }], " | "),
		head: text.getSystemMessageText(transcripts.getCurrentSystemMessage(source)),
		update: text.renderSystemMessageUpdate(source[4]),
		owned: text.ownedSlice("α😀中文", 1, -1),
	},
	errorImages: transform.splitErrorToolResultImages(errorResult),
	noSplit: transform.splitErrorToolResultImages({ ...errorResult, isError: false }) ?? null,
	nullContent: transform.transformMessages([{ role: "user", timestamp: 1, content: null }],
		{ input: ["text"] })[0].content,
};

const rows = [];
for (const test of cases) {
	const [provider, api, defaultId] = roles[test.route];
	const id = test.model ?? defaultId;
	const baseUrl = peer + "/" + test.id + (test.route === "anthropic" ? "" : "/v1");
	const compat = {
		supportsMidConvoSystemMessages: Boolean(test.mode),
		...(test.route === "chat" ? { supportsStore: false, supportsMidConvoToolAdditions: test.mode === "additions", maxTokensField: "max_tokens" } : {}),
		...(test.route === "responses" ? { supportsAdditionalTools: test.mode === "changes", supportsToolSearch: test.mode === "search" } : {}),
		...(test.route === "anthropic" ? { supportsMidConvoToolChanges: test.mode === "changes", supportsMessageThreads: false } : {}),
	};
	const model = { id, name: id, api, provider, baseUrl, compat, reasoning: false,
		input: test.textOnly ? ["text"] : ["text", "image"], maxTokens: 4096, contextWindow: 128000,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 } };
	const models = root.createModels();
	const stages = [], timeline = [];
	const stage = (name) => { stages.push(name); timeline.push(name); };
	models.setProvider(root.createProvider({
		id: provider, models: [model], api: { [api]: adapters[test.route]() },
		auth: { apiKey: { name: "Synthetic key", async resolve() {
			stage("auth");
			return { source: "fixture", auth: { apiKey: "synthetic-transcript" } };
		} } },
	}));
	const input = shorthand(histories[test.history]);
	const normalized = transcripts.normalizeContext(input);
	const sourceBefore = JSON.stringify(normalized);
	const view = transcripts.resolveTranscript(normalized, Boolean(test.mode));
	const projected = project(transform.transformMessages(view.messages, model, (callId) => "wire_" + callId));
	const options = {
		maxTokens: 256, cacheRetention: "none",
		onPayload() { stage("payload"); },
		onResponse() { stage("response"); },
	};
	if (Agent) {
		const observed = await observeAgent(Agent, models, model, normalized, options, {
			timeline, currentTools: transcripts.getCurrentTools(normalized.messages),
		});
		rows.push({ id: test.id, ...observed, stages, timeline });
		continue;
	}
	const events = [];
	const stream = models.streamSimple(model, input, options);
	for await (const event of stream) events.push(event.type);
	const result = await stream.result();
	assert.equal(JSON.stringify(normalized), sourceBefore);
	rows.push({ id: test.id, projected, stages, events, stop: result.stopReason, error: result.errorMessage,
		text: text.contentText(result.content), sourceUnchanged: true });
}
console.log(JSON.stringify({ recall, rows, exports: {
	"utils/transcript": Object.keys(transcripts).sort(), "utils/text": Object.keys(text).sort(),
	"api/transform-messages": Object.keys(transform).sort(),
} }));
