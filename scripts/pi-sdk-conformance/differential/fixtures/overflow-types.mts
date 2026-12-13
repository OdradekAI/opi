import type { AssistantMessage, Usage } from "@earendil-works/pi-ai";
import {
	getOverflowPatterns as getRootPatterns,
	isContextOverflow as rootOverflow,
	isRecoverableLength as rootRecoverable,
} from "@earendil-works/pi-ai";
import {
	getOverflowPatterns,
	isContextOverflow,
	isRecoverableLength,
} from "@earendil-works/pi-ai/utils/overflow";

declare const message: AssistantMessage;
declare const usage: Usage;
const contextOverflow: (message: AssistantMessage, contextWindow?: number) => boolean = isContextOverflow;
const recoverable: (message: AssistantMessage, desiredMaxOutput: number) => boolean = isRecoverableLength;
const patterns: () => RegExp[] = getOverflowPatterns;
const root: [typeof contextOverflow, typeof recoverable, typeof patterns] =
	[rootOverflow, rootRecoverable, getRootPatterns];

contextOverflow(message);
contextOverflow({ ...message, usage }, 10000);
recoverable({ ...message, stopReason: "length" }, 64);
root[2]().push(/more/);

// @ts-expect-error The desired output argument is required.
isRecoverableLength(message);
// @ts-expect-error Window sizes are numbers.
isContextOverflow(message, "10000");
// @ts-expect-error A message carries usage even when no provider usage was received.
isRecoverableLength({ ...message, usage: undefined }, 64);
// @ts-expect-error The optional window accepts undefined, not null.
isContextOverflow(message, null);
// @ts-expect-error Pattern entries remain RegExp objects.
getOverflowPatterns().push("pattern");
