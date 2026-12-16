import assert from "node:assert/strict";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [install, configuration, base, modelId, prompt, text, limit] = process.argv.slice(2);
assert.match(base, /^http:\/\/127\.0\.0\.1:\d+$/);
const importer = pathToFileURL(join(install, "package.json")).href;
const load = (suffix) => import(import.meta.resolve("@earendil-works/pi-ai/" + suffix, importer));
let models;
let provider;
if (configuration === "full") {
    const { builtinModels } = await load("providers/all");
    models = builtinModels();
    provider = "anthropic";
} else {
    const { createModels } = await load("models");
    models = createModels();
    if (configuration === "single") {
        const { anthropicProvider } = await load("providers/anthropic");
        models.setProvider(anthropicProvider());
        provider = "anthropic";
    } else {
        assert.equal(configuration, "minimum");
        const { fauxProvider, fauxAssistantMessage } = await load("providers/faux");
        const faux = fauxProvider({ api: "faux", tokenSize: { min: 8, max: 8 } });
        faux.setResponses([fauxAssistantMessage(text)]);
        models.setProvider(faux.provider);
        provider = "faux";
    }
}
const selected = models.getModel(provider, modelId);
assert.ok(selected, "model missing");
const model = provider === "faux" ? selected : { ...selected, baseUrl: base };
const reply = await models.completeSimple(model, {
    messages: [{ role: "user", content: [{ type: "text", text: prompt }], timestamp: 0 }],
}, { maxTokens: Number(limit), cacheRetention: "none", maxRetries: 0 });
assert.equal(reply.stopReason, "stop");
assert.equal(reply.errorMessage, undefined);
assert.equal(reply.content.length, 1);
assert.equal(reply.content[0].type, "text");
assert.equal(reply.content[0].text, text);
const { input, output, cacheRead, cacheWrite, totalTokens, cost } = reply.usage;
// The common launcher observes this complete line. Let Node exit naturally
// so the kernel records memory used through ordinary runtime shutdown.
await new Promise((resolve, reject) => {
    process.stdout.write(JSON.stringify({
        configuration,
        providers: models.getProviders().map(({ id }) => id).sort(),
        reply: {
            api: reply.api, model: reply.model, provider: reply.provider, stop: reply.stopReason, text,
            raw_stop: reply.rawStopReason ?? null, response_id: reply.responseId ?? null,
            usage: [input, output, cacheRead, cacheWrite, totalTokens],
            cost: [cost.input, cost.output, cost.cacheRead, cost.cacheWrite, cost.total],
        },
    }) + "\n", (error) => error ? reject(error) : resolve());
});
