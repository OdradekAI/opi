import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixturePath] = process.argv.slice(2);
const parent = pathToFileURL(resolve(snapshot, "../package.json")).href;
const sourceParent = pathToFileURL(resolve(snapshot, "package.json")).href;
const schemaEntry = import.meta.resolve("@earendil-works/pi-schema", parent);
const b = await import(schemaEntry);
const { Type } = await import(import.meta.resolve("typebox", sourceParent));
const fixture = JSON.parse(readFileSync(fixturePath, "utf8"));

// The tags describe how the probe constructs a host value. They are never passed to a validator.
function fromHostRecipe(value) {
  if (Array.isArray(value)) return value.map(fromHostRecipe);
  if (value === null || typeof value !== "object") return value;
  if (Object.hasOwn(value, "$bigint")) return BigInt(value.$bigint);
  if (Object.hasOwn(value, "$bytes")) return Uint8Array.from(value.$bytes);
  if (Object.hasOwn(value, "$clamped")) return Uint8ClampedArray.from(value.$clamped);
  if (Object.hasOwn(value, "$undefined")) return undefined;
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fromHostRecipe(item)]));
}

function recordHost(value) {
  if (value === undefined) return { $undefined: true };
  if (typeof value === "bigint") return { $bigint: String(value) };
  if (value instanceof Uint8Array) return { $bytes: Array.from(value) };
  if (value instanceof Uint8ClampedArray) return { $clamped: Array.from(value) };
  if (Array.isArray(value)) return value.map(recordHost);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, recordHost(item)]));
}

function call(operation, observe) {
  let value;
  try {
    value = operation();
  } catch (error) {
    return { throws: error.name };
  }
  return observe(value);
}

function serialize(value) {
  return call(() => JSON.stringify(value), text => text === undefined ? { undefined: true } : { text });
}

function observeValue(value) {
  return { value: recordHost(value), serialization: serialize(value) };
}

const diagnostics = rows => rows.map(({ path, keyword, message }) => [path, keyword, message]);
const outcome = result => result.ok
  ? { ok: true, output: observeValue(result.value) }
  : { ok: false, errors: diagnostics(result.errors) };

function makeSchema(group) {
  const raw = Object.hasOwn(group, "js_schema") ? fromHostRecipe(group.js_schema) : group.schema;
  if (group.builder === "unsafe") {
    const branded = b.unsafe(Object.freeze(raw));
    assert.strictEqual(branded, raw);
    return branded;
  }
  if (group.builder === "typebox-undefined") return Type.Undefined();
  if (group.builder === "bigint" || group.builder === "bytes") {
    const { type, ...options } = raw;
    assert.equal(type, group.builder);
    return b[group.builder](options);
  }
  return raw;
}

function observe(strict, converting, input) {
  const before = observeValue(input);
  const check = strict.check(input);
  const errors = call(() => strict.errors(input), diagnostics);
  const validated = call(() => strict.validate(input), outcome);
  assert.deepEqual(validated, check ? { ok: true, output: before } : Array.isArray(errors) ? { ok: false, errors } : errors);
  const coerced = converting.coerce(input);
  const converted = observeValue(coerced);
  const parsed = call(() => converting.parse(input), outcome);
  assert.deepEqual(parsed, call(() => strict.validate(coerced), outcome));
  assert.deepEqual(observeValue(input), before);
  return { input: before, check, errors, converted, parsed };
}

const groups = Object.fromEntries(Object.entries(fixture).map(([id, group]) => {
  const schema = makeSchema(group);
  const strict = b.compile(schema);
  const converting = b.compile(schema, { coerce: true });
  const rows = Object.fromEntries(Object.entries(group.inputs).map(([name, fixtureInput]) => {
    const input = Object.hasOwn(fixtureInput, "json") ? fixtureInput.json : fromHostRecipe(fixtureInput.js);
    return [name, observe(strict, converting, input)];
  }));
  return [id, { schema_json: serialize(schema), rows }];
}));

assert.equal(Object.hasOwn(b, "Static"), false);
const defaultUnsafe = b.unsafe();
console.log(JSON.stringify({
  groups,
  runtime: {
    static_exported: Object.hasOwn(b, "Static"),
    unsafe_default: serialize(defaultUnsafe),
    unsafe_default_accepts_null: b.compile(defaultUnsafe).check(null),
  },
}));
