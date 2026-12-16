import { readFileSync, realpathSync } from "node:fs";
import { join, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

// Resolve public exports from the selected installation, including npm workspace links.
export function piPackage(install, version, name) {
    const base = pathToFileURL(join(install, "package.json")).href;
    const root = realpathSync(join(install, "node_modules", name));
    const manifest = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
    if (manifest.name !== name || manifest.version !== version) {
        throw new Error("Expected " + name + "@" + version + " in " + install);
    }
    return (entry = "") => {
        const url = import.meta.resolve(entry ? name + "/" + entry : name, base);
        if (!realpathSync(fileURLToPath(url)).startsWith(root + sep)) {
            throw new Error("Pi export outside selected package: " + url);
        }
        return import(url);
    };
}
