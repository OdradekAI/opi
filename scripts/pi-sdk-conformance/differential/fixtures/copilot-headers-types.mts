import type { Message } from "@earendil-works/pi-ai";
import {
	buildCopilotDynamicHeaders,
	hasCopilotVisionInput,
	inferCopilotInitiator,
} from "@earendil-works/pi-ai/api/github-copilot-headers";

const messages: Message[] = [{ role: "user", content: "continue", timestamp: 0 }];
const initiator: "user" | "agent" = inferCopilotInitiator(messages);
const vision: boolean = hasCopilotVisionInput(messages);
const headers: Record<string, string> = buildCopilotDynamicHeaders({ messages, hasImages: vision });
void [initiator, headers];

// @ts-expect-error The caller supplies the vision decision explicitly.
buildCopilotDynamicHeaders({ messages });
// @ts-expect-error The flag is Boolean.
buildCopilotDynamicHeaders({ messages, hasImages: "true" });
// @ts-expect-error The pinned package exports the functions by subpath.
import { inferCopilotInitiator as fromRoot } from "@earendil-works/pi-ai";
void fromRoot;
