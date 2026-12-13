import { AsyncLocalStorage, createHook } from "node:async_hooks";
import { getEventListeners } from "node:events";
import { readdirSync, readlinkSync } from "node:fs";
import { setImmediate as turn, setTimeout as delay } from "node:timers/promises";

export { delay, turn };
export const emit = (value) => process.stdout.write(`SOAK ${JSON.stringify(value)}\n`);
export const text = (key, index) => `${key}/${index};`;
export const scope = new AsyncLocalStorage();
const hooks = new Map();

export function trackResources() {
  createHook({
    init(id, type) {
      if (type !== "PROMISE" && scope.getStore()) hooks.set(id, type);
    },
    destroy(id) { hooks.delete(id); },
  }).enable();
}

export function witness(witnesses, kind, object) {
  witnesses.push([kind, new WeakRef(object)]);
}

function descriptors() {
  const targets = readdirSync("/proc/self/fd").flatMap((fd) => {
    try { return [readlinkSync(`/proc/self/fd/${fd}`)]; }
    catch (error) { if (error.code !== "ENOENT") throw error; return []; }
  });
  return { fd: targets.length, sockets: targets.filter((path) => path.startsWith("socket:")).length,
    threads: readdirSync("/proc/self/task").length };
}

export async function checkpoint(witnesses, signals, deadlineSeconds) {
  const deadline = Date.now() + deadlineSeconds * 1000;
  const counts = {};
  for (const [kind] of witnesses) counts[kind] = (counts[kind] ?? 0) + 1;
  for (let passes = 1; ; passes++) {
    await turn();
    globalThis.gc();
    await turn();
    const live = {};
    for (const [kind, ref] of witnesses) if (ref.deref()) live[kind] = (live[kind] ?? 0) + 1;
    const listeners = signals.reduce((sum, ref) => {
      const signal = ref.deref();
      return sum + (signal ? getEventListeners(signal, "abort").length : 0);
    }, 0);
    const pending = {};
    for (const type of hooks.values()) pending[type] = (pending[type] ?? 0) + 1;
    const fd = descriptors();
    if ((passes >= 4 && !Object.keys(live).length && !listeners && !Object.keys(pending).length && fd.sockets === 0)
        || Date.now() >= deadline) {
      return { ...fd, live, listeners, pending, gc_passes: passes, witnesses: counts,
        rss: process.memoryUsage().rss, heap_used: process.memoryUsage().heapUsed };
    }
    if (passes >= 4) await delay(5);
  }
}
