import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixture] = process.argv.slice(2);
const root = pathToFileURL(join(snapshot, "..", "package.json")).href;
const { parseStreamingJson, parseToolCallArguments } =
    await import(import.meta.resolve("@earendil-works/pi-ai/utils/json-parse", root));
const { ToolCallArgumentsStream } =
    await import(import.meta.resolve("@earendil-works/pi-ai/utils/streaming-json", root));
const cases = JSON.parse(await readFile(fixture));
const rows = {};
let checkpoints = 0;
for (const [name, expected] of Object.entries(cases)) {
    const stream = new ToolCallArgumentsStream();
    rows[name] = expected.map(({ delta }) => {
        const typed = stream.append(delta);
        const final = stream.finish();
        assert.deepEqual(final, parseToolCallArguments(stream.text));
        checkpoints++;
        return { delta, legacy: parseStreamingJson(stream.text), typed: structuredClone(typed),
            final: final.arguments, invalid: final.argumentsError !== undefined };
    });
    assert.deepEqual(rows[name], expected, name);
}
process.stdout.write(JSON.stringify({ checkpoints, rows }));
