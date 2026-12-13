import type { Context, ImageContent, Message, TextContent, TranscriptContext, Usage } from "@earendil-works/pi-ai";
import {
	calculateContextTokens, estimateContextTokens, estimateMessageTokens,
	estimateTextAndImageContentTokens, estimateTextTokens,
	type ContextUsageEstimate,
} from "@earendil-works/pi-ai/utils/estimate";
import { normalizeContext } from "@earendil-works/pi-ai/utils/transcript";

const usage: Usage = {
	input: 1, output: 2, cacheRead: 3, cacheWrite: 4, totalTokens: 10, reasoning: 1, cacheWrite1h: 2,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};
const content: (TextContent | ImageContent)[] = [
	{ type: "text", text: "hi" }, { type: "image", data: "QUJD", mimeType: "image/png" },
];
const message: Message = { role: "user", content, timestamp: 1 };
const history: readonly Message[] = [message];
const shorthand: Context = { messages: [message], systemPrompt: "instructions" };
const normalized: TranscriptContext = normalizeContext(shorthand);

const usageTokens: number = calculateContextTokens(usage);
const textTokens: number = estimateTextTokens("hello");
const contentTokens: number = estimateTextAndImageContentTokens(content);
const bareTokens: number = estimateTextAndImageContentTokens("hello");
const messageTokens: number = estimateMessageTokens(message);
const estimate: ContextUsageEstimate = estimateContextTokens(normalized);
const readOnlyEstimate: ContextUsageEstimate = estimateContextTokens(history);
const fields: [number, number, number, number | null] = [
	estimate.tokens, estimate.usageTokens, estimate.trailingTokens, estimate.lastUsageIndex,
];

// @ts-expect-error Usage carries all four parent buckets and total/cost.
calculateContextTokens({ input: 4 });
// @ts-expect-error Undefined is not a historical Usage record.
calculateContextTokens(undefined);
// @ts-expect-error Text must be a string.
estimateTextTokens(4);
// @ts-expect-error Thinking is not valid user or result content.
estimateTextAndImageContentTokens([{ type: "thinking", thinking: "hidden" }]);
// @ts-expect-error A message needs role, content and timestamp.
estimateMessageTokens({ role: "user", content: "hi" });
// @ts-expect-error Raw Context must first be normalized.
estimateContextTokens(shorthand);
// @ts-expect-error The missing anchor is null rather than undefined.
const noAnchor: ContextUsageEstimate = { tokens: 0, usageTokens: 0, trailingTokens: 0, lastUsageIndex: undefined };
// @ts-expect-error The estimate functions are published on the utility subpath.
const rootFn: typeof import("@earendil-works/pi-ai")["estimateContextTokens"] = estimateContextTokens;

export { usageTokens, textTokens, contentTokens, bareTokens, messageTokens, readOnlyEstimate, fields };
