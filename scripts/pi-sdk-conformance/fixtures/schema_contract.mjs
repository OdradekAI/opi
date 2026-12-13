import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, rustLog, ...extra] = process.argv.slice(2);
assert.ok(install && extra.length === 0, "pass the verified Pi 1.6.1 install and optional Rust test log");
const parent = pathToFileURL(resolve(install, "package.json")).href;
for (const name of ["pi-schema", "pi-ai"]) {
  const metadata = resolve(install, "node_modules", "@earendil-works", name, "package.json");
  assert.equal(JSON.parse(readFileSync(metadata)).version, "1.6.1");
}
const b = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const { formats } = await import(import.meta.resolve("@earendil-works/pi-schema/formats", parent));
const { validateToolArguments } = await import(import.meta.resolve("@earendil-works/pi-ai/utils/validation", parent));
const fixture = JSON.parse(readFileSync(new URL("../../../crates/opi-ai/tests/data/pi-1.6.1-schema-contract.json", import.meta.url)));
const rows = [];

function observeTool(schema, input) {
  const before = structuredClone(input);
  let value;
  try {
    value = validateToolArguments({ name: "probe", parameters: schema }, { name: "probe", arguments: input });
  } catch (error) {
    const result = b.compile(schema, { formats, coerce: true, unresolvedRefs: "reject" }).parse(input);
    assert.equal(result.ok, false);
    const [{ path, keyword, message }] = result.errors;
    const dotted = path === "" ? "root" : path.slice(1).split("/").map(
      (segment) => segment.replaceAll("~1", "/").replaceAll("~0", "~"),
    ).join(".");
    assert.ok(error.message.includes(`\n  - ${dotted}: ${message}`), error.message);
    assert.ok(error.message.includes("\nReceived arguments:\n" + JSON.stringify(input, null, 2)), error.message);
    assert.deepEqual(input, before);
    return { ok: false, path, keyword };
  }
  const returned = structuredClone(value);
  if (Object.hasOwn(value ?? {}, "bucket/~")) value["bucket/~"].length = 0;
  if (Object.hasOwn(value ?? {}, "count")) value.count = -100;
  assert.deepEqual(input, before, "tool result must not share mutable argument data");
  return { ok: true, value: returned };
}

assert.deepEqual(Object.keys(formats).sort(), Object.keys(fixture.formats).sort());
for (const [id, inputs] of Object.entries(fixture.formats)) {
  const schema = { type: "object", properties: { "bucket/~": { type: "array", items: { format: id } } } };
  const before = structuredClone(schema);
  const fallback = b.compile(schema);
  const disabled = b.compile(schema, { formats: {} });
  const enabled = b.compile(schema, { formats });
  for (const [i, sample] of [...inputs, 42].entries()) {
    const input = { "bucket/~": [sample] };
    const valid = i !== 1;
    const retained = fallback.validate(input);
    assert.equal(retained.ok, true);
    assert.equal(retained.value, input);
    const errors = enabled.errors(input).map(({ path, keyword, message }) => [path, keyword, message]);
    assert.deepEqual(errors, valid ? [] : [["/bucket~1~0/0", "format", `expected format ${id}`]]);
    const tool = observeTool(schema, input);
    assert.equal(disabled.check(input), true);
    assert.equal(enabled.check(input), valid);
    assert.equal(tool.ok, valid);
    assert.deepEqual(input, { "bucket/~": [sample] });
    rows.push({ group: "formats", id, input: sample, default: retained.ok, disabled: disabled.check(input), enabled: enabled.check(input), tool, errors });
  }
  assert.deepEqual(schema, before);
}

const annotated = { format: "ticket" };
for (const [input, expected] of [["OPS-42", true], ["other", false], [42, true]]) {
  const prefix = "OPS-";
  const enabled = b.compile(annotated, { formats: { ticket: (value) => value.startsWith(prefix) } }).check(input);
  assert.equal(enabled, expected);
  rows.push({ group: "custom", id: "ticket", input, default: b.compile(annotated).check(input), unregistered: b.compile(annotated, { formats }).check(input), enabled });
}

for (const test of fixture.references) {
  const { id, schema, inputs, schemas } = test;
  const before = structuredClone(test);
  let check;
  let direct;
  try {
    ({ check } = b.compile(schema, { schemas }));
  } catch (error) {
    assert.match(error.message, /Unresolved \$ref|A schema must be an object or a boolean/, id);
    direct = { ok: false };
  }
  if (check) direct = { ok: true, verdicts: inputs.map(check) };
  const tool = test.tool ? inputs.map((input) => observeTool(schema, input)) : null;
  assert.deepEqual(test, before);
  rows.push({ group: "references", id, direct, tool });
}

