import type { MistralOptions, Model } from "@earendil-works/pi-ai";
import { stream, streamSimple } from "@earendil-works/pi-ai/api/mistral-conversations";
import { mistralConversationsApi } from "@earendil-works/pi-ai/api/mistral-conversations.lazy";
import { mistralProvider } from "@earendil-works/pi-ai/providers/mistral";
import { normalizeContext } from "@earendil-works/pi-ai/utils/transcript";

const provider = mistralProvider();
const model: Model<"mistral-conversations"> = provider.getModels()[0]!;
const transcript = normalizeContext({ messages: [{ role: "user", content: "Continue", timestamp: 0 }] });
const options: MistralOptions = {
	apiKey: "fixture-key", toolChoice: { type: "function", function: { name: "lookup" } },
	reasoningEffort: "max", promptMode: "reasoning",
};
void stream(model, transcript, options).result();
void streamSimple(model, transcript, { apiKey: "fixture-key", reasoning: "high", toolChoice: "auto" }).result();
void mistralConversationsApi().stream(model, transcript, options).result();

// @ts-expect-error Native Mistral's effort token is max, not xhigh.
stream(model, transcript, { ...options, reasoningEffort: "xhigh" });
// @ts-expect-error The neutral entry takes reasoning, not native promptMode.
streamSimple(model, transcript, { promptMode: "reasoning" });
// @ts-expect-error Another API cannot dispatch a model through this typed stream.
stream({ ...model, api: "openai-completions" }, transcript, options);
