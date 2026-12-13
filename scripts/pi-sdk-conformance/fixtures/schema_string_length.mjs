import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, rustLog] = process.argv.slice(2);
assert.ok(install, "pass the verified Pi 1.6.1 consumer directory");
const parent = pathToFileURL(resolve(install, "package.json")).href;
for (const name of ["pi-schema", "pi-ai"]) {
  const metadata = resolve(install, "node_modules", "@earendil-works", name, "package.json");
  assert.equal(JSON.parse(readFileSync(metadata)).version, "1.6.1");
}
const { compile } = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const { validateToolArguments } = await import(import.meta.resolve("@earendil-works/pi-ai/utils/validation", parent));
const cases = JSON.parse(readFileSync(new URL("../../../crates/opi-ai/tests/data/pi-1.6.1-string-length.json", import.meta.url)));
const rows = [];
for (const { id, text, points } of cases) {
  for (const [keyword, bound, valid] of [
    ["minLength", points, true], ["maxLength", points, true],
    ["minLength", points + 1, false], ["maxLength", points - 1, false],
  ]) {
    const args = { text };
    const schema = { type: "object", required: ["text"], properties: { text: { type: "string", [keyword]: bound } } };
    const validator = compile(schema);
    const check = validator.check(args);
    const errors = validator.errors(args).map(({ path, keyword }) => [path, keyword]);
    assert.equal(check, valid, id);
    assert.deepEqual(errors, valid ? [] : [["/text", keyword]]);
    let toolValid = true;
    let normalized;
    try {
      normalized = validateToolArguments({ name: "inspect", parameters: schema }, { name: "inspect", arguments: args });
    } catch (error) {
      assert.match(error.message, /Validation failed for tool "inspect":\s+- text:/);
      toolValid = false;
    }
    assert.equal(toolValid, valid, id);
    if (toolValid) assert.deepEqual(normalized, args);
    assert.deepEqual(args, { text });
    rows.push({ id, keyword, bound, check, toolValid, errors });
  }
}

if (rustLog) {
  const log = readFileSync(rustLog, "utf8");
  assert.match(log, /test pi_1_6_1_string_bounds_count_code_points_in_schema_and_tool_arguments \.\.\. ok/);
  const rust = log.split(/\r?\n/).filter(line => line.startsWith("LENGTH ")).map(line => JSON.parse(line.slice(7)));
  assert.deepEqual(rust, rows);
}
console.log(JSON.stringify({ pi: "1.6.1", node: process.version, rustCompared: Boolean(rustLog), rows }));