const closed = b.obj({
  name: b.str({ minLength: 1, default: "x" }),
  mode: b.oneOf(["read", "write"]),
  label: b.opt(b.nullable(b.str())),
  pair: b.tuple([b.str(), b.int()]),
  flags: b.map(b.bool()),
});
const good = { name: "x", mode: "read", pair: ["tag", 1], flags: { ready: true } };
const { name: _omitted, ...missing } = good;
const requiredErrors = b.compile(closed).errors(missing);
assert.deepEqual(requiredErrors, [{ path: "/name", keyword: "required", message: "missing" }]);
rows.push({ group: "builders", id: "missing-required", error: [requiredErrors[0].path, requiredErrors[0].keyword, requiredErrors[0].message] });
const tree = b.recursive("Tree", (self) => b.obj({ name: b.str(), children: b.arr(self) }));
for (const [id, schema, inputs] of [
  ["closed-object", closed, [good, { ...good, extra: 1 }, { ...good, pair: ["tag", 1, 2] }, missing, { ...good, label: null }]],
  ["open-object", b.obj({ a: new b.Optional(b.num()) }, { open: true }), [{ extra: true }, { a: "b" }]],
  ["recursive-tree", tree, [{ name: "root", children: [{ name: "leaf", children: [] }] }, { name: "root", children: [{ name: 1, children: [] }] }]],
  ["union", b.union([b.lit("first"), b.nul()]), ["first", null, "other"]],
  ["any-json", b.unknown(), [[1, 2]]],
  ["bytes-are-not-json-arrays", b.bytes({ maxLength: 2 }), [[1], "x"]],
]) {
  const before = structuredClone(inputs);
  const plain = JSON.parse(JSON.stringify(schema));
  assert.deepEqual(plain, schema);
  const check = b.compile(plain).check;
  rows.push({ group: "builders", id, schema: plain, verdicts: inputs.map(check) });
  assert.deepEqual(inputs, before);
}

for (const [id, [left, right]] of [
  [{ a: [1, 2], b: true }, { b: true, a: [1.0, 2] }],
  [[1, 2], [2, 1]],
  [{ 0: 1 }, [1]],
  [true, 1],
  [null, null],
].entries()) {
  rows.push({ group: "equality", id, equal: b.equal(left, right) });
}

const suite = [
  "builders_emit_plain_json_and_enforce_the_declared_shape",
  "formats_and_tool_arguments_use_the_selected_checks_without_mutation",
  "references_resolve_offline_and_tool_rejection_is_local",
  "structural_equality_uses_json_values_and_keeps_exact_native_integers",
];
if (rustLog) {
  const log = readFileSync(rustLog, "utf8");
  for (const name of suite) assert.match(log, new RegExp(`test pi_1_6_1::${name} \\.\\.\\. ok`), name);
  const observed = log.split(/\r?\n/).flatMap((line) => {
    const marker = line.indexOf("SCHEMA ");
    return marker < 0 || line.startsWith("{") ? [] : [JSON.parse(line.slice(marker + 7))];
  });
  // The Rust test runner emits the cases in target order. Match each group in
  // observation order so a skipped, duplicated or changed sample fails.
  assert.equal(observed.length, rows.length);
  for (const group of new Set(rows.map((row) => row.group))) {
    assert.deepEqual(observed.filter((row) => row.group === group), rows.filter((row) => row.group === group), group);
  }
}
const bytes = b.compile(b.bytes({ maxLength: 2 }));
const big = b.compile(b.bigint({ minimum: 0n }));
const hostValues = {
  acceptsUint8Array: bytes.check(new Uint8Array([1])),
  rejectsLongUint8Array: !bytes.check(new Uint8Array([1, 2, 3])),
  acceptsBigint: big.check(3n),
  rejectsNumberForBigint: !big.check(3),
  mergesAdjacentUnsafeIntegers: b.equal(JSON.parse("9007199254740993"), JSON.parse("9007199254740992")),
};
assert.ok(Object.values(hostValues).every(Boolean));
console.log(JSON.stringify({ pi: "1.6.1", node: process.version, rustCompared: Boolean(rustLog), rows, hostValues }));
