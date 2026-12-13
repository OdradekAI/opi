import {
	createModels, getModel, registerApiProvider,
	type ApiProvider, type ApiStreamFunction, type ApiStreamSimpleFunction, type Model, type Models,
} from "@earendil-works/pi-ai/compat";
import {
	withClientIdentity, type ClientAttribution, type ClientIdentity, type ClientIdentityTarget, type UserAgentMode,
} from "@earendil-works/pi-ai/utils/identity";
import { oauthErrorHtml, oauthSuccessHtml } from "@earendil-works/pi-ai/utils/oauth-page";
import { readOpenRouterNativeFinishReason } from "@earendil-works/pi-ai/utils/openrouter-finish-reason";
import { sanitizeSurrogates } from "@earendil-works/pi-ai/utils/sanitize-unicode";
import { sleep } from "@earendil-works/pi-ai/utils/sleep";
import { PI_AI_VERSION } from "@earendil-works/pi-ai/utils/version";

declare const nativeStream: ApiStreamFunction;
declare const simpleStream: ApiStreamSimpleFunction;
const selected: Model<"openai-responses"> = getModel("openai", "gpt-4o-mini");
const adapter: ApiProvider<"openai-responses"> = {
	api: selected.api, stream: nativeStream, streamSimple: simpleStream,
};
registerApiProvider(adapter, "fixture");
// @ts-expect-error Catalog model IDs are constrained by the selected supplier.
getModel("openai", "entry-invalid-model");

const userAgent: UserAgentMode = { custom: "fixture/2" };
const attribution: ClientAttribution = { name: "fixture", url: "https://example.invalid/" };
const identity: ClientIdentity = { userAgent, attribution };
const mutable = withClientIdentity(createModels(), identity);
mutable.deleteProvider("fixture");
declare const readOnly: Models;
withClientIdentity(readOnly, { attribution: null }).getProviders();
// @ts-expect-error Wrapping a read-only Models value cannot add registry methods.
withClientIdentity(readOnly, identity).clearProviders();
// @ts-expect-error A custom User-Agent must be a string.
const badAgent: UserAgentMode = { custom: 7 };
const target: ClientIdentityTarget = { provider: "fixture", baseUrl: "https://example.invalid/" };
// @ts-expect-error The public target properties are read-only.
target.provider = "another";

const sanitized: string = sanitizeSurrogates("a");
const page: string = oauthSuccessHtml(sanitized) + oauthErrorHtml("failed");
const raw: string | undefined = readOpenRouterNativeFinishReason({ native_finish_reason: "OTHER" });
const signal = new AbortController().signal;
const pending: Promise<void> = sleep(2, signal);
// @ts-expect-error The caller must supply an AbortSignal.
sleep(2);
const version: "1.6.1" = PI_AI_VERSION;
void [page, raw, pending, version, badAgent];
