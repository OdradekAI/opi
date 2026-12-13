import assert from "node:assert/strict";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, ...providers] = process.argv.slice(2);
assert.ok(install && providers.length === 43 && new Set(providers).size === providers.length);
const parent = pathToFileURL(resolve(install, "package.json")).href;
const load = (entry) => import(import.meta.resolve(`@earendil-works/pi-ai/${entry}`, parent));
const [all, { getSupportedThinkingLevels, getModelType }] = await Promise.all([
  load("providers/all"), load("models"),
]);
assert.deepEqual(all.getBuiltinProviders().sort(), providers);
const models = all.builtinModels();
assert.deepEqual(models.getProviders().map(({ id }) => id).sort(), providers);
const initial = structuredClone(models.getAllModels());
const refresh = await models.refresh({ allowNetwork: false });
assert.equal(refresh.aborted, false);
assert.equal(refresh.errors.size, 0);
assert.deepEqual(models.getAllModels(), initial);

const getters = {
  chat: "getBuiltinModel", image: "getBuiltinImageModel", classifier: "getBuiltinClassifierModel",
};
const identity = (model) => `${getModelType(model)}:${model.id}`;
const indexed = (rows) => {
  const result = Object.fromEntries(rows.map((model) => [identity(model), model]));
  assert.equal(Object.keys(result).length, rows.length);
  return result;
};
const catalog = {}, registered = {};
for (const provider of providers) {
  const namespace = await load(`providers/${provider}.models`);
  const prefix = provider.toUpperCase().replaceAll("-", "_");
  const maps = [`${prefix}_MODELS`, `${prefix}_IMAGE_MODELS`, `${prefix}_CLASSIFIER_MODELS`];
  assert.deepEqual(Object.keys(namespace).sort(), maps.slice().sort());
  const rows = maps.flatMap((name) => Object.entries(namespace[name]).map(([key, model]) => {
    assert.equal(key, model.id);
    assert.equal(model.provider, provider);
    assert.deepEqual(all[getters[getModelType(model)]](provider, key), model);
    return model;
  }));
  const live = models.getAllModels(provider);
  assert.deepEqual(indexed(rows), indexed(all.getAllBuiltinModels(provider)));
  assert.deepEqual(indexed(rows), indexed(live));
  catalog[provider] = rows;
  registered[provider] = live.map((model) => {
    const type = getModelType(model);
    const { id, api, input, inputLimits = null, cost, contextWindow, maxTokens, reasoning, output } = model;
    assert.deepEqual(models.getModelOfType(type, provider, id), model);
    if (type === "chat") assert.deepEqual(models.getModel(provider, id), model);
    const thinkingEfforts = type === "chat" ? Object.fromEntries(
      getSupportedThinkingLevels(model).map((level) => [level, model.thinkingLevelMap?.[level] ?? level]),
    ) : undefined;
    return { id, type, provider, api, input, inputLimits, cost, reasoning, thinkingEfforts,
      contextWindow, maxTokens, output };
  });
}
assert.equal(initial.length, Object.values(registered).flat().length);
console.log(JSON.stringify({ runtime: "pi", catalog, models: registered,
  generation: all.getBuiltinModelDataGeneratedAt() }));
