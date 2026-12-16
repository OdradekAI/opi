import { anthropicMessagesApi } from "@earendil-works/pi-ai/api/anthropic-messages.lazy";

globalThis.opiFixtureEvaluations = (globalThis.opiFixtureEvaluations ?? 0) + 1;
if (globalThis.opiFixtureRejectEvaluation) throw new Error("fixture evaluation rejected");
const api = anthropicMessagesApi();

export function implementation() {
	if (!api) throw new Error("fixture evaluation uninitialized");
	return api;
}
