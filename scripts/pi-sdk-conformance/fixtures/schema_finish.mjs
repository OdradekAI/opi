import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, rustLog] = process.argv.slice(2);
const parent = pathToFileURL(resolve(install, "package.json")).href;
const manifest = resolve(install, "node_modules/@earendil-works/pi-schema/package.json");
assert.equal(JSON.parse(readFileSync(manifest, "utf8")).version, "1.6.1");
const { compile } = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const fixture = JSON.parse(readFileSync(new URL(
  "../../../crates/opi-ai/tests/data/pi-1.6.1-schema-finish.json", import.meta.url,
)));
const rows = [];
const drafts = (item) => item.drafts ?? ["7", "2020-12"];
const errors = (failures) => failures.map(({ path, keyword, message }) => [path, keyword, message]);
const validatorFor = (item, draft) => compile(item.schema, {
  draft, schemas: item.schemas, coerce: true, unresolvedRefs: item.reject ? "reject" : undefined,
});

for (const item of fixture.references) {
  for (const draft of drafts(item)) {
    let validator, observed;
    try {
      validator = validatorFor(item, draft);
    } catch (failure) {
      if (failure instanceof URIError) observed = "uri";
      else if (failure.message.startsWith("Unresolved $ref")) observed = "unresolved";
      else throw failure;
    }
    if (validator) {
      observed = item.inputs.map((input) => {
        const valid = validator.check(input);
        assert.equal(validator.errors(input).length === 0, valid, item.id);
        return valid;
      });
    }
    assert.deepEqual(observed, item.expected, item.id);
    rows.push({ group: "references", id: item.id, draft, observed });
  }
}
for (const item of fixture.diagnostics) {
  for (const draft of drafts(item)) {
    const validator = validatorFor(item, draft);
    const observed = errors(validator.errors(item.input));
    assert.equal(validator.check(item.input), false);
    assert.deepEqual(observed, item.expected, item.id);
    rows.push({ group: "diagnostics", id: item.id, draft, observed });
  }
}
for (const item of fixture.coercions) {
  for (const draft of drafts(item)) {
    const validator = validatorFor(item, draft);
    const before = structuredClone(item.input);
    const normalized = validator.coerce(item.input);
    const parsed = validator.parse(item.input);
    if (parsed.ok) assert.deepEqual(parsed.value, normalized, item.id);
    assert.deepEqual(item.input, before, item.id);
    const observed = {
      normalized: JSON.parse(JSON.stringify(normalized)), valid: parsed.ok,
      errors: parsed.ok ? [] : errors(parsed.errors),
    };
    assert.equal(observed.valid, item.valid, item.id);
    assert.deepEqual(observed.normalized, item.normalized, item.id);
    rows.push({ group: "coercions", id: item.id, draft, observed });
  }
}
for (const draft of drafts(fixture.recursive)) {
  const { depth } = fixture.recursive;
  const validator = validatorFor(fixture.recursive, draft);
  let tree = { x: 1 };
  for (let level = 0; level < depth; level++) tree = { c: tree };
  const input = { s: tree };
  const before = structuredClone(input);
  const expected = Array.from({ length: depth + 1 }, (_, level) =>
    ["/s" + "/c".repeat(level) + "/a", "required", "missing"]);
  expected.push(["/s" + "/c".repeat(depth) + "/x", "type", "expected object, got integer"]);
  for (let call = 0; call < 2; call++) {
    const parsed = validator.parse(input);
    assert.equal(parsed.ok, false);
    assert.deepEqual(errors(parsed.errors), expected);
    assert.deepEqual(validator.coerce(input), before);
    assert.deepEqual(input, before);
  }
  rows.push({ group: "recursive", id: "rejected-union", draft, observed: expected });
}
if (rustLog) {
  const log = readFileSync(rustLog, "utf8");
  const tests = [
    "document_keys_follow_url_serialization_and_fragment_policy",
    "errors_render_trusted_literals_and_bounds_without_instance_values",
    "tool_errors_keep_structured_literals_and_arguments_redacted",
    "coercion_keeps_reference_context_and_does_not_widen_types",
    "recursive_union_reuses_conversion_across_rejected_arms",
    "deep_constant_diagnostics_use_the_heap_for_comparison_and_rendering",
  ];
  for (const name of tests) {
    assert.equal(log.match(new RegExp("^test finish::" + name + " \\.\\.\\. ok\\r?$", "gm"))?.length, 1, name);
  }
  const key = ({ group, id, draft }) => [group, id, draft].join(" ");
  const order = (a, b) => key(a).localeCompare(key(b));
  const observed = log.split(/\r?\n/)
    .filter((line) => line.startsWith("SCHEMA_FINISH "))
    .map((line) => JSON.parse(line.slice("SCHEMA_FINISH ".length)));
  assert.deepEqual(observed.sort(order), rows.toSorted(order));
}
console.log(JSON.stringify({ pi: "1.6.1", node: process.version, rustCompared: Boolean(rustLog), rows }));
