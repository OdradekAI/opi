import type { Model, PiMessagesEvent, PiMessagesOptions, PiMessagesRewriteImpact } from "@earendil-works/pi-ai";
import {
	PiMessagesResponseError, stream, streamSimple,
	type PiMessagesOptions as SubpathOptions,
} from "@earendil-works/pi-ai/api/pi-messages";
import { piMessagesApi } from "@earendil-works/pi-ai/api/pi-messages.lazy";
import { radiusProvider, type RadiusProviderOptions } from "@earendil-works/pi-ai/providers/radius";
import { normalizeContext } from "@earendil-works/pi-ai/utils/transcript";

const config: RadiusProviderOptions = { gateway: "https://radius.pi.dev", name: "Fixture" };
const model: Model<"pi-messages"> = radiusProvider(config).getModels()[0]!;
const context = normalizeContext({ messages: [{ role: "user", content: "Continue", timestamp: 0 }] });
const options: PiMessagesOptions & SubpathOptions = {
	apiKey: "fixture", debug: true, reasoning: "xhigh",
	toolChoice: { type: "function", function: { name: "lookup" } },
};
const rewrite: PiMessagesRewriteImpact = {
	policyId: "fixture", policyVersion: 1, changed: true, tokenCountChange: -1, messageCountChange: 0, systemPromptChanged: false,
};
const event: PiMessagesEvent = {
	type: "done", reason: "toolUse", rewrite,
	usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
};
const rejection = new PiMessagesResponseError("fixture", "rejected", { status: 403 });
void [event, rejection.code, rejection.diagnosticDetails];
void stream(model, context, options).result();
void streamSimple(model, context, { reasoning: "high", toolChoice: "none" }).result();
void piMessagesApi().stream(model, context, options).result();

// @ts-expect-error The explicit debug field belongs to the native options.
streamSimple(model, context, { debug: true });
// @ts-expect-error The runtime forwards an explicit "off", while the declared reasoning union omits it.
stream(model, context, { reasoning: "off" });
// @ts-expect-error The typed entry requires the Pi Messages wire identifier.
stream({ ...model, api: "openai-completions" }, context, options);
// @ts-expect-error Tool start indices are numbers.
const badIndex: PiMessagesEvent = { type: "toolcall_start", contentIndex: "0", id: "call", toolName: "lookup" };
// @ts-expect-error A success terminal cannot claim it was aborted.
const badTerminal: PiMessagesEvent = { ...event, reason: "aborted" };
