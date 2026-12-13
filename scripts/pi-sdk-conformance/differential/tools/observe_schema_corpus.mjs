import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, planFile] = process.argv.slice(2);
const install = resolve(snapshot, "..");
const parent = pathToFileURL(join(install, "package.json")).href;
const { compile } = await import(import.meta.resolve("@earendil-works/pi-schema", parent));
const { formats } = await import(import.meta.resolve("@earendil-works/pi-schema/formats", parent));
const root = join(snapshot, "packages", "schema", "test", "fixtures");
const read = (file) => JSON.parse(readFileSync(file, "utf8"));
const plan = read(planFile);
const schemas = Object.fromEntries(
  Object.entries(plan.registry).map(([uri, file]) => [uri, read(join(root, file))]),
);
Object.assign(schemas, plan.documents);
const errors = (failures) => failures.map(({ path, keyword, message }) => [path, keyword, message]);
const rows = [];

for (const file of plan.tests) {
  const { draft, path } = file;
  const options = {
    draft, schemas, coerce: true,
    formats: (file.formats ?? path.includes("/optional/format/")) ? formats : undefined,
  };
  for (const [index, group] of (file.groups ?? read(join(root, path))).entries()) {
    const validator = compile(group.schema, options);
    for (const [item, { data }] of group.tests.entries()) {
      const check = validator.check(data);
      const diagnostics = errors(validator.errors(data));
      const normalized = validator.coerce(data);
      const parsed = validator.parse(data);
      rows.push({
        id: [path, index, item], check, errors: diagnostics, normalized,
        parse: parsed.ok ? [] : errors(parsed.errors),
      });
    }
  }
}
console.log(JSON.stringify(rows));
