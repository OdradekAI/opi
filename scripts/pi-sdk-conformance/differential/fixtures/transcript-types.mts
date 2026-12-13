import type { Message, ToolResultMessage } from "@earendil-works/pi-ai";
import { getModel } from "@earendil-works/pi-ai/compat";
import {
	collapseSystemMessages, getCurrentTools, getToolStateChanges, normalizeContext, resolveTranscript,
	resolveTranscriptTools, type ToolStateChanges, type TranscriptContext, type TranscriptMessages,
	type TranscriptTools, type TranscriptToolSupport,
} from "@earendil-works/pi-ai/utils/transcript";
import {
	splitErrorToolResultImages, transformMessages, type SplitErrorToolResult,
} from "@earendil-works/pi-ai/api/transform-messages";
import { contentText, getSystemMessageText, renderSystemMessageUpdate, ownedSlice } from "@earendil-works/pi-ai/utils/text";

declare const result: ToolResultMessage;
const custom = { role: "app:event", payload: 1 };
const hostMessages = [custom] as const satisfies TranscriptMessages;
const change: ToolStateChanges = getToolStateChanges(getCurrentTools(hostMessages), []);
const canonical: TranscriptContext = normalizeContext({ messages: [] });
const collapsed: TranscriptContext = collapseSystemMessages(canonical);
const support: TranscriptToolSupport = "changes";
const placement: TranscriptTools = resolveTranscriptTools(collapsed.messages, support);
const images: SplitErrorToolResult | undefined = splitErrorToolResultImages(result);
const model = getModel("openai", "gpt-4o-mini");
const transformed: Message[] = transformMessages(resolveTranscript(canonical, false).messages, model, (id) => id);
const rendered: string = contentText("ok", " - ") + ownedSlice("α😀中文", 1, -1);
const stringify = getSystemMessageText === renderSystemMessageUpdate;

// @ts-expect-error Provider-facing contexts need the normalizer's brand.
const raw: TranscriptContext = { messages: [] };
// @ts-expect-error Tool placement has three modes.
resolveTranscriptTools(canonical.messages, "strict");
// @ts-expect-error The ID callback returns a string.
transformMessages(canonical.messages, model, () => 1);
// @ts-expect-error Text extraction requires text or a message content array.
contentText(7);
// @ts-expect-error The splitter accepts tool results only.
splitErrorToolResultImages({ role: "user", content: "x", timestamp: 0 });

void [change, placement, images, transformed, rendered, raw, stringify];
