import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, planFile] = process.argv.slice(2);
const parent = pathToFileURL(join(resolve(snapshot, ".."), "package.json")).href;
const { compile } = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const read = (file) => JSON.parse(readFileSync(file, "utf8"));
const plan = read(planFile);

const diagnostics = (failures) => failures.map(({ path, keyword, message }) => [path, keyword, message]);
const ok = (value) => ({ status: "ok", value });
function converted(value) {
  const json = JSON.stringify(value);
  if (typeof value !== "number") return { ...ok(value), json };
  const bits = Buffer.alloc(8);
  bits.writeDoubleBE(value);
  return { ...ok(value), json, number_bits: bits.toString("hex"), representation: "binary64" };
}

function call(operation) {
  try {
    return operation();
  } catch (error) {
    const kind = error.name === "SyntaxError" ? "regex"
      : error.message.startsWith("A schema must be an object or a boolean") ? "invalid_schema" : "other";
    return { status: "error", kind, name: error.name, message: error.message };
  }
}

function observe({ id, draft, schema, input }) {
  let validator;
  const compiled = call(() => {
    validator = compile(schema, { draft, coerce: true });
    return { status: "ok" };
  });
  const row = { id, draft, compile: compiled };
  if (validator === undefined) return row;
  return {
    ...row,
    check: call(() => ok(validator.check(input))),
    errors: call(() => ok(diagnostics(validator.errors(input)))),
    coerce: call(() => converted(validator.coerce(input))),
    parse: call(() => {
      const result = validator.parse(input);
      return result.ok ? converted(result.value) : { status: "invalid", diagnostics: diagnostics(result.errors) };
    }),
  };
}

const groups = new Map();
const bigNumbers = plan.bignum.map(({ id, draft, path, group, item }) => {
  if (!groups.has(path)) groups.set(path, read(path));
  const { schema, tests } = groups.get(path)[group];
  return { id, draft, schema, input: tests[item].data };
});
console.log(JSON.stringify([...bigNumbers, ...read(plan.declarations)].map(observe)));
