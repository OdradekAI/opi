import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixturePath] = process.argv.slice(2);
const parent = pathToFileURL(resolve(snapshot, "../package.json")).href;
const b = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const formatExports = await import(import.meta.resolve("@earendil-works/pi-schema/formats", parent));
const { formats } = formatExports;
const fixture = JSON.parse(readFileSync(fixturePath, "utf8"));
const entries = (value) => Object.entries(value);
const errors = (rows) => rows.map(({ path, keyword, message }) => [path, keyword, message]);

function observe(strict, converting, input) {
  const before = JSON.stringify(input);
  const check = strict.check(input);
  const diagnostics = errors(strict.errors(input));
  const validated = strict.validate(input);
  assert.equal(validated.ok, check);
  if (check) assert.strictEqual(validated.value, input);
  else assert.deepEqual(errors(validated.errors), diagnostics);
  const coerced = converting.coerce(input);
  const parsed = converting.parse(input);
  if (typeof coerced === "bigint") assert.throws(() => JSON.stringify(coerced), TypeError);
  assert.equal(JSON.stringify(input), before);
  return { check, errors: diagnostics, coerced, parse: parsed.ok ? parsed : { ok: false, errors: errors(parsed.errors) } };
}

function formatRows(schema, inputs, name, selectedFormats) {
  const before = JSON.stringify(schema);
  const modes = [["default", undefined], ["disabled", {}], ["standard", formats]];
  if (selectedFormats) modes.push(["custom", selectedFormats]);
  const validators = modes.map(([mode, table]) => [
    mode, table ? b.compile(schema, { formats: table }) : b.compile(schema), b.compile(schema, { coerce: true, formats: table }),
  ]);
  const rows = inputs.map(([id, input]) => ({
    id,
    direct: name && typeof input === "string" ? formats[name](input) : null,
    modes: Object.fromEntries(validators.map(([mode, strict, converting]) => [
      mode, observe(strict, converting, name ? { "bucket/~": [input] } : input),
    ])),
  }));
  assert.equal(JSON.stringify(schema), before);
  return rows;
}

const standard = entries(fixture.formats).map(([name, inputs]) => ({
  id: name,
  rows: formatRows({ type: "object", properties: { "bucket/~": { type: "array", items: { format: name } } } }, entries(inputs), name),
}));
const formatOptions = entries(fixture.format_options).map(([id, { schema, inputs }]) => ({
  id,
  rows: formatRows(schema, entries(inputs), null, { ticket: (text) => text.startsWith("T-"), date: (text) => text.startsWith("T-") }),
}));

const options = (id) => fixture.builders[id].options;
const declaration = (id) => fixture.builders[id].json_declaration;
const tree = () => b.recursive("Tree", (self) => ({
  ...b.obj({ name: b.str(), children: b.arr(self) }), $id: "Replaced",
}));
const optional = new b.Optional(b.int());
assert.ok(b.opt(b.int()) instanceof b.Optional);
const schemas = {
  str: b.str(options("str")),
  num: b.num(options("num")),
  int: b.int(options("int")),
  bool: b.bool(options("bool")),
  nul: b.nul(options("nul")),
  unknown: b.unknown(options("unknown")),
  lit: b.lit(2, options("lit")),
  one_of: b.oneOf(["auto", 2, true, null], options("one_of")),
  union: b.union([b.int(), b.bool()], options("union")),
  "tagged-union": b.union([b.obj({ kind: b.lit("text"), text: b.str() }), b.obj({ kind: b.lit("count"), count: b.int() })]),
  nullable: b.nullable(b.int(), options("nullable")),
  arr: b.arr(b.int(), options("arr")),
  tuple: b.tuple([b.str(), b.int()], options("tuple")),
  "empty-tuple": b.tuple([]),
  "empty-union": b.union([]),
  "empty-one-of": b.oneOf([]),
  map: b.map(b.int(), options("map")),
  obj: b.obj({ count: b.int({ default: 3 }), enabled: b.bool(), label: b.opt(b.str()), out: b.opt(b.nullable(b.int())) }, options("obj")),
  "obj-open": b.obj({ count: b.opt(b.int()) }, options("obj-open")),
  "obj-empty": b.obj({}),
  "obj-keys": b.obj(Object.fromEntries([["11", b.int()], ["label", b.opt(b.str())], ["2", b.int()], ["z", b.bool()]])),
  "obj-proto-key": b.obj(Object.fromEntries([["__proto__", b.int()]])),
  "optional-wrapper": b.obj({ field: optional }),
  recursive: tree(),
  "recursive-resources": b.obj({
    chain: b.recursive("List", (self) => b.obj({ value: b.int(), next: b.nullable(self) })), tree: b.opt(tree()),
  }),
  bytes: b.bytes(options("bytes")),
  bigint: b.bigint(options("bigint")),
  unsafe: b.unsafe(declaration("unsafe")),
};
assert.strictEqual(schemas.unsafe, declaration("unsafe"));
assert.deepEqual(Object.keys(schemas), Object.keys(fixture.builders));

const builders = entries(fixture.builders).map(([id, { inputs }]) => {
  const schema = schemas[id];
  const schema_json = JSON.stringify(schema);
  const plain = JSON.parse(schema_json);
  const strict = b.compile(schema);
  const converting = b.compile(schema, { coerce: true });
  const strictPlain = b.compile(plain);
  const convertingPlain = b.compile(plain, { coerce: true });
  const rows = inputs.map((input) => {
    const observed = observe(strict, converting, input);
    assert.deepEqual(observe(strictPlain, convertingPlain, input), observed, id);
    return observed;
  });
  assert.equal(JSON.stringify(schema), schema_json);
  return { id, schema_json, rows };
});

console.log(JSON.stringify({
  root_exports: Object.keys(b).sort(), format_exports: Object.keys(formatExports), format_names: Object.keys(formats).sort(),
  optional_schema: optional.schema, standard, format_options: formatOptions, builders,
}, (_key, value) => typeof value === "bigint" ? { host: "bigint", decimal: value.toString() } : value));
