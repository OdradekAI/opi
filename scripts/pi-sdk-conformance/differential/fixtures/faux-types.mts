import {
	type FauxProviderHandle as RootHandle,
	createModels,
	fauxAssistantMessage,
	fauxProvider,
} from "@earendil-works/pi-ai";
import { registerFauxProvider } from "@earendil-works/pi-ai/compat";
import {
	type FauxContentBlock,
	type FauxModelDefinition,
	type FauxProviderHandle,
	type FauxProviderRegistration,
	type FauxProviderState,
	type FauxResponseFactory,
	type FauxResponseStep,
	type RegisterFauxProviderOptions,
	createFauxCore,
	fauxText,
	fauxThinking,
	fauxToolCall,
} from "@earendil-works/pi-ai/providers/faux";
// @ts-expect-error The process-global compatibility registration has its own entry.
import { registerFauxProvider as registerFromRoot } from "@earendil-works/pi-ai";

const definition: FauxModelDefinition = { id: "fixture", input: ["text", "image"], reasoning: true };
const options: RegisterFauxProviderOptions = {
	api: " custom faux ", models: [definition],
	tokenSize: { min: 1, max: 2 }, deferred: { pendingFetches: 1, pollAfterMs: 12 },
};
const handle: FauxProviderHandle = fauxProvider(options);
const rootHandle: RootHandle = handle;
const state: FauxProviderState = rootHandle.state;
const core = createFauxCore(options);
const models = createModels();
models.setProvider(handle.provider);
const fixed: FauxContentBlock[] = [fauxText("text"), fauxThinking("plan"), fauxToolCall("echo", { value: true }, { id: "tool" })];
const factory: FauxResponseFactory = async (context, options, state, model) =>
	fauxAssistantMessage(`${context.messages.length}:${options?.sessionId}:${state.callCount}:${model.id}`, { stopReason: "stop" });
const steps: FauxResponseStep[] = [fauxAssistantMessage(fixed, { stopReason: "toolUse", responseId: "id" }), factory];
core.setResponses(steps);
handle.setResponses(steps);
handle.appendResponses(steps);
const legacy: FauxProviderRegistration = registerFauxProvider(options);
legacy.setResponses(steps);
legacy.unregister();
const model = handle.getModel();
const submitted = await models.completeSimple(model, { messages: [] }, { deferred: { window: "1h" } });
if (submitted.deferred) await models.fetchDeferred(model, submitted.deferred, { wait: 0 });
// @ts-expect-error An explicit lookup may miss.
handle.getModel("missing").id;
// @ts-expect-error A factory must resolve an AssistantMessage.
handle.appendResponses([async () => "text"]);
// @ts-expect-error Tool arguments must be an object.
fauxToolCall("echo", "text");
// @ts-expect-error Pacing accepts a numeric rate.
fauxProvider({ tokensPerSecond: "slow" });
void [registerFromRoot, state];
