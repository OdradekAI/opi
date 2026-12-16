import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [install, input] = process.argv.slice(2);
const dist = pathToFileURL(join(install, "node_modules/@earendil-works/pi-ai/dist/utils/streaming-json.js"));
const { StreamingJsonParser } = await import(dist);
const cases = JSON.parse(await readFile(input, "utf8"));
const rows = cases.map(({ id, streams, fragments }) => {
  const parsers = Array.from({ length: streams }, () => new StreamingJsonParser());
  return { id, fragments: fragments.map(([index, text]) => {
    const parser = parsers[index];
    const changes = parser.append(text);
    const snapshot = parser.snapshot();
    return [index, changes, snapshot !== undefined, snapshot ?? null];
  }) };
});
console.log(JSON.stringify(rows));
