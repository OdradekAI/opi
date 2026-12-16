import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname } from "node:path";
import { piPackage } from "../pi_runtime.mjs";

const [target, fixture, version] = process.argv.slice(2);
const load = piPackage(version ? target : dirname(target), version ?? "1.6.1", "@earendil-works/pi-ai");
const { parseStreamingJson, parseToolCallArguments } = await load("utils/json-parse");
const { ToolCallArgumentsStream } = await load("utils/streaming-json");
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
