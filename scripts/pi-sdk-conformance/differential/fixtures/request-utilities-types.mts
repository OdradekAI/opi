import type {
	FetchFunction, Model, ModelThinkingLevel, ModelsSimpleStreamOptions, ProviderHeaders,
	ProviderResponse, SamplingParams, SimpleStreamOptions, StreamOptions, ThinkingBudgets, ThinkingLevel,
	TranscriptContext,
} from "@earendil-works/pi-ai";
import { StringEnum as rootEnum, uuidv7 as rootUuid } from "@earendil-works/pi-ai";
import {
	MIN_ANSWER_TOKENS, DEFAULT_THINKING_BUDGETS, adjustMaxTokensForThinking, buildBaseOptions,
	clampMaxTokensToContext, clampReasoning, clampThinkingBudgetToAnswerRoom, resolveSamplingParams,
	thinkingBudgetForLevel,
} from "@earendil-works/pi-ai/api/simple-options";
import { shortHash } from "@earendil-works/pi-ai/utils/hash";
import { headersToRecord, providerHeadersToRecord } from "@earendil-works/pi-ai/utils/headers";
import { StringEnum } from "@earendil-works/pi-ai/utils/string-enum";
import { uuidv7 } from "@earendil-works/pi-ai/utils/uuid";
import type { Static } from "@earendil-works/pi-schema";

declare const model: Model<"openai-completions">;
declare const context: TranscriptContext;
const nullableHeaders: ProviderHeaders = { "x-delete": null, "x-keep": "" };
const fetcher: FetchFunction = globalThis.fetch;
const options: ModelsSimpleStreamOptions = {
	headers: nullableHeaders, reasoning: "max", samplingParams: { temperature: 0, top_p: null }, fetch: fetcher,
	async transformHeaders(headers): Promise<ProviderHeaders> { return headers; },
	async onPayload(payload: unknown) { return payload; },
	async onResponse({ status, headers }: ProviderResponse) { void [status satisfies number, headers]; },
	async onProviderStreamEvent(value: unknown) { void value; },
};
const neutral: SimpleStreamOptions = options;
const base: StreamOptions = buildBaseOptions(model, context, neutral);
const max: number = clampMaxTokensToContext(model, context, 10);
const level: ModelThinkingLevel = "off";
const sampling: SamplingParams | undefined = resolveSamplingParams(model, level, options.samplingParams);
const minimum: 1024 = MIN_ANSWER_TOKENS;
const defaults: ThinkingBudgets = DEFAULT_THINKING_BUDGETS;
const reasoning: Exclude<ThinkingLevel, "xhigh" | "max"> | undefined = clampReasoning("max");
const budget: number = thinkingBudgetForLevel("xhigh", { high: 5000 });
const room: number = clampThinkingBudgetToAnswerRoom(budget, max);
const adjusted: { maxTokens: number; thinkingBudget: number } = adjustMaxTokensForThinking(undefined, 16000, "low");
const responseHeaders: Record<string, string> = headersToRecord(new Headers());
const merged: Record<string, string> | undefined = providerHeadersToRecord(nullableHeaders, undefined);
const hash: string = shortHash("α😀");
const uuid: string = uuidv7(42);
const rootId: string = rootUuid();
const schema = StringEnum(["sum", "subtract"] as const, { description: "Operation", default: "sum" });
const selection: Static<typeof schema> = "subtract";
const reexported: typeof StringEnum = rootEnum;

// @ts-expect-error off is outside the budget-level type
thinkingBudgetForLevel("off");
// @ts-expect-error the output of buildBaseOptions carries no simple reasoning option
base.reasoning;
// @ts-expect-error Headers is a dedicated HTTP type
headersToRecord(nullableHeaders);
// @ts-expect-error provider merge is nullable strings, not a Fetch Headers object
providerHeadersToRecord(new Headers());
// @ts-expect-error an enum default must be a member
StringEnum(["sum" as const], { default: "divide" });
// @ts-expect-error schema static type preserves the value set
const excluded: Static<typeof schema> = "divide";
// @ts-expect-error hash takes a string
shortHash(1);
// @ts-expect-error UUID timestamp is numeric rather than a string
uuidv7("42");
void [sampling, minimum, defaults, reasoning, room, adjusted, responseHeaders, merged, hash, uuid, rootId, selection, reexported];
