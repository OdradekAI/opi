import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, rustLog] = process.argv.slice(2);
assert.ok(install, "pass the installed Pi 1.6.1 root");
const parent = pathToFileURL(resolve(install, "package.json")).href;
for (const name of ["pi-schema", "pi-ai"]) {
  const installed = resolve(install, "node_modules", "@earendil-works", name, "package.json");
  assert.equal(JSON.parse(readFileSync(installed)).version, "1.6.1");
}
const { compile } = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const { formats } = await import(import.meta.resolve("@earendil-works/pi-schema/formats", parent));
const { validateToolArguments } = await import(import.meta.resolve("@earendil-works/pi-ai/utils/validation", parent));
const fixture = JSON.parse(readFileSync(new URL("../../../crates/opi-ai/tests/data/pi-1.6.1-schema-alignment.json", import.meta.url)));
const rows = [];
const tests = [
  "named_resources_are_indexed_only_at_schema_keywords",
  "draft_seven_ignores_every_ref_sibling_when_indexing_and_checking",
  "dynamic_reference_selects_the_first_matching_resource_in_scope",
  "direct_errors_report_only_relevant_failures_in_order",
  "tool_failures_include_all_ordered_paths_without_echoing_arguments",
  "single_items_are_wrapped_converted_and_then_validated",
];

function observeReferences({ schema, schemas, inputs, id }, draft) {
  let validator;
  try {
    validator = compile(schema, { schemas, draft });
  } catch (error) {
    if (/Unresolved \$ref/.test(error.message)) return "unresolved";
    if (error instanceof SyntaxError && /regular expression/i.test(error.message)) return "regex";
    throw new Error(`unexpected admission error in ${id}`, { cause: error });
  }
  return inputs.map(validator.check);
}

for (const group of ["references", "dynamic"]) {
  for (const item of fixture[group]) {
    const before = structuredClone(item);
    const observed = observeReferences(item, "2020-12");
    assert.deepEqual(observed, item.expected, item.id);
    assert.deepEqual(item, before);
    rows.push({ group, id: item.id, observed });
  }
}
for (const item of fixture.drafts) {
  const draft7 = observeReferences(item, "7");
  const draft2020 = observeReferences(item, "2020-12");
  assert.deepEqual(draft7, item.expected7, item.id);
  assert.deepEqual(draft2020, item.expected2020, item.id);
  rows.push({ group: "drafts", id: item.id, draft7, draft2020 });
}

function errorRows(errors) {
  return errors.map(({ path, keyword, message }) => [path, keyword, message]);
}

for (const { id, schema, input, expected, tool } of fixture.diagnostics) {
  const before = structuredClone(input);
  const validator = compile(schema, { formats });
  const errors = errorRows(validator.errors(input));
  assert.deepEqual(errors, expected, id);
  assert.equal(validator.check(input), errors.length === 0, id);
  rows.push({ group: "diagnostics", id, errors });
  if (tool) {
    const lines = errors.map(([pointer, , reason]) => {
      const path = pointer.slice(1).split("/").map((key) => key.replaceAll("~1", "/").replaceAll("~0", "~")).join(".");
      return `  - ${path || "root"}: ${reason}`;
    });
    assert.throws(
      () => validateToolArguments({ name: "probe", parameters: schema }, { name: "probe", arguments: input }),
      (error) => error.message.includes(lines.join("\n")) && error.message.includes("DO_NOT_ECHO_INSTANCE"),
    );
    rows.push({ group: "tool-errors", id, errors });
  }
  assert.deepEqual(input, before, id);
}
for (const { id, schema, input, normalized: expected, errors: expectedErrors = [], draft, tool } of fixture.arrays) {
  const before = structuredClone(input);
  const validator = compile(schema, { draft, coerce: true });
  const normalized = validator.coerce(input);
  const parsed = validator.parse(input);
  const errors = parsed.ok ? [] : parsed.errors.map(({ path, keyword }) => [path, keyword]);
  assert.deepEqual(normalized, expected, id);
  assert.deepEqual(errors, expectedErrors, id);
  if (parsed.ok) assert.deepEqual(parsed.value, normalized, id);
  if (tool) {
    const definition = { name: "probe", parameters: schema };
    const call = { name: "probe", arguments: input };
    if (parsed.ok) assert.deepEqual(validateToolArguments(definition, call), normalized, id);
    else assert.throws(() => validateToolArguments(definition, call), /samples\.0:/);
    assert.throws(() => validateToolArguments(definition, { ...call, argumentsError: "parse failed" }), /parse failed/);
  }
  assert.deepEqual(input, before, id);
  rows.push({ group: "arrays", id, normalized, errors });
}

if (rustLog) {
  const log = readFileSync(rustLog, "utf8");
  for (const name of tests) {
    const matches = log.match(new RegExp(`^test alignment::${name} \\.\\.\\. ok\\r?$`, "gm"));
    assert.equal(matches?.length, 1, name);
  }
  const observed = log.split(/\r?\n/).flatMap((line) =>
    line.startsWith("ALIGNMENT ") ? [JSON.parse(line.slice("ALIGNMENT ".length))] : [],
  );
  assert.equal(observed.length, rows.length);
  for (const group of new Set(rows.map((row) => row.group))) {
    assert.deepEqual(observed.filter((row) => row.group === group), rows.filter((row) => row.group === group), group);
  }
}
console.log(JSON.stringify({ pi: "1.6.1", node: process.version, rustCompared: Boolean(rustLog), rows }));
